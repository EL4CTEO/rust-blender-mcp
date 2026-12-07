//! Background jobs that keep the editing session free: renders, exports and
//! bakes run in isolated Blender workers from a snapshot of the scene, a
//! save_copy runs on the bridge's next tick, and a validation opens a .blend
//! in a fresh Blender. Every job is a JSON record under the data directory
//! with its state, progress and a numbered event log, so it outlives the
//! server: a job that was running when its server stopped reads as
//! interrupted, and a failed or interrupted render, export or bake can be
//! resumed from its snapshot.
//!
//! A worker is a background Blender that loads the bridge module. A render
//! worker runs the same render code as action=run (`bmcp_bridge.render_job`)
//! and prints one `BMCP_EVENT {json}` line per cell state change; Blender's
//! own render log (`Sample n/N`) gives the fraction of the cell that is
//! rendering. An export or bake worker runs one operation
//! (`bmcp_bridge.run_once`) and prints its outcome.

use crate::artifacts::{Artifacts, decode_check, now_ms};
use crate::client::{CallError, Client};
use crate::sessions::find_blender;
use anyhow::{Context, bail};
use bmcp_proto::render::sample_progress;
use bmcp_proto::{DeferredArgs, FileArgs, Guard, Op, RenderArgs, files};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{Notify, oneshot};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Prefix of the worker's machine-readable lines (see the bridge's render op).
const EVENT_PREFIX: &str = "BMCP_EVENT ";

/// Environment variable with the free space (GB) `start` needs on the
/// output's file system.
pub const MIN_FREE_ENV: &str = "BMCP_MIN_FREE_GB";
pub const DEFAULT_MIN_FREE_GB: f64 = 2.0;

/// Terminal records kept, newest first; older ones go with their snapshot.
const KEPT: usize = 300;
/// Terminal records older than this are forgotten.
const MAX_AGE_MS: u64 = 30 * 24 * 3600 * 1000;
/// A failed or interrupted job can be resumed for this long; then its
/// snapshot is deleted.
const SNAPSHOT_MAX_AGE_MS: u64 = 7 * 24 * 3600 * 1000;
/// Events kept per job (their numbers keep counting).
const EVENTS_KEPT: usize = 200;
/// Longest a status request may wait for a change.
pub const MAX_WAIT_MS: u64 = 30_000;
/// A running job's record is saved at most this often for plain log lines.
const PERSIST_EVERY: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobKind {
    Render,
    Export,
    Bake,
    Save,
    Validate,
}

impl JobKind {
    pub fn as_str(self) -> &'static str {
        match self {
            JobKind::Render => "render",
            JobKind::Export => "export",
            JobKind::Bake => "bake",
            JobKind::Save => "save",
            JobKind::Validate => "validate",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobState {
    Running,
    Succeeded,
    Failed,
    Cancelled,
    /// Was running when the server that owned it stopped.
    Interrupted,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            JobState::Running => "running",
            JobState::Succeeded => "succeeded",
            JobState::Failed => "failed",
            JobState::Cancelled => "cancelled",
            JobState::Interrupted => "interrupted",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    pub done: u64,
    pub total: u64,
    pub unit: String,
    /// Overall fraction done, for a render.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fraction: Option<f64>,
    /// The worker's last progress message, for a render.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub seq: u64,
    pub unix_ms: u64,
    pub message: String,
}

/// One camera or viewpoint of a render job.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Cell {
    pub camera: String,
    pub viewpoint: Option<String>,
    /// pending, running, succeeded, skipped, failed or cancelled.
    pub state: String,
    /// The planned output, replaced by the written one.
    pub output: Option<String>,
    pub bytes: Option<u64>,
    pub sha256: Option<String>,
    pub elapsed_s: Option<f64>,
    /// Fraction of the cell done while running: `Sample n/N`, and for an
    /// animation the frames finished before the one rendering.
    pub fraction: f64,
    /// Fraction of the frame rendering now, from `Sample n/N`.
    sample: f64,
    /// Frames finished and in all, for an animation.
    pub frames_done: Option<u64>,
    pub frames_total: Option<u64>,
    /// What could not be done as asked (a pass the render result lacks).
    pub warnings: Vec<String>,
    /// Pass PNGs, passes EXR and exposure variants written next to the output.
    pub files: Vec<Value>,
    /// A PNG of the beauty when the output itself is EXR or TIFF.
    pub preview: Option<String>,
    pub error: Option<String>,
}

impl Cell {
    fn finished(&self) -> bool {
        matches!(
            self.state.as_str(),
            "succeeded" | "skipped" | "failed" | "cancelled"
        )
    }

    fn written(&self) -> bool {
        matches!(self.state.as_str(), "succeeded" | "skipped")
    }

    /// The fraction of the cell done, from what the worker last said.
    fn compose(&self) -> f64 {
        if self.finished() {
            return 1.0;
        }
        match self.frames_total {
            Some(total) if total > 0 => {
                ((self.frames_done.unwrap_or(0) as f64 + self.sample) / total as f64).min(1.0)
            }
            _ => self.sample,
        }
    }

    fn to_json(&self) -> Value {
        let mut v = json!({
            "camera": self.camera,
            "viewpoint": self.viewpoint,
            "state": self.state,
            "output": self.output,
            "bytes": self.bytes,
            "sha256": self.sha256,
            "elapsed_s": self.elapsed_s,
            "files": self.files,
            "error": self.error,
        });
        if let Some(total) = self.frames_total {
            v["frames"] = json!({"done": self.frames_done.unwrap_or(0), "total": total});
        }
        if !self.warnings.is_empty() {
            v["warnings"] = json!(self.warnings);
        }
        v
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JobRecord {
    pub id: String,
    pub kind: JobKind,
    pub state: JobState,
    /// The server process that runs (or ran) it.
    pub owner_pid: u32,
    pub created_unix_ms: u64,
    #[serde(default)]
    pub finished_unix_ms: Option<u64>,
    /// The main file the job writes (a render's output directory when it
    /// has several cells).
    #[serde(default)]
    pub output: Option<String>,
    /// Every file it should write (a render: the planned output of each cell).
    #[serde(default)]
    pub outputs: Vec<String>,
    #[serde(default)]
    pub engine: Option<String>,
    #[serde(default)]
    pub samples: Option<u32>,
    #[serde(default)]
    pub resolution: Option<[u32; 2]>,
    #[serde(default)]
    pub camera: Option<String>,
    #[serde(default)]
    pub size_bytes: Option<u64>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub log_tail: Vec<String>,
    #[serde(default)]
    pub progress: Progress,
    #[serde(default)]
    pub events: Vec<Event>,
    #[serde(default)]
    pub last_event: u64,
    /// {code, message} of a failure.
    #[serde(default)]
    pub error: Option<Value>,
    /// What the work reported (export receipt, save check, validation, the
    /// render worker's final data).
    #[serde(default)]
    pub result: Option<Value>,
    /// The scene snapshot the worker reads, kept until the job succeeds so a
    /// failed or interrupted job can be resumed.
    #[serde(default)]
    pub snapshot: Option<String>,
    /// The arguments it was started with.
    #[serde(default)]
    pub args: Value,
    #[serde(default)]
    pub source_revision: Option<u64>,
    #[serde(default)]
    pub artifacts: Vec<String>,
    #[serde(default)]
    pub resumed_from: Option<String>,
    /// For a save: the id of the work deferred inside Blender.
    #[serde(default)]
    pub bridge_id: Option<String>,
    /// For a render: its cameras or viewpoints.
    #[serde(default)]
    pub cells: Vec<Cell>,
    #[serde(default)]
    pub output_dir: Option<String>,
    /// For a render: the animation's [start, end, step], to find its frames.
    #[serde(default)]
    pub frames: Option<[i32; 3]>,
    /// What could not be done as asked: passes this Blender lacks, an
    /// unknown amount of free space, an unreadable BMCP_MIN_FREE_GB.
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// A fresh job id.
pub fn new_id(kind: JobKind) -> String {
    let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    format!(
        "{}-{}-{seq}-{:x}",
        kind.as_str(),
        std::process::id(),
        now_ms()
    )
}

impl JobRecord {
    fn new(kind: JobKind, args: Value) -> Self {
        Self::with_id(new_id(kind), kind, args)
    }

    fn with_id(id: String, kind: JobKind, args: Value) -> Self {
        Self {
            id,
            kind,
            state: JobState::Running,
            owner_pid: std::process::id(),
            created_unix_ms: now_ms(),
            finished_unix_ms: None,
            output: None,
            outputs: Vec::new(),
            engine: None,
            samples: None,
            resolution: None,
            camera: None,
            size_bytes: None,
            exit_code: None,
            log_tail: Vec::new(),
            progress: Progress::default(),
            events: Vec::new(),
            last_event: 0,
            error: None,
            result: None,
            snapshot: None,
            args,
            source_revision: None,
            artifacts: Vec::new(),
            resumed_from: None,
            bridge_id: None,
            cells: Vec::new(),
            output_dir: None,
            frames: None,
            warnings: Vec::new(),
        }
    }

    pub fn elapsed(&self) -> f64 {
        let end = self.finished_unix_ms.unwrap_or_else(now_ms);
        end.saturating_sub(self.created_unix_ms) as f64 / 1000.0
    }

    pub fn event(&mut self, message: impl Into<String>) {
        self.last_event += 1;
        self.events.push(Event {
            seq: self.last_event,
            unix_ms: now_ms(),
            message: message.into(),
        });
        if self.events.len() > EVENTS_KEPT {
            let excess = self.events.len() - EVENTS_KEPT;
            self.events.drain(..excess);
        }
    }

    fn resumable(&self) -> bool {
        matches!(self.state, JobState::Failed | JobState::Interrupted)
            && matches!(self.kind, JobKind::Render | JobKind::Export | JobKind::Bake)
            && self
                .snapshot
                .as_deref()
                .is_some_and(|s| Path::new(s).is_file())
    }

    /// The failure message, if any.
    pub fn error_message(&self) -> Option<&str> {
        self.error.as_ref().and_then(|e| e["message"].as_str())
    }

    /// (finished cells, total, overall fraction) of a render.
    pub fn cell_progress(&self) -> (usize, usize, f64) {
        let total = self.cells.len();
        let done = self.cells.iter().filter(|c| c.finished()).count();
        let running: f64 = self
            .cells
            .iter()
            .filter(|c| c.state == "running")
            .map(|c| c.fraction)
            .sum();
        let fraction = if total == 0 {
            0.0
        } else {
            ((done as f64 + running) / total as f64).min(1.0)
        };
        (done, total, fraction)
    }

    /// A render's progress, from its cells.
    fn sync_cell_progress(&mut self) {
        if self.kind != JobKind::Render || self.cells.is_empty() {
            return;
        }
        let (done, total, fraction) = self.cell_progress();
        self.progress.done = done as u64;
        self.progress.total = total as u64;
        self.progress.unit = "cells".into();
        self.progress.fraction = Some(round3(fraction));
    }

    /// The record as a tool reports it. events: None leaves them out, Some(n)
    /// lists those after event n.
    pub fn to_json(&self, events_after: Option<u64>) -> Value {
        let mut v = json!({
            "job_id": self.id,
            "kind": self.kind.as_str(),
            "state": self.state.as_str(),
            "output": self.output,
            "engine": self.engine,
            "samples": self.samples,
            "resolution": self.resolution,
            "camera": self.camera,
            "elapsed_s": (self.elapsed() * 100.0).round() / 100.0,
            "size_bytes": self.size_bytes,
            "exit_code": self.exit_code,
            "log_tail": self.log_tail,
            "progress": self.progress,
            "last_event": self.last_event,
            "error": self.error,
            "result": self.result,
            "artifacts": self.artifacts,
            "source_revision": self.source_revision,
            "created_unix_ms": self.created_unix_ms,
            "resumable": self.resumable(),
            "resumed_from": self.resumed_from,
        });
        if self.kind == JobKind::Render {
            let running = self
                .cells
                .iter()
                .find(|c| c.state == "running")
                .map(|c| json!({"camera": c.camera, "fraction": round3(c.fraction)}));
            v["cells"] = json!(self.cells.iter().map(Cell::to_json).collect::<Vec<_>>());
            v["running"] = json!(running);
            v["output_dir"] = json!(self.output_dir);
            let warnings = self.all_warnings();
            if !warnings.is_empty() {
                v["warnings"] = json!(warnings);
            }
            if let Some(result) = &self.result {
                for key in [
                    "legend",
                    "light_groups",
                    "passes",
                    "pass_format",
                    "exposures",
                ] {
                    if let Some(x) = result.get(key) {
                        v[key] = x.clone();
                    }
                }
            }
        } else if let Some(m) = v.as_object_mut() {
            // Render settings mean nothing for the other kinds.
            for k in ["engine", "samples", "resolution", "camera"] {
                m.remove(k);
            }
        }
        if let Some(after) = events_after {
            let list: Vec<&Event> = self.events.iter().filter(|e| e.seq > after).collect();
            v["events"] = json!(list);
        }
        v
    }

    /// One line for listings.
    pub fn line(&self) -> String {
        let progress = if self.progress.total > 0 {
            format!(
                " | {}/{} {}",
                self.progress.done, self.progress.total, self.progress.unit
            )
        } else {
            String::new()
        };
        format!(
            "{} | {} | {} | {:.2}s{progress} | {}",
            self.id,
            self.kind.as_str(),
            self.state.as_str(),
            self.elapsed(),
            self.output.as_deref().unwrap_or("-")
        )
    }

    /// The job's warnings and those of its cells, without repeats.
    fn all_warnings(&self) -> Vec<String> {
        let mut all = self.warnings.clone();
        for c in &self.cells {
            for w in &c.warnings {
                let w = if self.cells.len() > 1 {
                    format!("{}: {w}", c.camera)
                } else {
                    w.clone()
                };
                if !all.contains(&w) {
                    all.push(w);
                }
            }
        }
        all
    }

    /// Reads one line of render worker output. Returns false when it is
    /// plain log.
    fn apply_line(&mut self, line: &str) -> bool {
        // Other output on the same pipe can precede an event on its line.
        if let Some(at) = line.find(EVENT_PREFIX) {
            if let Ok(event) = serde_json::from_str::<Value>(&line[at + EVENT_PREFIX.len()..]) {
                self.apply_event(&event);
            }
            self.sync_cell_progress();
            return true;
        }
        if let Some((n, total)) = sample_progress(line)
            && let Some(cell) = self.cells.iter_mut().find(|c| c.state == "running")
        {
            cell.sample = n as f64 / total as f64;
            cell.fraction = cell.compose();
            self.sync_cell_progress();
        }
        false
    }

    fn apply_event(&mut self, e: &Value) {
        match e["event"].as_str() {
            Some("cell") => {
                let index = e["index"].as_u64().map(|i| i as usize);
                let Some(cell) = index.and_then(|i| self.cells.get_mut(i)) else {
                    return;
                };
                let before = (cell.state.clone(), cell.frames_done);
                if let Some(state) = e["state"].as_str() {
                    cell.state = state.to_string();
                }
                if let Some(o) = e["output"].as_str() {
                    cell.output = Some(o.to_string());
                }
                if let Some(b) = e["bytes"].as_u64() {
                    cell.bytes = Some(b);
                }
                if let Some(s) = e["sha256"].as_str() {
                    cell.sha256 = Some(s.to_string());
                }
                if let Some(t) = e["elapsed_s"].as_f64() {
                    cell.elapsed_s = Some(t);
                }
                if let Some(files) = e["files"].as_array() {
                    cell.files = files.clone();
                }
                if let Some(p) = e["preview"].as_str() {
                    cell.preview = Some(p.to_string());
                }
                if let Some(err) = e["error"].as_str() {
                    cell.error = Some(err.to_string());
                }
                if let Some(w) = e["warnings"].as_array() {
                    cell.warnings = w
                        .iter()
                        .filter_map(|w| w.as_str().map(String::from))
                        .collect();
                }
                if let (Some(done), Some(total)) =
                    (e["frames_done"].as_u64(), e["frames_total"].as_u64())
                {
                    // The next frame starts over from its first sample.
                    if cell.frames_done != Some(done) {
                        cell.sample = 0.0;
                    }
                    cell.frames_done = Some(done);
                    cell.frames_total = Some(total);
                }
                if cell.finished() {
                    cell.sample = 0.0;
                }
                cell.fraction = cell.compose();
                let message = if before.0 != cell.state {
                    Some(format!(
                        "cell {}: {}{}",
                        cell.camera,
                        cell.state,
                        match (&cell.error, &cell.output) {
                            (Some(err), _) if !cell.written() => format!(" ({err})"),
                            (_, Some(o)) if cell.written() => format!(" -> {o}"),
                            _ => String::new(),
                        }
                    ))
                } else if before.1 != cell.frames_done
                    && let (Some(done), Some(total)) = (cell.frames_done, cell.frames_total)
                {
                    Some(format!("cell {}: frame {done}/{total}", cell.camera))
                } else {
                    None
                };
                if let Some(m) = message {
                    self.event(m);
                }
            }
            Some("progress") => {
                if let Some(m) = e["message"].as_str() {
                    self.progress.message = Some(m.to_string());
                }
                // A single cell without frame counts is the whole job.
                let fraction = e["fraction"].as_f64().unwrap_or(0.0).clamp(0.0, 1.0);
                if let [cell] = self.cells.as_mut_slice()
                    && cell.state == "running"
                    && cell.frames_total.is_none()
                {
                    cell.fraction = cell.fraction.max(fraction);
                }
            }
            Some("done") => self.result = Some(e["data"].clone()),
            Some("error") => {
                self.error = e["message"]
                    .as_str()
                    .map(|m| json!({"code": "INTERNAL", "message": m}));
            }
            _ => {}
        }
    }

    /// The final state of a render once its worker has exited: unfinished
    /// cells fail or are cancelled with the job.
    fn settle_cells(&mut self, cancelled: bool, success: bool) -> JobState {
        if !cancelled && !success && self.error.is_none() {
            // The worker died before reporting (crash, missing bridge, bad file).
            let message = format!(
                "the render worker exited with code {}; see log_tail",
                self.exit_code
                    .map_or_else(|| "unknown".to_string(), |c| c.to_string())
            );
            self.error = Some(json!({"code": "INTERNAL", "message": message}));
        }
        let error = self.error_message().map(String::from);
        for cell in &mut self.cells {
            if !cell.finished() {
                cell.state = if cancelled { "cancelled" } else { "failed" }.into();
                if !cancelled && cell.error.is_none() {
                    cell.error = error.clone();
                }
            }
        }
        let all_ok = self.cells.iter().all(Cell::written);
        if self.cells.len() == 1 {
            let cell = &self.cells[0];
            if let Some(o) = &cell.output {
                self.output = Some(o.clone());
            }
            // A failed or cancelled cell may leave an older file at the same path.
            self.size_bytes = cell
                .written()
                .then(|| {
                    cell.bytes.or_else(|| {
                        self.output
                            .as_deref()
                            .and_then(|o| std::fs::metadata(o).ok())
                            .map(|m| m.len())
                    })
                })
                .flatten();
        }
        self.sync_cell_progress();
        if cancelled {
            JobState::Cancelled
        } else if success && all_ok {
            JobState::Succeeded
        } else {
            JobState::Failed
        }
    }

    /// The files a render wrote: each finished cell's output (every frame
    /// of an animation) and its pass and exposure files, with the hashes
    /// the worker computed. A file listed twice (an animation's frames are
    /// both its output and its files) counts once, with its hash.
    fn rendered_files(&self) -> Vec<(String, Option<String>)> {
        let mut out: Vec<(String, Option<String>)> = Vec::new();
        let mut add =
            |path: String, sha: Option<String>| match out.iter_mut().find(|(p, _)| *p == path) {
                Some((_, known)) => {
                    if known.is_none() {
                        *known = sha;
                    }
                }
                None => out.push((path, sha)),
            };
        for cell in self.cells.iter().filter(|c| c.written()) {
            if let Some(o) = cell.output.as_deref() {
                if o.ends_with("####") {
                    frame_files(o, self.frames)
                        .into_iter()
                        .for_each(|p| add(p, None));
                } else {
                    add(o.to_string(), cell.sha256.clone());
                }
            }
            for f in &cell.files {
                if let Some(p) = f["path"].as_str() {
                    add(p.to_string(), f["sha256"].as_str().map(String::from));
                }
            }
        }
        out
    }
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// The frame files on disk of a frame pattern (`dir/Cam_####`) within
/// `frames` ([start, end, step]).
fn frame_files(pattern: &str, frames: Option<[i32; 3]>) -> Vec<String> {
    let Some([start, end, step]) = frames else {
        return files::first_frame_on_disk(pattern, None)
            .map(|p| vec![p.to_string_lossy().into_owned()])
            .unwrap_or_default();
    };
    let (dir, prefix, _) = files::output_prefix(pattern);
    let mut out = Vec::new();
    for n in (start..=end).step_by(step.max(1) as usize) {
        let found = ["png", "jpg", "jpeg", "exr", "tif", "tiff"]
            .iter()
            .map(|ext| dir.join(format!("{prefix}{n:04}.{ext}")))
            .find(|p| p.is_file());
        if let Some(p) = found {
            out.push(p.to_string_lossy().into_owned());
        }
    }
    out
}

/// `start` admission: enough free space where the outputs go. `extra` is
/// what the job itself needs besides the minimum (its checkpoint). Unknown
/// free space does not stop the job but is said: Ok carries the warning.
pub fn admit(
    free_bytes: Option<u64>,
    min_gb: f64,
    extra: u64,
    path: &str,
) -> Result<Option<String>, String> {
    let Some(free) = free_bytes else {
        return Ok(Some(format!(
            "could not measure the free space at {path}; the {min_gb} GB minimum ({MIN_FREE_ENV}) was not checked"
        )));
    };
    let need = min_gb * 1e9 + extra as f64;
    if (free as f64) < need {
        return Err(format!(
            "Refusing to start: {:.2} GB free on the file system of {path}, below the {min_gb} GB minimum ({MIN_FREE_ENV}){}. Free some space or write the output elsewhere.",
            free as f64 / 1e9,
            if extra > 0 {
                format!(" plus {:.2} GB for the checkpoint", extra as f64 / 1e9)
            } else {
                String::new()
            }
        ));
    }
    Ok(None)
}

/// The minimum free space from a BMCP_MIN_FREE_GB value, and a warning when
/// the value is set but is not a number of GB (the default applies then).
pub fn parse_min_free_gb(value: Option<&str>) -> (f64, Option<String>) {
    let Some(raw) = value else {
        return (DEFAULT_MIN_FREE_GB, None);
    };
    match raw.trim().parse::<f64>() {
        Ok(v) if v.is_finite() && v >= 0.0 => (v, None),
        _ => (
            DEFAULT_MIN_FREE_GB,
            Some(format!(
                "{MIN_FREE_ENV}='{raw}' is not a number of GB (0 or more); using {DEFAULT_MIN_FREE_GB} GB"
            )),
        ),
    }
}

/// The minimum free space from the environment, and a warning about a
/// value that cannot be used.
pub fn min_free_gb() -> (f64, Option<String>) {
    parse_min_free_gb(std::env::var(MIN_FREE_ENV).ok().as_deref())
}

/// The Python that loads this server's own bridge file by path (not a
/// `bmcp_bridge` an add-on or sys.path might offer instead) as `m` and
/// checks that it is this version.
fn load_bridge(module_dir: &Path) -> anyhow::Result<String> {
    let file = module_dir.join(crate::sessions::module_file_name());
    let file_lit = serde_json::to_string(&file.to_string_lossy())?;
    let version_lit = serde_json::to_string(env!("CARGO_PKG_VERSION"))?;
    let module_lit = serde_json::to_string(crate::sessions::BRIDGE_MODULE)?;
    Ok(format!(
        "import sys, importlib.util as u; s = u.spec_from_file_location({module_lit}, {file_lit}); m = u.module_from_spec(s); sys.modules[{module_lit}] = m; s.loader.exec_module(m); assert m.__version__ == {version_lit}, 'the bridge is version ' + m.__version__ + ', not {version}'",
        version = env!("CARGO_PKG_VERSION")
    ))
}

/// The Python a render worker runs: loads the bridge and renders.
fn worker_script(module_dir: &Path, args_lit: &str, preview_lit: &str) -> anyhow::Result<String> {
    Ok(format!(
        "{}; m.render_job({args_lit}, {preview_lit})",
        load_bridge(module_dir)?
    ))
}

/// Whether a process with this id runs on this machine.
pub fn process_alive(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        // A reused pid that runs another program is not the server.
        let ours = std::env::current_exe()
            .ok()
            .and_then(|e| e.file_name().map(|n| n.to_owned()));
        match std::fs::read_link(format!("/proc/{pid}/exe")) {
            Ok(exe) => ours.is_none_or(|o| exe.file_name() == Some(o.as_os_str())),
            Err(_) => Path::new(&format!("/proc/{pid}")).exists(),
        }
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(windows)]
    {
        std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains(&pid.to_string()))
    }
}

/// A job this server runs, with the means to stop it.
struct Live {
    rec: JobRecord,
    cancel: Option<oneshot::Sender<()>>,
    /// For a save: the connection to the Blender that runs it.
    client: Option<Arc<Client>>,
    /// When the record was last saved.
    persisted: Instant,
}

/// Deletes a snapshot (a render's checkpoint) that never got as far as a
/// running job.
struct SnapshotGuard(Option<PathBuf>);

impl Drop for SnapshotGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Removes the (still empty) preview directory of a job that never started.
struct PreviewDirGuard(Option<PathBuf>);

impl Drop for PreviewDirGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

/// True when a file a job should write is already there, written after the
/// job began, and reads back as what it claims to be.
fn output_is_valid(path: &Path, since_ms: u64) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    let fresh = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .is_some_and(|t| t.as_millis() as u64 + 1000 >= since_ms);
    fresh
        && meta.len() > 0
        && match decode_check(path) {
            Some(r) => r.is_ok(),
            None => true,
        }
}

/// Turns a finished worker into the final state of its job.
type Interpret = Box<dyn FnOnce(&Jobs, &str, Exit) + Send>;

/// What a worker process left behind.
struct Exit {
    cancelled: bool,
    status: Option<std::process::ExitStatus>,
    result: Option<Value>,
    probe: Option<Value>,
}

pub struct Jobs {
    dir: PathBuf,
    live: Mutex<HashMap<String, Live>>,
    changed: Notify,
    pub artifacts: Arc<Artifacts>,
}

impl Jobs {
    /// Opens the registry in `dir`: jobs left running by a server that is
    /// gone become interrupted, and old records are pruned.
    pub fn open(dir: PathBuf, artifacts: Arc<Artifacts>) -> Arc<Self> {
        let _ = std::fs::create_dir_all(dir.join("snapshots"));
        let jobs = Arc::new(Self {
            dir,
            live: Mutex::default(),
            changed: Notify::new(),
            artifacts,
        });
        let mut records = jobs.disk_records();
        records.sort_by_key(|r| std::cmp::Reverse(r.created_unix_ms));
        let now = now_ms();
        let mut referenced = std::collections::HashSet::new();
        for (index, rec) in records.iter_mut().enumerate() {
            let terminal = rec.state != JobState::Running;
            let age = now.saturating_sub(rec.created_unix_ms);
            if terminal && (index >= KEPT || age > MAX_AGE_MS) {
                if let Some(s) = &rec.snapshot {
                    let _ = std::fs::remove_file(s);
                }
                let _ = std::fs::remove_file(jobs.file_of(&rec.id));
                continue;
            }
            if terminal
                && age > SNAPSHOT_MAX_AGE_MS
                && let Some(s) = rec.snapshot.take()
            {
                let _ = std::fs::remove_file(s);
                rec.event("snapshot deleted after 7 days: no longer resumable");
                jobs.persist(rec);
            }
            if let Some(s) = &rec.snapshot {
                referenced.insert(PathBuf::from(s));
            }
        }
        // Snapshots no record holds (a server that stopped between saving
        // one and starting its job), once they are a day old.
        for entry in std::fs::read_dir(jobs.dir.join("snapshots"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let stale = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|d| d > Duration::from_secs(24 * 3600));
            if stale && !referenced.contains(&entry.path()) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        jobs
    }

    fn file_of(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    /// A new, unique path for a scene snapshot.
    pub fn snapshot_path(&self) -> PathBuf {
        self.dir.join("snapshots").join(format!(
            "snap-{}-{}-{}.blend",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed),
            now_ms()
        ))
    }

    fn persist(&self, rec: &JobRecord) {
        let path = self.file_of(&rec.id);
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        if let Ok(bytes) = serde_json::to_vec_pretty(rec)
            && std::fs::write(&tmp, bytes).is_ok()
        {
            let _ = std::fs::rename(&tmp, &path);
        }
    }

    /// Reads a record from disk, marking it interrupted when the server
    /// that ran it is gone.
    fn read_disk(&self, path: &Path) -> Option<JobRecord> {
        let mut rec: JobRecord = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        let mine = rec.owner_pid == std::process::id();
        let orphaned = rec.state == JobState::Running
            && ((mine && !self.live.lock().unwrap().contains_key(&rec.id))
                || (!mine && !process_alive(rec.owner_pid)));
        if orphaned {
            rec.state = JobState::Interrupted;
            rec.finished_unix_ms = Some(now_ms());
            rec.event(format!(
                "interrupted: the server that ran it (pid {}) stopped",
                rec.owner_pid
            ));
            self.persist(&rec);
        }
        Some(rec)
    }

    fn disk_records(&self) -> Vec<JobRecord> {
        std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .filter_map(|p| self.read_disk(&p))
            .collect()
    }

    fn insert(
        &self,
        rec: JobRecord,
        cancel: Option<oneshot::Sender<()>>,
        client: Option<Arc<Client>>,
    ) {
        // Live first: a record of this process on disk but not live reads
        // as left behind by an earlier run.
        let mut live = self.live.lock().unwrap();
        self.persist(&rec);
        live.insert(
            rec.id.clone(),
            Live {
                rec,
                cancel,
                client,
                persisted: Instant::now(),
            },
        );
        drop(live);
        self.changed.notify_waiters();
    }

    /// Changes a job this server runs and saves it.
    fn update(&self, id: &str, f: impl FnOnce(&mut JobRecord)) {
        self.touch(id, |r| {
            f(r);
            true
        });
    }

    /// Changes a job this server runs. `f` says whether the change matters
    /// now (saved and announced at once); other changes are saved at most
    /// once per PERSIST_EVERY.
    fn touch(&self, id: &str, f: impl FnOnce(&mut JobRecord) -> bool) {
        let mut live = self.live.lock().unwrap();
        let mut notify = false;
        if let Some(l) = live.get_mut(id) {
            notify = f(&mut l.rec);
            if notify || l.persisted.elapsed() >= PERSIST_EVERY {
                self.persist(&l.rec);
                l.persisted = Instant::now();
            }
        }
        drop(live);
        if notify {
            self.changed.notify_waiters();
        }
    }

    pub fn get(&self, id: &str) -> Option<JobRecord> {
        if let Some(l) = self.live.lock().unwrap().get(id) {
            return Some(l.rec.clone());
        }
        // Ids name files: refuse anything that would leave the directory.
        if id.contains(['/', '\\']) || id.contains("..") {
            return None;
        }
        self.read_disk(&self.file_of(id))
    }

    /// Every job this server or an earlier one recorded, oldest first.
    pub fn all(&self) -> Vec<JobRecord> {
        let mut by_id: HashMap<String, JobRecord> = self
            .disk_records()
            .into_iter()
            .map(|r| (r.id.clone(), r))
            .collect();
        for l in self.live.lock().unwrap().values() {
            by_id.insert(l.rec.id.clone(), l.rec.clone());
        }
        let mut list: Vec<JobRecord> = by_id.into_values().collect();
        list.sort_by_key(|r| (r.created_unix_ms, r.id.clone()));
        list
    }

    /// Ids of the jobs this server is running now.
    pub fn running(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .live
            .lock()
            .unwrap()
            .values()
            .filter(|l| l.rec.state == JobState::Running)
            .map(|l| l.rec.id.clone())
            .collect();
        ids.sort();
        ids
    }

    /// The job once it has an event after `since` or has finished, or as it
    /// is when `wait_ms` runs out.
    pub async fn wait(&self, id: &str, since: u64, wait_ms: u64) -> anyhow::Result<JobRecord> {
        let deadline =
            tokio::time::Instant::now() + Duration::from_millis(wait_ms.min(MAX_WAIT_MS));
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let rec = self
                .get(id)
                .with_context(|| format!("unknown job '{id}'"))?;
            if rec.state != JobState::Running
                || rec.last_event > since
                || tokio::time::Instant::now() >= deadline
            {
                return Ok(rec);
            }
            // Jobs of another server change on disk only: look again now and then.
            tokio::select! {
                _ = notified => {}
                _ = tokio::time::sleep_until(deadline) => {}
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
        }
    }

    /// Stops a running job of this server.
    pub async fn cancel(&self, id: &str) -> anyhow::Result<(String, Value)> {
        let (sender, client, rec) = {
            let mut live = self.live.lock().unwrap();
            match live.get_mut(id) {
                Some(l) if l.rec.state == JobState::Running => {
                    (l.cancel.take(), l.client.clone(), l.rec.clone())
                }
                Some(l) => {
                    return Ok((
                        format!(
                            "{} job {id} is already {}.",
                            capitalized(l.rec.kind.as_str()),
                            l.rec.state.as_str()
                        ),
                        l.rec.to_json(None),
                    ));
                }
                None => {
                    let rec = self
                        .get(id)
                        .with_context(|| format!("unknown job '{id}'"))?;
                    if rec.state == JobState::Running {
                        bail!(
                            "job {id} belongs to another server (pid {}); cancel it there",
                            rec.owner_pid
                        );
                    }
                    return Ok((
                        format!(
                            "{} job {id} is already {}.",
                            capitalized(rec.kind.as_str()),
                            rec.state.as_str()
                        ),
                        rec.to_json(None),
                    ));
                }
            }
        };
        if rec.kind == JobKind::Save {
            // The save runs inside Blender: it can be withdrawn while it waits.
            let (Some(client), Some(bridge_id)) = (client, rec.bridge_id.clone()) else {
                bail!("job {id} cannot be reached any more");
            };
            let reply = client
                .call(
                    Op::Deferred(DeferredArgs {
                        id: bridge_id,
                        cancel: true,
                    }),
                    None,
                )
                .await;
            match reply {
                Ok(r) if r.data.as_ref().is_some_and(|d| d["state"] == "cancelled") => {
                    self.finish(id, JobState::Cancelled, None, "cancelled before it started");
                }
                Ok(_) => bail!("the save of job {id} has already started and cannot be stopped"),
                Err(CallError::Failed(f)) => bail!("{}", f.message),
                Err(CallError::Transport(m)) => bail!("{m}"),
            }
        } else if let Some(tx) = sender {
            let _ = tx.send(());
            // The supervisor finishes the record once the worker is gone;
            // report the outcome now already.
            self.update(id, |r| r.state = JobState::Cancelled);
        }
        let rec = self
            .get(id)
            .with_context(|| format!("unknown job '{id}'"))?;
        Ok((
            format!("Cancelled {} job {id}.", rec.kind.as_str()),
            rec.to_json(None),
        ))
    }

    /// Marks a job finished: state, error, timing, snapshot clean-up.
    fn finish(&self, id: &str, state: JobState, error: Option<Value>, message: &str) {
        self.update(id, |r| {
            // A finished job stays as it ended, except that a cancel wins
            // over the failure of a status poll that raced with it.
            if r.finished_unix_ms.is_some() {
                if state != JobState::Cancelled {
                    return;
                }
                r.error = None;
            }
            r.state = state;
            r.finished_unix_ms = Some(now_ms());
            if error.is_some() {
                r.error = error;
            }
            r.event(format!("{}: {message}", state.as_str()));
            // Only a failed or interrupted job may be resumed.
            if state != JobState::Failed
                && let Some(s) = r.snapshot.take()
            {
                let _ = std::fs::remove_file(s);
            }
        });
    }

    /// Records the files a job wrote as artifacts: `files` with the hashes
    /// already known, else its outputs (the first with `sha_of_first`).
    fn record_outputs(
        &self,
        id: &str,
        files: Option<Vec<(String, Option<String>)>>,
        sha_of_first: Option<String>,
    ) {
        let Some(rec) = self.get(id) else { return };
        let files = files.unwrap_or_else(|| {
            rec.outputs
                .iter()
                .enumerate()
                .map(|(i, p)| (p.clone(), (i == 0).then(|| sha_of_first.clone()).flatten()))
                .collect()
        });
        let mut ids = Vec::new();
        for (path, sha) in files {
            if let Some(a) = self.artifacts.record(
                rec.kind.as_str(),
                &path,
                sha,
                rec.source_revision,
                Some(id),
                None,
            ) {
                ids.push(a.id);
            }
        }
        let first_size = rec
            .output
            .as_deref()
            .and_then(|p| std::fs::metadata(p).ok())
            .filter(|m| m.is_file())
            .map(|m| m.len());
        self.update(id, |r| {
            r.artifacts = ids;
            if r.size_bytes.is_none() {
                r.size_bytes = first_size;
            }
        });
    }

    /// Starts supervising a spawned worker. `interpret` turns its exit into
    /// the final state; it runs on a blocking thread and may read files.
    fn supervise(
        self: &Arc<Self>,
        id: String,
        mut child: tokio::process::Child,
        mut cancel_rx: oneshot::Receiver<()>,
        interpret: Interpret,
    ) {
        let jobs = Arc::clone(self);
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        tokio::spawn(async move {
            let result = Arc::new(Mutex::new(None::<Value>));
            let probe = Arc::new(Mutex::new(None::<Value>));
            let reader = |stream: Option<Box<dyn tokio::io::AsyncRead + Unpin + Send>>| {
                let (jobs, id) = (Arc::clone(&jobs), id.clone());
                let (result, probe) = (Arc::clone(&result), Arc::clone(&probe));
                stream.map(|s| {
                    tokio::spawn(async move {
                        // Byte lines decoded lossily: a log line that is not
                        // UTF-8 must not stop the reading (and the worker).
                        let mut reader = BufReader::new(s);
                        let mut buf = Vec::new();
                        loop {
                            buf.clear();
                            match reader.read_until(b'\n', &mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {}
                            }
                            let line = String::from_utf8_lossy(&buf)
                                .trim_end_matches(['\n', '\r'])
                                .to_string();
                            if let Some(p) = line.strip_prefix("BMCP_PROGRESS ") {
                                if let Ok(p) = serde_json::from_str::<Progress>(p) {
                                    jobs.update(&id, |r| {
                                        r.event(format!(
                                            "progress {}/{} {}",
                                            p.done, p.total, p.unit
                                        ));
                                        r.progress = p;
                                    });
                                }
                                continue;
                            }
                            if let Some(r) = line.strip_prefix("BMCP_RESULT ") {
                                *result.lock().unwrap() = serde_json::from_str(r).ok();
                                continue;
                            }
                            if let Some(r) = line.strip_prefix("BMCP_VALIDATE ") {
                                *probe.lock().unwrap() = serde_json::from_str(r).ok();
                                continue;
                            }
                            jobs.touch(&id, |r| {
                                let before = r.last_event;
                                if r.kind == JobKind::Render && r.apply_line(&line) {
                                    return r.last_event != before;
                                }
                                if r.log_tail.len() >= 40 {
                                    r.log_tail.remove(0);
                                }
                                r.log_tail.push(line);
                                false
                            });
                        }
                    })
                })
            };
            let t_out = reader(stdout.map(|s| Box::new(s) as _));
            let t_err = reader(stderr.map(|s| Box::new(s) as _));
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
            jobs.update(&id, |r| {
                r.exit_code = status.and_then(|s| s.code());
            });
            let exit = Exit {
                cancelled,
                status,
                result: result.lock().unwrap().take(),
                probe: probe.lock().unwrap().take(),
            };
            let j2 = Arc::clone(&jobs);
            let _ = tokio::task::spawn_blocking(move || interpret(&j2, &id, exit)).await;
        });
    }

    fn worker_command(
        blender: &Path,
        file: Option<&Path>,
        factory: bool,
        script: &str,
    ) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(blender);
        cmd.arg("--background");
        if factory {
            cmd.arg("--factory-startup");
        }
        if let Some(f) = file {
            cmd.arg(f);
        }
        cmd.args(["--python-exit-code", "1", "--python-expr"])
            .arg(script)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cmd
    }

    /// Starts a render worker on `checkpoint` (a snapshot of the scene).
    /// `args` has its output resolved and `plan` is what the editing Blender
    /// planned (cells and outputs). A resumed job runs with skip_existing,
    /// so cells whose output already checks out are not rendered again.
    #[allow(clippy::too_many_arguments)]
    pub fn start_render(
        self: &Arc<Self>,
        id: String,
        blender_explicit: Option<&Path>,
        factory_startup: bool,
        checkpoint: PathBuf,
        a: &RenderArgs,
        plan: &Value,
        source_revision: Option<u64>,
        resumed_from: Option<&JobRecord>,
    ) -> anyhow::Result<Value> {
        // A resumed job's snapshot goes back to the old job if this one fails to start.
        let mut checkpoint_guard =
            SnapshotGuard(resumed_from.is_none().then(|| checkpoint.clone()));
        let blender = find_blender(blender_explicit)?;
        let module_dir = crate::sessions::runtime_bridge_dir()?;
        let output = a.output.clone().unwrap_or_default();
        let output_dir = plan["output_dir"].as_str().map(String::from);
        let dir = match &output_dir {
            Some(d) => Some(PathBuf::from(d)),
            None => Path::new(&output)
                .parent()
                .filter(|d| !d.as_os_str().is_empty())
                .map(Path::to_path_buf),
        };
        if let Some(dir) = dir {
            std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let preview_dir = std::env::temp_dir().join(format!("bmcp_{id}_previews"));
        std::fs::create_dir_all(&preview_dir)?;
        let mut preview_guard = PreviewDirGuard(Some(preview_dir.clone()));
        let mut run = a.clone();
        run.action = bmcp_proto::RenderAction::Run;
        run.preview_size = Some(0);
        // The worker's scene is the snapshot: the guard was for the editing one.
        run.guard = Guard::default();
        if resumed_from.is_some() {
            run.skip_existing = true;
        }
        let args_lit = serde_json::to_string(&serde_json::to_string(&run)?)?;
        let preview_lit = serde_json::to_string(&preview_dir.to_string_lossy().replace('\\', "/"))?;
        let script = worker_script(&module_dir, &args_lit, &preview_lit)?;

        let mut cmd = tokio::process::Command::new(&blender);
        cmd.arg("--background");
        if factory_startup {
            cmd.arg("--factory-startup");
        }
        // Blender 4.2+ logs render progress (Sample n/N) only when asked.
        cmd.args(["--log", "render"])
            .arg(&checkpoint)
            .args(["--python-exit-code", "1", "--python-expr"])
            .arg(&script)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let child = cmd
            .spawn()
            .with_context(|| format!("spawning background render worker {}", blender.display()))?;
        // From here the job owns the checkpoint: kept while it may be
        // resumed, deleted when it ends otherwise.
        checkpoint_guard.0 = None;
        preview_guard.0 = None;

        let cells: Vec<Cell> = plan["cells"]
            .as_array()
            .map(|cells| {
                cells
                    .iter()
                    .map(|c| Cell {
                        camera: c["camera"].as_str().unwrap_or("").to_string(),
                        viewpoint: c["viewpoint"].as_str().map(String::from),
                        state: "pending".into(),
                        output: c["output"].as_str().map(String::from),
                        ..Default::default()
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut rec = JobRecord::with_id(id.clone(), JobKind::Render, serde_json::to_value(a)?);
        rec.frames = a.frames;
        rec.warnings = plan["warnings"]
            .as_array()
            .map(|w| {
                w.iter()
                    .filter_map(|w| w.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        rec.output = Some(match (&output_dir, cells.as_slice()) {
            (Some(d), _) => d.clone(),
            (None, [one]) => one.output.clone().unwrap_or(output),
            _ => output,
        });
        rec.outputs = cells.iter().filter_map(|c| c.output.clone()).collect();
        rec.engine = plan["engine"]
            .as_str()
            .map(String::from)
            .or(a.engine.clone());
        rec.samples = a.samples;
        rec.resolution = a.resolution;
        rec.camera = a.camera.clone();
        rec.cells = cells;
        rec.output_dir = output_dir;
        rec.source_revision = source_revision;
        rec.snapshot = Some(checkpoint.to_string_lossy().into_owned());
        rec.sync_cell_progress();
        if let Some(old) = resumed_from {
            rec.resumed_from = Some(old.id.clone());
            rec.event(format!(
                "resumed from {}: cells whose output checks out are skipped",
                old.id
            ));
        }
        rec.event("started");
        let initial = rec.to_json(None);
        let (tx, rx) = oneshot::channel::<()>();
        self.insert(rec, Some(tx), None);

        let planned_outputs: Vec<String> = initial["cells"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["output"].as_str().map(String::from))
            .collect();
        self.supervise(
            id,
            child,
            rx,
            Box::new(move |jobs, id, exit| {
                let mut state = JobState::Failed;
                let mut files = Vec::new();
                jobs.update(id, |r| {
                    // A cancel that raced the worker's exit still counts.
                    let cancelled = exit.cancelled || r.state == JobState::Cancelled;
                    state = r.settle_cells(cancelled, exit.status.is_some_and(|s| s.success()));
                    // A killed or failed worker leaves temporary files and
                    // previews of cells that did not finish.
                    if state != JobState::Succeeded {
                        for output in &planned_outputs {
                            files::remove_parts(output);
                        }
                    }
                    for cell in &mut r.cells {
                        if !cell.written()
                            && let Some(p) = cell.preview.take()
                        {
                            let _ = std::fs::remove_file(p);
                        }
                    }
                    files = r.rendered_files();
                });
                // The previews of EXR/TIFF outputs that finished stay: an
                // empty directory goes.
                let _ = std::fs::remove_dir(&preview_dir);
                if !files.is_empty() {
                    jobs.record_outputs(id, Some(files), None);
                }
                let error = jobs.get(id).and_then(|r| r.error);
                let message = match state {
                    JobState::Succeeded => "rendered".to_string(),
                    JobState::Cancelled => "cancelled".to_string(),
                    _ => error
                        .as_ref()
                        .and_then(|e| e["message"].as_str())
                        .unwrap_or("the render failed")
                        .to_string(),
                };
                let error = (state == JobState::Failed).then_some(error).flatten();
                jobs.finish(id, state, error, &message);
            }),
        );
        Ok(initial)
    }

    /// The plan of a render job to run again: its cells and planned outputs.
    pub fn plan_of(rec: &JobRecord) -> Value {
        let cells: Vec<Value> = rec
            .cells
            .iter()
            .enumerate()
            .map(|(i, c)| {
                json!({
                    "camera": c.camera,
                    "viewpoint": c.viewpoint,
                    "output": rec.outputs.get(i).or(c.output.as_ref()),
                })
            })
            .collect();
        json!({
            "cells": cells,
            "output_dir": rec.output_dir,
            "engine": rec.engine,
            "warnings": rec.warnings,
        })
    }

    /// An export or bake run by the bridge library in a worker Blender on a
    /// snapshot. The scene being edited is not touched.
    #[allow(clippy::too_many_arguments)]
    pub fn start_bridge_worker(
        self: &Arc<Self>,
        blender_explicit: Option<&Path>,
        factory_startup: bool,
        bridge_dir: &Path,
        snapshot: PathBuf,
        op: Op,
        source_revision: Option<u64>,
        resumed_from: Option<&JobRecord>,
    ) -> anyhow::Result<Value> {
        // A resumed job's snapshot goes back to the old job if this one fails to start.
        let mut guard = SnapshotGuard(resumed_from.is_none().then(|| snapshot.clone()));
        let blender = find_blender(blender_explicit)?;
        let (kind, output, unit) = match &op {
            Op::File(f) => (JobKind::Export, f.path.clone().unwrap_or_default(), "files"),
            Op::Bake(b) => (
                JobKind::Bake,
                b.output.clone().unwrap_or_default(),
                "images",
            ),
            other => bail!("{} cannot run as a background worker", other.name()),
        };
        let mut rec = JobRecord::new(kind, serde_json::to_value(&op)?);
        rec.output = Some(output.clone());
        rec.outputs = vec![output.clone()];
        rec.source_revision = source_revision;
        rec.snapshot = Some(snapshot.to_string_lossy().into_owned());
        rec.progress = Progress {
            done: 0,
            total: 1,
            unit: unit.into(),
            ..Default::default()
        };
        if let Some(old) = resumed_from {
            rec.resumed_from = Some(old.id.clone());
            if output_is_valid(Path::new(&output), old.created_unix_ms) {
                rec.event(format!(
                    "resumed from {}: the output is already valid",
                    old.id
                ));
                rec.progress.done = 1;
                guard.0 = None;
                let id = rec.id.clone();
                self.insert(rec, None, None);
                self.record_outputs(&id, None, None);
                self.finish(
                    &id,
                    JobState::Succeeded,
                    None,
                    "the output was already valid",
                );
                return Ok(self.get(&id).map(|r| r.to_json(None)).unwrap_or_default());
            }
            rec.event(format!("resumed from {}", old.id));
        }
        rec.event("started");
        let op_lit = serde_json::to_string(&serde_json::to_string(&op)?)?;
        let unit_lit = serde_json::to_string(unit)?;
        let script = [
            load_bridge(bridge_dir)?,
            "import json".to_string(),
            format!("print('BMCP_PROGRESS ' + json.dumps({{'done': 0, 'total': 1, 'unit': {unit_lit}}}), flush=True)"),
            format!("r = m.run_once({op_lit})"),
            "print('BMCP_RESULT ' + r, flush=True)".to_string(),
            "if json.loads(r).get('ok'):".to_string(),
            format!("    print('BMCP_PROGRESS ' + json.dumps({{'done': 1, 'total': 1, 'unit': {unit_lit}}}), flush=True)"),
        ]
        .join("\n");
        let child = Self::worker_command(&blender, Some(&snapshot), factory_startup, &script)
            .spawn()
            .with_context(|| format!("spawning a background worker {}", blender.display()))?;
        guard.0 = None;
        let (tx, rx) = oneshot::channel::<()>();
        let id = rec.id.clone();
        let initial = rec.to_json(None);
        self.insert(rec, Some(tx), None);
        self.supervise(
            id,
            child,
            rx,
            Box::new(move |jobs, id, exit| {
                if exit.cancelled {
                    jobs.finish(id, JobState::Cancelled, None, "cancelled");
                    return;
                }
                match exit.result {
                    Some(r) if r["ok"] == true => {
                        let sha = r["data"]["sha256"].as_str().map(String::from);
                        jobs.update(id, |rec| {
                            rec.result = Some(json!({"text": r["text"], "data": r["data"]}));
                        });
                        jobs.record_outputs(id, None, sha);
                        jobs.finish(id, JobState::Succeeded, None, "done");
                    }
                    Some(r) => {
                        let message = r["message"].as_str().unwrap_or("failed").to_string();
                        let error = json!({"code": r["code"], "message": message});
                        jobs.finish(id, JobState::Failed, Some(error), &message);
                    }
                    None => {
                        let message = format!(
                            "the worker exited ({}) without a result",
                            exit.status
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| "unknown status".into())
                        );
                        let error = json!({"code": "INTERNAL", "message": message});
                        jobs.finish(id, JobState::Failed, Some(error), &message);
                    }
                }
            }),
        );
        Ok(initial)
    }

    /// Opens a .blend in a fresh factory-default Blender (scripts disabled)
    /// and checks its size, header and hash: a cold reopen as a job.
    pub fn start_validate(
        self: &Arc<Self>,
        blender_explicit: Option<&Path>,
        path: &str,
    ) -> anyhow::Result<Value> {
        let blender = find_blender(blender_explicit)?;
        if !Path::new(path).is_file() {
            bail!("file not found: {path}");
        }
        let mut rec = JobRecord::new(JobKind::Validate, json!({"path": path}));
        rec.output = Some(path.to_string());
        rec.progress = Progress {
            done: 0,
            total: 2,
            unit: "steps".into(),
            ..Default::default()
        };
        rec.event("started");
        let mut cmd = Self::worker_command(
            &blender,
            Some(Path::new(path)),
            true,
            bmcp_proto::COLD_PROBE,
        );
        let child = cmd
            .arg("--disable-autoexec")
            .spawn()
            .with_context(|| format!("spawning {}", blender.display()))?;
        let (tx, rx) = oneshot::channel::<()>();
        let id = rec.id.clone();
        let initial = rec.to_json(None);
        self.insert(rec, Some(tx), None);
        let path = path.to_string();
        self.supervise(
            id,
            child,
            rx,
            Box::new(move |jobs, id, exit| {
                if exit.cancelled {
                    jobs.finish(id, JobState::Cancelled, None, "cancelled");
                    return;
                }
                jobs.update(id, |r| {
                    r.progress.done = 1;
                    r.event("progress 1/2 steps: reopened");
                });
                let header = decode_check(Path::new(&path));
                let hashed = crate::sha256::file(Path::new(&path));
                let reopened = exit.status.is_some_and(|s| s.success()) && exit.probe.is_some();
                let mut data = json!({"path": path, "cold_reopen": exit.probe});
                if let Ok((size, sha)) = &hashed {
                    data["size_bytes"] = json!(size);
                    data["sha256"] = json!(sha);
                }
                if let Some(Ok(h)) = &header {
                    data["header"] = json!(h);
                }
                let valid = reopened && matches!(header, Some(Ok(_))) && hashed.is_ok();
                data["valid"] = json!(valid);
                jobs.update(id, |r| {
                    r.progress.done = 2;
                    r.size_bytes = hashed.as_ref().ok().map(|h| h.0);
                    r.result = Some(data);
                });
                if valid {
                    jobs.finish(
                        id,
                        JobState::Succeeded,
                        None,
                        "the file opens and checks out",
                    );
                } else {
                    let message = match (&header, reopened) {
                        (Some(Err(e)), _) => e.clone(),
                        (_, false) => "a fresh Blender could not open the file".to_string(),
                        _ => "the file could not be read".to_string(),
                    };
                    let error = json!({"code": "INVALID_ARGUMENT", "message": message});
                    jobs.finish(id, JobState::Failed, Some(error), &message);
                }
            }),
        );
        Ok(initial)
    }

    /// Follows a save_copy the bridge deferred to its next tick, asking it
    /// for the outcome until there is one.
    pub fn start_save(
        self: &Arc<Self>,
        client: Arc<Client>,
        bridge_id: String,
        path: &str,
        args: &FileArgs,
        source_revision: Option<u64>,
    ) -> Value {
        let mut rec = JobRecord::new(
            JobKind::Save,
            serde_json::to_value(args).unwrap_or_default(),
        );
        rec.output = Some(path.to_string());
        rec.outputs = vec![path.to_string()];
        rec.bridge_id = Some(bridge_id.clone());
        rec.source_revision = source_revision;
        rec.progress = Progress {
            done: 0,
            total: 1,
            unit: "files".into(),
            ..Default::default()
        };
        rec.event("queued for the next tick of Blender");
        let id = rec.id.clone();
        let initial = rec.to_json(None);
        self.insert(rec, None, Some(client.clone()));
        let jobs = Arc::clone(self);
        tokio::spawn(async move {
            let mut announced = false;
            loop {
                tokio::time::sleep(Duration::from_millis(150)).await;
                if jobs.get(&id).is_none_or(|r| r.state != JobState::Running) {
                    return;
                }
                let reply = client
                    .call(
                        Op::Deferred(DeferredArgs {
                            id: bridge_id.clone(),
                            cancel: false,
                        }),
                        None,
                    )
                    .await;
                let data = match reply {
                    Ok(r) => r.data.unwrap_or_default(),
                    Err(e) => {
                        let message = match e {
                            CallError::Failed(f) => f.message,
                            CallError::Transport(m) => {
                                format!(
                                    "lost the connection to Blender before the save finished: {m}"
                                )
                            }
                        };
                        let error = json!({"code": "UNAVAILABLE", "message": message});
                        jobs.finish(&id, JobState::Failed, Some(error), &message);
                        return;
                    }
                };
                match data["state"].as_str() {
                    Some("pending") => {}
                    Some("running") => {
                        if !announced {
                            announced = true;
                            jobs.update(&id, |r| r.event("saving"));
                        }
                    }
                    Some("succeeded") => {
                        let result = data["result"].clone();
                        let sha = result["sha256"].as_str().map(String::from);
                        jobs.update(&id, |r| {
                            r.progress.done = 1;
                            if let Some(rev) = result["source_revision"].as_u64() {
                                r.source_revision = Some(rev);
                            }
                            r.result = Some(result.clone());
                        });
                        let jobs2 = Arc::clone(&jobs);
                        let id2 = id.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            jobs2.record_outputs(&id2, None, sha);
                            jobs2.finish(&id2, JobState::Succeeded, None, "saved");
                        })
                        .await;
                        return;
                    }
                    Some("cancelled") => {
                        jobs.finish(
                            &id,
                            JobState::Cancelled,
                            None,
                            "cancelled before it started",
                        );
                        return;
                    }
                    _ => {
                        let error = data["error"].clone();
                        let message = error["message"]
                            .as_str()
                            .unwrap_or("the save failed")
                            .to_string();
                        jobs.finish(&id, JobState::Failed, Some(error), &message);
                        return;
                    }
                }
            }
        });
        initial
    }

    /// Takes the snapshot of a failed or interrupted render, export or bake
    /// job for a new job that runs it again.
    pub fn take_for_resume(&self, id: &str) -> anyhow::Result<(JobRecord, PathBuf)> {
        let rec = self
            .get(id)
            .with_context(|| format!("unknown job '{id}'"))?;
        if !matches!(rec.kind, JobKind::Render | JobKind::Export | JobKind::Bake) {
            bail!(
                "resume_job runs render, export and bake jobs again; job {id} is a {}",
                rec.kind.as_str()
            );
        }
        if !matches!(rec.state, JobState::Failed | JobState::Interrupted) {
            bail!(
                "only a failed or interrupted job can be resumed; job {id} is {}",
                rec.state.as_str()
            );
        }
        let snapshot = rec
            .snapshot
            .clone()
            .map(PathBuf::from)
            .filter(|p| p.is_file())
            .with_context(|| {
                format!("the snapshot of job {id} is gone, so it cannot be resumed")
            })?;
        let mut old = rec.clone();
        old.snapshot = None;
        old.event("snapshot handed to a resumed job");
        if let Some(l) = self.live.lock().unwrap().get_mut(id) {
            l.rec = old.clone();
        }
        self.persist(&old);
        Ok((rec, snapshot))
    }

    /// Puts a snapshot back on its job when the resumed one could not start.
    pub fn give_back(&self, rec: &JobRecord, snapshot: &Path) {
        let mut back = self.get(&rec.id).unwrap_or_else(|| rec.clone());
        back.snapshot = Some(snapshot.to_string_lossy().into_owned());
        if let Some(l) = self.live.lock().unwrap().get_mut(&rec.id) {
            l.rec = back.clone();
        }
        self.persist(&back);
    }

    /// render action=status: one job, or the render jobs of this server.
    pub fn render_status(&self, job_id: Option<&str>) -> anyhow::Result<(String, Value)> {
        if let Some(id) = job_id {
            let job = self
                .get(id)
                .filter(|j| j.kind == JobKind::Render)
                .with_context(|| format!("unknown render job '{id}'"))?;
            let (done, total, fraction) = job.cell_progress();
            let mut text = format!(
                "Job {} | state={} | {done}/{total} cell(s), {:.0}% | elapsed={:.2}s | output={}{}",
                job.id,
                job.state.as_str(),
                fraction * 100.0,
                job.elapsed(),
                job.output.as_deref().unwrap_or("-"),
                job.size_bytes
                    .map(|b| format!(" ({b} bytes)"))
                    .unwrap_or_default()
            );
            if total > 1 || job.cells.iter().any(|c| !c.files.is_empty()) {
                for c in &job.cells {
                    text.push_str(&format!(
                        "\n  {}: {}{}{}",
                        c.camera,
                        c.state,
                        if c.state == "running" {
                            format!(" {:.0}%", c.fraction * 100.0)
                        } else {
                            String::new()
                        },
                        c.output
                            .as_deref()
                            .map(|o| format!(" -> {o}"))
                            .unwrap_or_default()
                    ));
                }
            }
            if let Some(e) = job.error_message() {
                text.push_str(&format!("\nError: {e}"));
            }
            return Ok((text, job.to_json(None)));
        }
        // Earlier servers' jobs are listed by session action=jobs.
        let list: Vec<JobRecord> = self
            .all()
            .into_iter()
            .filter(|j| j.kind == JobKind::Render && j.owner_pid == std::process::id())
            .collect();
        if list.is_empty() {
            return Ok(("No background render jobs.".into(), json!({"jobs": []})));
        }
        let lines: Vec<String> = list
            .iter()
            .map(|j| {
                let (done, total, _) = j.cell_progress();
                format!(
                    "{} | {} | {done}/{total} cell(s) | {:.2}s | {}",
                    j.id,
                    j.state.as_str(),
                    j.elapsed(),
                    j.output.as_deref().unwrap_or("-")
                )
            })
            .collect();
        let arr: Vec<Value> = list.iter().map(|j| j.to_json(None)).collect();
        Ok((lines.join("\n"), json!({"jobs": arr})))
    }

    /// The file action=image shows: a cell's output (or its PNG preview
    /// when the output is EXR/TIFF), or one of its pass PNGs. Returns the
    /// file, the job's status JSON with the choice, and the SHA-256 of the
    /// output file it stands for.
    pub fn output_for_image(
        &self,
        job_id: &str,
        camera: Option<&str>,
        pass: Option<&str>,
    ) -> anyhow::Result<(PathBuf, Value, Option<String>)> {
        let job = self
            .get(job_id)
            .filter(|j| j.kind == JobKind::Render)
            .with_context(|| format!("unknown render job '{job_id}'"))?;
        let mut data = job.to_json(None);
        let output = PathBuf::from(job.output.clone().unwrap_or_default());
        if job.cells.is_empty() {
            if job.state != JobState::Succeeded {
                bail!(
                    "render job '{job_id}' is {}: there is no finished image",
                    job.state.as_str()
                );
            }
            if !output.is_file() {
                bail!(
                    "render job '{job_id}' output file not found at {}",
                    output.display()
                );
            }
            return Ok((output, data, None));
        }
        let names = || {
            job.cells
                .iter()
                .map(|c| c.camera.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let cell = match camera {
            Some(name) => job
                .cells
                .iter()
                .find(|c| c.camera == name)
                .or_else(|| {
                    job.cells
                        .iter()
                        .find(|c| c.camera.eq_ignore_ascii_case(name))
                })
                .with_context(|| {
                    format!(
                        "render job '{job_id}' has no cell '{name}' (cells: {})",
                        names()
                    )
                })?,
            None if job.cells.len() == 1 => &job.cells[0],
            None => bail!(
                "render job '{job_id}' has {} cells: give camera, one of {}",
                job.cells.len(),
                names()
            ),
        };
        if !cell.written() {
            if job.state == JobState::Running {
                bail!(
                    "render job '{job_id}' is still running (cell {} is {})",
                    cell.camera,
                    cell.state
                );
            }
            bail!(
                "cell {} of render job '{job_id}' {}{}",
                cell.camera,
                cell.state,
                cell.error
                    .as_deref()
                    .map(|e| format!(": {e}"))
                    .unwrap_or_default()
            );
        }
        data["cell"] = json!(cell.camera);
        let (path, sha) = match pass {
            Some(p) => {
                let want = p.trim().to_lowercase();
                let found = cell.files.iter().find(|f| {
                    f["kind"] == "pass"
                        && f["pass"]
                            .as_str()
                            .is_some_and(|n| n.eq_ignore_ascii_case(&want))
                        || f["kind"] == "exposure"
                            && f["path"]
                                .as_str()
                                .is_some_and(|n| n.to_lowercase().contains(&format!("_{want}.")))
                });
                let Some(f) = found else {
                    let available: Vec<&str> = cell
                        .files
                        .iter()
                        .filter(|f| f["kind"] == "pass")
                        .filter_map(|f| f["pass"].as_str())
                        .collect();
                    bail!(
                        "cell {} has no PNG of pass '{p}'{}; passes in a multilayer EXR cannot be previewed, render with pass_format=png to see them",
                        cell.camera,
                        if available.is_empty() {
                            String::new()
                        } else {
                            format!(" (available: {})", available.join(", "))
                        }
                    )
                };
                data["pass"] = json!(p);
                (
                    PathBuf::from(f["path"].as_str().unwrap_or_default()),
                    f["sha256"].as_str().map(String::from),
                )
            }
            None => {
                let planned = cell.output.as_deref().unwrap_or_default();
                // An animation's output is a pattern: its first frame is shown.
                let out = if planned.ends_with("####") {
                    files::first_frame_on_disk(planned, job.frames).with_context(|| {
                        format!(
                            "cell {} of render job '{job_id}' has no frame on disk at {planned}",
                            cell.camera
                        )
                    })?
                } else {
                    PathBuf::from(planned)
                };
                let decodable = out.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                    matches!(e.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg")
                });
                let shown = match (&cell.preview, decodable) {
                    (_, true) => out.clone(),
                    (Some(p), false) => PathBuf::from(p),
                    (None, false) => bail!(
                        "cell {} wrote {}, which has no preview; render to png or jpeg, or open the file directly",
                        cell.camera,
                        out.display()
                    ),
                };
                data["source"] = json!(out.to_string_lossy());
                // The hash of a frame is not the cell's (a pattern has none).
                let sha = if planned.ends_with("####") {
                    None
                } else {
                    cell.sha256.clone()
                };
                (shown, sha)
            }
        };
        if !path.is_file() {
            bail!("render job '{job_id}' file not found at {}", path.display());
        }
        Ok((path, data, sha))
    }
}

fn capitalized(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bmcp_jobs_{tag}_{}_{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn registry(dir: &Path) -> Arc<Jobs> {
        Jobs::open(dir.join("jobs"), Artifacts::open(dir.join("artifacts")))
    }

    fn job(cells: &[&str]) -> JobRecord {
        let mut j = JobRecord::with_id("render-1-1".into(), JobKind::Render, json!({}));
        j.output = Some("/tmp/out".into());
        j.engine = Some("CYCLES".into());
        j.output_dir = Some("/tmp/out".into());
        j.cells = cells
            .iter()
            .map(|c| Cell {
                camera: c.to_string(),
                state: "pending".into(),
                ..Default::default()
            })
            .collect();
        j
    }

    #[test]
    fn worker_lines_drive_cells_and_progress() {
        let mut j = job(&["CamA", "CamB"]);
        assert!(!j.apply_line("00:00.10  render | Fra: 1 | Mem: 0M | Initializing"));
        assert!(j.apply_line(
            r#"BMCP_EVENT {"event":"cell","index":0,"camera":"CamA","state":"running"}"#
        ));
        assert!(!j.apply_line(
            "00:00.62  render           | Fra: 1 | Remaining: 00:00.14 | Mem: 3M | Sample 32/128"
        ));
        assert_eq!(j.cells[0].fraction, 0.25);
        assert_eq!(j.cell_progress(), (0, 2, 0.125));
        let status = j.to_json(None);
        assert_eq!(
            status["running"],
            json!({"camera": "CamA", "fraction": 0.25})
        );
        assert_eq!(
            status["progress"],
            json!({"done": 0, "total": 2, "unit": "cells", "fraction": 0.125})
        );

        j.apply_line(r#"BMCP_EVENT {"event":"cell","index":0,"state":"succeeded","output":"/tmp/out/CamA.png","bytes":1234,"sha256":"ab","elapsed_s":1.5,"files":[{"kind":"pass","pass":"z","path":"/tmp/out/CamA_z.png"}]}"#);
        j.apply_line(r#"BMCP_EVENT {"event":"cell","index":1,"state":"skipped","output":"/tmp/out/CamB.png","bytes":99,"sha256":"cd"}"#);
        j.apply_line(r#"BMCP_EVENT {"event":"cell","index":7,"state":"succeeded"}"#);
        j.apply_line(r#"BMCP_EVENT {"event":"done","text":"ok","data":{"legend":{"object_index":{"1":"Cube"}}}}"#);
        j.apply_line("BMCP_EVENT not json");
        // An event after unflushed output on the same line still counts.
        let mut k = job(&["X"]);
        assert!(k.apply_line(
            r#"partial log BMCP_EVENT {"event":"cell","index":0,"state":"succeeded"}"#
        ));
        assert_eq!(k.cells[0].state, "succeeded");
        assert_eq!(j.cell_progress(), (2, 2, 1.0));
        assert_eq!(j.settle_cells(false, true), JobState::Succeeded);
        let s = j.to_json(None);
        assert_eq!(s["cells"][0]["sha256"], "ab");
        assert_eq!(s["cells"][0]["elapsed_s"], 1.5);
        assert_eq!(s["cells"][1]["state"], "skipped");
        assert_eq!(s["legend"]["object_index"]["1"], "Cube");
        assert!(s["running"].is_null());
        // Each change of a cell is a numbered event; the files it wrote
        // become artifacts with the hashes the worker computed.
        let events: Vec<&str> = j.events.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(
            events,
            [
                "cell CamA: running",
                "cell CamA: succeeded -> /tmp/out/CamA.png",
                "cell CamB: skipped -> /tmp/out/CamB.png"
            ]
        );
        assert_eq!(
            j.rendered_files(),
            vec![
                ("/tmp/out/CamA.png".to_string(), Some("ab".to_string())),
                ("/tmp/out/CamA_z.png".to_string(), None),
                ("/tmp/out/CamB.png".to_string(), Some("cd".to_string())),
            ]
        );
    }

    #[test]
    fn unfinished_cells_fail_or_cancel_with_the_job() {
        let mut j = job(&["A", "B"]);
        j.apply_line(
            r#"BMCP_EVENT {"event":"cell","index":0,"state":"succeeded","output":"/x/A.png"}"#,
        );
        j.apply_line(r#"BMCP_EVENT {"event":"error","message":"RuntimeError: boom"}"#);
        assert_eq!(j.settle_cells(false, false), JobState::Failed);
        assert_eq!(j.cells[1].state, "failed");
        assert_eq!(j.cells[1].error.as_deref(), Some("RuntimeError: boom"));
        assert_eq!(j.error_message(), Some("RuntimeError: boom"));

        let mut c = job(&["A"]);
        c.apply_line(r#"BMCP_EVENT {"event":"cell","index":0,"state":"running"}"#);
        assert_eq!(c.settle_cells(true, false), JobState::Cancelled);
        assert_eq!(c.cells[0].state, "cancelled");

        // A worker that exits 0 with a failed cell is a failed job.
        let mut f = job(&["A"]);
        f.apply_line(
            r#"BMCP_EVENT {"event":"cell","index":0,"state":"failed","error":"no camera"}"#,
        );
        assert_eq!(f.settle_cells(false, true), JobState::Failed);
        assert_eq!(f.events[0].message, "cell A: failed (no camera)");

        // A worker that dies without a word still explains itself.
        let mut d = job(&["A"]);
        d.exit_code = Some(255);
        d.settle_cells(false, false);
        assert_eq!(
            d.cells[0].error.as_deref(),
            Some("the render worker exited with code 255; see log_tail")
        );
    }

    #[test]
    fn admission_needs_free_space() {
        assert_eq!(admit(Some(3_000_000_000), 2.0, 0, "/out"), Ok(None));
        let e = admit(Some(1_500_000_000), 2.0, 0, "/out").unwrap_err();
        assert!(
            e.contains("1.50 GB free") && e.contains("BMCP_MIN_FREE_GB") && e.contains("/out"),
            "{e}"
        );
        assert!(admit(Some(9_000_000_000), 10.0, 0, "/data").is_err());
        assert_eq!(admit(Some(0), 0.0, 0, "/x"), Ok(None));
        // The checkpoint is part of what the job needs.
        assert!(admit(Some(2_500_000_000), 2.0, 400_000_000, "/o").is_ok());
        let e = admit(Some(2_300_000_000), 2.0, 400_000_000, "/o").unwrap_err();
        assert!(e.contains("0.40 GB for the checkpoint"), "{e}");
        // Free space that cannot be measured is said, not assumed fine.
        let w = admit(None, 10.0, 0, "/unknown").unwrap().unwrap();
        assert!(w.contains("/unknown") && w.contains("not checked"), "{w}");
    }

    #[test]
    fn an_unusable_minimum_free_space_warns() {
        assert_eq!(parse_min_free_gb(None), (DEFAULT_MIN_FREE_GB, None));
        assert_eq!(parse_min_free_gb(Some(" 0.5 ")), (0.5, None));
        assert_eq!(parse_min_free_gb(Some("0")), (0.0, None));
        for bad in ["two", "-1", "NaN", "inf", ""] {
            let (v, w) = parse_min_free_gb(Some(bad));
            assert_eq!(v, DEFAULT_MIN_FREE_GB, "{bad}");
            let w = w.unwrap_or_else(|| panic!("no warning for '{bad}'"));
            assert!(
                w.contains(MIN_FREE_ENV) && w.contains(&format!("'{bad}'")),
                "{w}"
            );
        }
    }

    #[test]
    fn animation_progress_counts_frames_and_samples() {
        let mut j = job(&["Cam"]);
        j.apply_line(r#"BMCP_EVENT {"event":"cell","index":0,"state":"running"}"#);
        // Before the first frame finishes, the samples of frame 1 count.
        j.apply_line(r#"BMCP_EVENT {"event":"progress","fraction":0.0,"message":"frame 1"}"#);
        j.apply_line(
            r#"BMCP_EVENT {"event":"cell","index":0,"state":"running","frames_done":0,"frames_total":4}"#,
        );
        j.apply_line("Fra: 1 | Mem: 3M | Sample 32/64");
        assert_eq!(j.cells[0].fraction, 0.125);
        j.apply_line(
            r#"BMCP_EVENT {"event":"cell","index":0,"state":"running","frames_done":2,"frames_total":4}"#,
        );
        assert_eq!(
            j.cells[0].fraction, 0.5,
            "a new frame starts at its first sample"
        );
        j.apply_line("Fra: 3 | Mem: 3M | Sample 16/64");
        assert_eq!(j.cells[0].fraction, 0.5625);
        let s = j.to_json(None);
        assert_eq!(s["cells"][0]["frames"], json!({"done": 2, "total": 4}));
        assert_eq!(s["progress"]["fraction"], json!(0.563));
        j.apply_line(r#"BMCP_EVENT {"event":"progress","fraction":0.5,"message":"frame 3 (2/4)"}"#);
        assert_eq!(j.to_json(None)["progress"]["message"], "frame 3 (2/4)");
        j.apply_line(r#"BMCP_EVENT {"event":"cell","index":0,"state":"succeeded"}"#);
        assert_eq!(j.cell_progress(), (1, 1, 1.0));
        let frames: Vec<&str> = j
            .events
            .iter()
            .map(|e| e.message.as_str())
            .filter(|m| m.contains("frame"))
            .collect();
        assert_eq!(frames, ["cell Cam: frame 0/4", "cell Cam: frame 2/4"]);

        // A single cell without frame counts follows the progress event.
        let mut k = job(&["Cam"]);
        k.apply_line(r#"BMCP_EVENT {"event":"cell","index":0,"state":"running"}"#);
        k.apply_line(r#"BMCP_EVENT {"event":"progress","fraction":0.4,"message":"x"}"#);
        assert_eq!(k.cells[0].fraction, 0.4);
        // Several cells: the cells carry the progress, not the event.
        let mut m = job(&["A", "B"]);
        m.apply_line(r#"BMCP_EVENT {"event":"cell","index":0,"state":"running"}"#);
        m.apply_line(r#"BMCP_EVENT {"event":"progress","fraction":0.5,"message":"x"}"#);
        assert_eq!(m.cells[0].fraction, 0.0);
    }

    #[test]
    fn warnings_of_the_plan_and_the_cells_are_reported() {
        let mut j = job(&["A", "B"]);
        j.warnings = vec!["could not measure the free space".into()];
        j.apply_line(
            r#"BMCP_EVENT {"event":"cell","index":1,"state":"succeeded","warnings":["pass mist is not in the render result"]}"#,
        );
        let s = j.to_json(None);
        assert_eq!(
            s["warnings"],
            json!([
                "could not measure the free space",
                "B: pass mist is not in the render result"
            ])
        );
        assert_eq!(
            s["cells"][1]["warnings"],
            json!(["pass mist is not in the render result"])
        );
        assert!(s["cells"][0].get("warnings").is_none());
        assert!(job(&["A"]).to_json(None).get("warnings").is_none());
    }

    #[test]
    fn image_of_an_animation_job_is_its_first_frame() {
        let dir = temp_dir("frames");
        for n in [
            "Cam_0003.png",
            "Cam_0002.png",
            "Cam_0002_z.png",
            "Cam_0004.bmcp_part.png",
        ] {
            std::fs::write(dir.join(n), b"x").unwrap();
        }
        let pattern = format!("{}/Cam_####", dir.display());
        let mut j = job(&["Cam"]);
        j.frames = Some([2, 4, 1]);
        j.cells[0].output = Some(pattern.clone());
        j.cells[0].state = "succeeded".into();
        j.state = JobState::Succeeded;
        // Every frame of the range on disk is an output.
        assert_eq!(
            frame_files(&pattern, j.frames),
            vec![
                dir.join("Cam_0002.png").to_string_lossy().into_owned(),
                dir.join("Cam_0003.png").to_string_lossy().into_owned()
            ]
        );
        let jobs = registry(&dir);
        jobs.insert(j, None, None);
        let (path, data, sha) = jobs.output_for_image("render-1-1", None, None).unwrap();
        assert_eq!(path, dir.join("Cam_0002.png"));
        assert_eq!(data["source"], json!(path.to_string_lossy()));
        assert_eq!(sha, None);
        // A frame outside the rendered range is not the first one.
        jobs.update("render-1-1", |r| r.frames = Some([3, 4, 1]));
        let (path, _, _) = jobs.output_for_image("render-1-1", None, None).unwrap();
        assert_eq!(path, dir.join("Cam_0003.png"));
        for n in ["Cam_0003.png", "Cam_0002.png"] {
            std::fs::remove_file(dir.join(n)).unwrap();
        }
        let e = jobs.output_for_image("render-1-1", None, None).unwrap_err();
        assert!(e.to_string().contains("no frame on disk"), "{e}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn frames_listed_as_output_and_files_are_recorded_once() {
        let dir = temp_dir("frames_once");
        let names = ["Cam_0001.png", "Cam_0002.png"];
        for n in names {
            std::fs::write(dir.join(n), b"x").unwrap();
        }
        let mut j = job(&["Cam"]);
        j.frames = Some([1, 2, 1]);
        j.cells[0].output = Some(format!("{}/Cam_####", dir.display()));
        j.cells[0].state = "succeeded".into();
        j.cells[0].files = names
            .iter()
            .map(|n| json!({"path": dir.join(n).to_string_lossy(), "sha256": n}))
            .chain([json!({"path": dir.join("Cam_0001_z.png").to_string_lossy()})])
            .collect();
        let files = j.rendered_files();
        let paths: Vec<&str> = files.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(paths.len(), 3, "{paths:?}");
        // The hash the worker gave is kept for a frame first seen without one.
        assert_eq!(files[0].1.as_deref(), Some("Cam_0001.png"));
        assert_eq!(files[1].1.as_deref(), Some("Cam_0002.png"));
        assert_eq!(files[2].1, None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_worker_loads_the_bridge_from_its_exact_path() {
        let script = worker_script(
            Path::new("C:/bridges/0.3.0-1-2"),
            r#""{\"action\":\"run\"}""#,
            r#""/tmp/p""#,
        )
        .unwrap();
        assert!(script.contains("spec_from_file_location"), "{script}");
        assert!(
            script.contains("bridges/0.3.0-1-2") && script.contains("bmcp_bridge"),
            "{script}"
        );
        assert!(!script.contains("sys.path"), "{script}");
        assert!(script.contains(env!("CARGO_PKG_VERSION")), "{script}");
        assert!(
            script.ends_with(r#"m.render_job("{\"action\":\"run\"}", "/tmp/p")"#),
            "{script}"
        );
    }

    #[test]
    fn snapshot_guard_removes_the_file_unless_disarmed() {
        let dir = temp_dir("guard");
        let (gone, kept) = (dir.join("gone.blend"), dir.join("kept.blend"));
        std::fs::write(&gone, b"x").unwrap();
        std::fs::write(&kept, b"x").unwrap();
        drop(SnapshotGuard(Some(gone.clone())));
        let mut disarmed = SnapshotGuard(Some(kept.clone()));
        disarmed.0 = None;
        drop(disarmed);
        assert!(!gone.exists() && kept.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn records_round_trip_through_disk_with_events_and_progress() {
        let dir = temp_dir("roundtrip");
        let jobs = registry(&dir);
        let mut rec = JobRecord::new(JobKind::Export, json!({"File": {"path": "a.glb"}}));
        rec.output = Some("a.glb".into());
        rec.progress = Progress {
            done: 0,
            total: 1,
            unit: "files".into(),
            ..Default::default()
        };
        rec.event("started");
        let id = rec.id.clone();
        jobs.insert(rec, None, None);
        jobs.update(&id, |r| {
            r.progress.done = 1;
            r.event("progress 1/1 files");
        });
        jobs.finish(&id, JobState::Succeeded, None, "done");
        // A second registry on the same directory (a restarted server).
        let again = registry(&dir);
        let back = again.get(&id).expect("persisted");
        assert_eq!(back, jobs.get(&id).unwrap());
        assert_eq!(back.state, JobState::Succeeded);
        assert_eq!(back.progress.done, 1);
        assert_eq!(back.last_event, 3);
        let v = back.to_json(Some(1));
        let seqs: Vec<u64> = v["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["seq"].as_u64().unwrap())
            .collect();
        assert_eq!(seqs, vec![2, 3]);
        assert_eq!(v["kind"], "export");
        assert_eq!(
            v["progress"],
            json!({"done": 1, "total": 1, "unit": "files"})
        );
        assert!(v.get("engine").is_none() && v.get("cells").is_none());
        assert!(v.get("events").is_some() && back.to_json(None).get("events").is_none());
        assert_eq!(again.all().len(), 1);
        // A render record with its cells survives a restart as well.
        let mut r = job(&["A"]);
        r.apply_line(r#"BMCP_EVENT {"event":"cell","index":0,"state":"running"}"#);
        r.state = JobState::Failed;
        again.persist(&r);
        let back = registry(&dir).get("render-1-1").unwrap();
        assert_eq!(back.cells, r.cells);
        let plan = Jobs::plan_of(&back);
        assert_eq!(plan["cells"][0]["camera"], "A");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn running_jobs_of_a_stopped_server_become_interrupted() {
        let dir = temp_dir("restart");
        let jobs = registry(&dir);
        let snap = dir.join("snap.blend");
        std::fs::write(&snap, b"BLENDER-v500").unwrap();
        // One left running by a server that is gone, one by this very
        // process in an earlier life of the registry.
        let mut dead = JobRecord::new(JobKind::Render, json!({}));
        dead.owner_pid = u32::MAX - 7;
        dead.snapshot = Some(snap.to_string_lossy().into_owned());
        let mut mine = JobRecord::new(JobKind::Bake, json!({}));
        mine.event("started");
        jobs.persist(&dead);
        jobs.persist(&mine);
        let restarted = registry(&dir);
        for id in [&dead.id, &mine.id] {
            let r = restarted.get(id).unwrap();
            assert_eq!(r.state, JobState::Interrupted, "{id}");
            assert!(r.events.last().unwrap().message.contains("interrupted"));
            assert!(r.finished_unix_ms.is_some());
        }
        // Interrupted with its snapshot: it can be resumed, once.
        assert_eq!(
            restarted.get(&dead.id).unwrap().to_json(None)["resumable"],
            true
        );
        let (old, snapshot) = restarted.take_for_resume(&dead.id).unwrap();
        assert_eq!(old.id, dead.id);
        assert_eq!(snapshot, snap);
        assert!(restarted.take_for_resume(&dead.id).is_err());
        restarted.give_back(&old, &snapshot);
        assert!(restarted.take_for_resume(&dead.id).is_ok());
        // Without a snapshot, or the wrong kind or state, it cannot.
        assert!(restarted.take_for_resume(&mine.id).is_err());
        let mut ok = JobRecord::new(JobKind::Render, json!({}));
        ok.state = JobState::Succeeded;
        restarted.persist(&ok);
        assert!(restarted.take_for_resume(&ok.id).is_err());
        assert!(restarted.get("../etc").is_none());
        // render status lists this server's render jobs only.
        let (_, listed) = restarted.render_status(None).unwrap();
        let ids: Vec<&str> = listed["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|j| j["job_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, [ok.id.as_str()]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn wait_returns_on_a_new_event_or_at_the_deadline() {
        let dir = temp_dir("wait");
        let jobs = registry(&dir);
        let mut rec = JobRecord::new(JobKind::Save, json!({}));
        rec.event("queued");
        let id = rec.id.clone();
        jobs.insert(rec, None, None);
        let started = std::time::Instant::now();
        let r = jobs.wait(&id, 1, 200).await.unwrap();
        assert_eq!(r.state, JobState::Running);
        assert!(started.elapsed() >= Duration::from_millis(150));
        let (j2, id2) = (Arc::clone(&jobs), id.clone());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            j2.update(&id2, |r| r.event("saving"));
        });
        let r = jobs.wait(&id, 1, 10_000).await.unwrap();
        assert_eq!(r.last_event, 2);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(jobs.wait("nope", 0, 10).await.is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn plain_log_lines_are_saved_now_and_then() {
        let dir = temp_dir("touch");
        let jobs = registry(&dir);
        let rec = JobRecord::new(JobKind::Export, json!({}));
        let id = rec.id.clone();
        jobs.insert(rec, None, None);
        jobs.touch(&id, |r| {
            r.log_tail.push("line".into());
            false
        });
        // In memory at once, on disk later.
        assert_eq!(jobs.get(&id).unwrap().log_tail, ["line"]);
        let on_disk: JobRecord =
            serde_json::from_slice(&std::fs::read(jobs.file_of(&id)).unwrap()).unwrap();
        assert!(on_disk.log_tail.is_empty());
        jobs.update(&id, |r| r.event("x"));
        let on_disk: JobRecord =
            serde_json::from_slice(&std::fs::read(jobs.file_of(&id)).unwrap()).unwrap();
        assert_eq!(on_disk.log_tail, ["line"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn outputs_count_as_valid_only_when_fresh_and_readable() {
        let dir = temp_dir("valid");
        let png = dir.join("f0001.png");
        image::RgbImage::from_pixel(2, 2, image::Rgb([1, 2, 3]))
            .save(&png)
            .unwrap();
        assert!(output_is_valid(&png, now_ms() - 5_000));
        assert!(!output_is_valid(&png, now_ms() + 60_000));
        std::fs::write(&png, b"\x89PNG truncated").unwrap();
        assert!(!output_is_valid(&png, 0));
        assert!(!output_is_valid(&dir.join("missing.png"), 0));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
