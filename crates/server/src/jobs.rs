//! Non-blocking background render jobs running in isolated Blender workers
//! from a checkpoint copy of the active scene, keeping the editing session free.

use crate::sessions::find_blender;
use anyhow::{Context, bail};
use bmcp_proto::RenderArgs;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::oneshot;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobState {
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            JobState::Running => "running",
            JobState::Succeeded => "succeeded",
            JobState::Failed => "failed",
            JobState::Cancelled => "cancelled",
        }
    }
}

pub struct JobRecord {
    pub id: String,
    pub state: JobState,
    pub output: PathBuf,
    pub engine: Option<String>,
    pub samples: Option<u32>,
    pub resolution: Option<[u32; 2]>,
    pub camera: Option<String>,
    pub started: Instant,
    pub elapsed_s: Option<f64>,
    pub size_bytes: Option<u64>,
    pub exit_code: Option<i32>,
    pub log_tail: Vec<String>,
    cancel_tx: Option<oneshot::Sender<()>>,
}

impl JobRecord {
    pub fn elapsed(&self) -> f64 {
        self.elapsed_s
            .unwrap_or_else(|| self.started.elapsed().as_secs_f64())
    }

    pub fn to_json(&self) -> Value {
        json!({
            "job_id": self.id,
            "state": self.state.as_str(),
            "output": self.output.to_string_lossy(),
            "engine": self.engine,
            "samples": self.samples,
            "resolution": self.resolution,
            "camera": self.camera,
            "elapsed_s": (self.elapsed() * 100.0).round() / 100.0,
            "size_bytes": self.size_bytes,
            "exit_code": self.exit_code,
            "log_tail": self.log_tail,
        })
    }
}

/// Deletes the checkpoint of a job that never got as far as a running worker.
struct CheckpointGuard(Option<PathBuf>);

impl Drop for CheckpointGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The PNG file a render writes for `requested`: any other extension is replaced.
fn png_path(requested: &Path) -> PathBuf {
    const IMAGE_EXTENSIONS: [&str; 11] = [
        "png", "jpg", "jpeg", "exr", "tif", "tiff", "bmp", "tga", "hdr", "webp", "jp2",
    ];
    let extension = requested.extension().and_then(|e| e.to_str());
    match extension {
        Some(e) if e.eq_ignore_ascii_case("png") => requested.to_path_buf(),
        Some(e) if IMAGE_EXTENSIONS.iter().any(|k| e.eq_ignore_ascii_case(k)) => {
            requested.with_extension("png")
        }
        _ => {
            let mut name = requested.as_os_str().to_owned();
            name.push(".png");
            PathBuf::from(name)
        }
    }
}

#[derive(Default)]
pub struct RenderJobs {
    jobs: Mutex<HashMap<String, JobRecord>>,
}

impl RenderJobs {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn start(
        self: &Arc<Self>,
        blender_explicit: Option<&Path>,
        checkpoint: PathBuf,
        a: &RenderArgs,
    ) -> anyhow::Result<Value> {
        let mut checkpoint_guard = CheckpointGuard(Some(checkpoint.clone()));
        let blender = find_blender(blender_explicit)?;
        let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let id = format!("render-{}-{seq}", std::process::id());
        let requested = match &a.output {
            Some(p) => PathBuf::from(p),
            None => std::env::temp_dir().join(format!("bmcp_{id}.png")),
        };
        // The worker always writes PNG. A frame range writes one file per
        // frame, named <output><frame number>.png; the first one is reported.
        let still = png_path(&requested);
        let (output, worker_path) = match a.frames {
            Some([first, _, _]) => {
                let prefix = still.with_extension("");
                (
                    PathBuf::from(format!("{}{first:04}.png", prefix.display())),
                    prefix,
                )
            }
            None => (still.clone(), still),
        };
        if let Some(dir) = output.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let cfg = json!({
            "engine": a.engine.as_ref().map(|e| e.to_uppercase()),
            "samples": a.samples,
            "resolution": a.resolution,
            "camera": a.camera,
            "frame": a.frame,
            "frames": a.frames,
            "output": worker_path.to_string_lossy(),
        });
        let cfg_lit = serde_json::to_string(&cfg.to_string())?;
        let script = [
            "import bpy, json",
            &format!("cfg = json.loads({cfg_lit})"),
            "s = bpy.context.scene",
            "if cfg['engine']: s.render.engine = cfg['engine']",
            "if cfg['samples'] is not None:",
            "    if s.render.engine == 'CYCLES': s.cycles.samples = int(cfg['samples'])",
            "    elif hasattr(s, 'eevee') and hasattr(s.eevee, 'taa_render_samples'): s.eevee.taa_render_samples = int(cfg['samples'])",
            "if cfg['resolution']:",
            "    s.render.resolution_x, s.render.resolution_y = int(cfg['resolution'][0]), int(cfg['resolution'][1])",
            "    s.render.resolution_percentage = 100",
            "if cfg['camera']:",
            "    cam = bpy.data.objects.get(cfg['camera'])",
            "    if cam is None: raise RuntimeError(f\"camera not found: {cfg['camera']}\")",
            "    s.camera = cam",
            "if s.camera is None: raise RuntimeError('scene has no active camera')",
            // Pass the complete filename so Blender cannot replace another
            // image extension in the requested PNG's stem.
            "s.render.use_file_extension = False",
            "if hasattr(s.render.image_settings, 'media_type'): s.render.image_settings.media_type = 'IMAGE'",
            "s.render.image_settings.file_format = 'PNG'",
            "if cfg['frames']:",
            "    a, b, step = cfg['frames']",
            "    for f in range(int(a), int(b) + 1, max(1, int(step))):",
            "        s.frame_set(f)",
            "        s.render.filepath = f\"{cfg['output']}{f:04d}.png\"",
            "        bpy.ops.render.render(write_still=True)",
            "else:",
            "    if cfg['frame'] is not None: s.frame_set(int(cfg['frame']))",
            "    s.render.filepath = cfg['output']",
            "    bpy.ops.render.render(write_still=True)",
        ]
        .join("\n");

        let mut cmd = tokio::process::Command::new(&blender);
        cmd.arg("--background")
            .arg(&checkpoint)
            .args(["--python-exit-code", "1", "--python-expr"])
            .arg(&script)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawning background render worker {}", blender.display()))?;
        // From here the supervisor task deletes the checkpoint when the worker ends.
        checkpoint_guard.0 = None;

        let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
        let rec = JobRecord {
            id: id.clone(),
            state: JobState::Running,
            output: output.clone(),
            engine: a.engine.clone(),
            samples: a.samples,
            resolution: a.resolution,
            camera: a.camera.clone(),
            started: Instant::now(),
            elapsed_s: None,
            size_bytes: None,
            exit_code: None,
            log_tail: Vec::new(),
            cancel_tx: Some(cancel_tx),
        };
        let initial = rec.to_json();
        self.jobs.lock().unwrap().insert(id.clone(), rec);

        let jobs = Arc::clone(self);
        let job_id = id.clone();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        tokio::spawn(async move {
            let log_buf = Arc::new(Mutex::new(Vec::<String>::new()));
            let push_line = |buf: &Arc<Mutex<Vec<String>>>, line: String| {
                let mut g = buf.lock().unwrap();
                if g.len() >= 40 {
                    g.remove(0);
                }
                g.push(line);
            };
            let t_out = stdout.map(|s| {
                let b = Arc::clone(&log_buf);
                tokio::spawn(async move {
                    let mut lines = BufReader::new(s).lines();
                    while let Ok(Some(l)) = lines.next_line().await {
                        push_line(&b, l);
                    }
                })
            });
            let t_err = stderr.map(|s| {
                let b = Arc::clone(&log_buf);
                tokio::spawn(async move {
                    let mut lines = BufReader::new(s).lines();
                    while let Ok(Some(l)) = lines.next_line().await {
                        push_line(&b, l);
                    }
                })
            });

            let mut cancelled = false;
            let status = tokio::select! {
                _ = &mut cancel_rx => {
                    cancelled = true;
                    let _ = child.kill().await;
                    child.wait().await.ok()
                }
                res = child.wait() => res.ok()
            };
            if let Some(h) = t_out {
                let _ = h.await;
            }
            if let Some(h) = t_err {
                let _ = h.await;
            }
            let _ = std::fs::remove_file(&checkpoint);

            let tail = log_buf.lock().unwrap().clone();
            let mut map = jobs.jobs.lock().unwrap();
            if let Some(job) = map.get_mut(&job_id) {
                job.elapsed_s = Some(job.started.elapsed().as_secs_f64());
                job.log_tail = tail;
                job.cancel_tx = None;
                job.exit_code = status.and_then(|s| s.code());
                job.state = if cancelled {
                    JobState::Cancelled
                } else if status.is_some_and(|s| s.success()) {
                    JobState::Succeeded
                } else {
                    JobState::Failed
                };
                // A failed or cancelled job may leave an older file at the same path.
                job.size_bytes = (job.state == JobState::Succeeded)
                    .then(|| std::fs::metadata(&job.output).ok().map(|m| m.len()))
                    .flatten();
            }
        });

        Ok(initial)
    }

    pub fn status(&self, job_id: Option<&str>) -> anyhow::Result<(String, Value)> {
        let map = self.jobs.lock().unwrap();
        if let Some(id) = job_id {
            let job = map
                .get(id)
                .with_context(|| format!("unknown render job '{id}'"))?;
            let text = format!(
                "Job {} | state={} | elapsed={:.2}s | output={}{}",
                job.id,
                job.state.as_str(),
                job.elapsed(),
                job.output.display(),
                job.size_bytes
                    .map(|b| format!(" ({b} bytes)"))
                    .unwrap_or_default()
            );
            return Ok((text, job.to_json()));
        }
        if map.is_empty() {
            return Ok(("No background render jobs.".into(), json!({"jobs": []})));
        }
        let mut list: Vec<&JobRecord> = map.values().collect();
        list.sort_by_key(|j| j.started);
        let lines: Vec<String> = list
            .iter()
            .map(|j| {
                format!(
                    "{} | {} | {:.2}s | {}",
                    j.id,
                    j.state.as_str(),
                    j.elapsed(),
                    j.output.display()
                )
            })
            .collect();
        let arr: Vec<Value> = list.iter().map(|j| j.to_json()).collect();
        Ok((lines.join("\n"), json!({"jobs": arr})))
    }

    pub fn cancel(&self, job_id: &str) -> anyhow::Result<(String, Value)> {
        let mut map = self.jobs.lock().unwrap();
        let job = map
            .get_mut(job_id)
            .with_context(|| format!("unknown render job '{job_id}'"))?;
        if let Some(tx) = job.cancel_tx.take() {
            let _ = tx.send(());
            job.state = JobState::Cancelled;
            Ok((format!("Cancelled render job {job_id}."), job.to_json()))
        } else {
            Ok((
                format!("Render job {job_id} is already {}.", job.state.as_str()),
                job.to_json(),
            ))
        }
    }

    pub fn output_for_image(&self, job_id: &str) -> anyhow::Result<(PathBuf, Value)> {
        let map = self.jobs.lock().unwrap();
        let job = map
            .get(job_id)
            .with_context(|| format!("unknown render job '{job_id}'"))?;
        if job.state != JobState::Succeeded {
            bail!(
                "render job '{job_id}' is {}: there is no finished image",
                job.state.as_str()
            );
        }
        if !job.output.is_file() {
            bail!(
                "render job '{job_id}' output file not found at {}",
                job.output.display()
            );
        }
        Ok((job.output.clone(), job.to_json()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_output_is_always_a_png_path() {
        for (given, want) in [
            ("a/shot.png", "a/shot.png"),
            ("a/shot.PNG", "a/shot.PNG"),
            ("a/shot.jpg", "a/shot.png"),
            ("a/shot.exr", "a/shot.png"),
            ("a/shot", "a/shot.png"),
            ("a/shot.v2", "a/shot.v2.png"),
        ] {
            assert_eq!(png_path(Path::new(given)), PathBuf::from(want), "{given}");
        }
    }

    #[test]
    fn checkpoint_guard_removes_the_file_unless_disarmed() {
        let dir = std::env::temp_dir().join(format!("bmcp_guard_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (gone, kept) = (dir.join("gone.blend"), dir.join("kept.blend"));
        std::fs::write(&gone, b"x").unwrap();
        std::fs::write(&kept, b"x").unwrap();
        drop(CheckpointGuard(Some(gone.clone())));
        let mut disarmed = CheckpointGuard(Some(kept.clone()));
        disarmed.0 = None;
        drop(disarmed);
        assert!(!gone.exists() && kept.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
