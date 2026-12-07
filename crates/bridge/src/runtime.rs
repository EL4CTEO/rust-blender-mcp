//! Main-thread side: drains the job queue from a Blender timer (interactive)
//! or from a blocking loop (headless).

use crate::ops;
use crate::transport::{Job, JobKey, Shared};
use bmcp_proto::{BridgeMsg, DeferredArgs, ErrorCode, FailKind, Failure, FileArgs, Op, Reply};
use crossbeam_channel::Receiver;
use pyo3::prelude::*;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct Runtime {
    pub shared: Arc<Shared>,
    pub rx: Receiver<Job>,
    pub timer: Option<Py<PyAny>>,
    pub info_path: std::path::PathBuf,
}

pub static RUNTIME: Mutex<Option<Runtime>> = Mutex::new(None);
static MAIN_THREAD: AtomicU64 = AtomicU64::new(0);
static LAST_ACTIVITY: Mutex<Option<Instant>> = Mutex::new(None);

pub fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

pub fn set_main_thread(id: u64) {
    MAIN_THREAD.store(id, Ordering::SeqCst);
}

pub fn handles() -> Option<(Arc<Shared>, Receiver<Job>)> {
    lock(&RUNTIME)
        .as_ref()
        .map(|r| (r.shared.clone(), r.rx.clone()))
}

/// Raises KeyboardInterrupt in the main thread at its next bytecode boundary.
/// Called from reader and watchdog threads.
pub fn raise_interrupt() {
    let tid = MAIN_THREAD.load(Ordering::SeqCst);
    if tid == 0 {
        return;
    }
    // SAFETY: the interpreter is attached for the whole closure. `tid` is the
    // id of the Blender main thread and the exception is a static type object,
    // which is what PyThreadState_SetAsyncExc expects; it only flags the thread.
    Python::attach(|_| unsafe {
        pyo3::ffi::PyThreadState_SetAsyncExc(
            tid as std::ffi::c_long,
            pyo3::ffi::PyExc_KeyboardInterrupt,
        );
    });
}

/// Drops an interrupt that was requested but not delivered before the job ended.
pub fn clear_interrupt(_py: Python<'_>) {
    let tid = MAIN_THREAD.load(Ordering::SeqCst);
    if tid != 0 {
        // SAFETY: `_py` proves the GIL is held; a null exception clears the pending
        // asynchronous exception of thread `tid`.
        unsafe {
            pyo3::ffi::PyThreadState_SetAsyncExc(tid as std::ffi::c_long, std::ptr::null_mut());
        }
    }
}

pub struct Watchdog {
    done: crossbeam_channel::Sender<()>,
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        let _ = self.done.send(());
    }
}

/// Interrupts the job if it is still running after limit.
pub fn watchdog(job: &Job, limit: Duration) -> Option<Watchdog> {
    let (shared, _) = handles()?;
    let key = JobKey {
        conn: job.conn.id,
        id: job.id,
    };
    let (done, wait) = crossbeam_channel::bounded::<()>(1);
    std::thread::Builder::new()
        .name("bmcp-watchdog".into())
        .spawn(move || {
            if wait.recv_timeout(limit) == Err(crossbeam_channel::RecvTimeoutError::Timeout) {
                shared.interrupt(key, false);
            }
        })
        .ok()?;
    Some(Watchdog { done })
}

/// Blender only tracks unsaved changes while it has a window, so in
/// background mode the bridge keeps its own flag.
static DIRTY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_dirty(dirty: bool) {
    DIRTY.store(dirty, Ordering::SeqCst);
}

/// Scene revision: goes up by one each time a call through the bridge
/// changes the scene (and when a file is opened or started), never down.
/// Changes made by hand in Blender's interface are not counted.
static REVISION: AtomicU64 = AtomicU64::new(0);

pub fn revision() -> u64 {
    REVISION.load(Ordering::SeqCst)
}

/// Records that the scene changed: a new revision, and unsaved changes.
pub fn scene_changed() -> u64 {
    set_dirty(true);
    bump_revision()
}

/// A new revision without touching the unsaved flag (a file was loaded).
pub fn bump_revision() -> u64 {
    REVISION.fetch_add(1, Ordering::SeqCst) + 1
}

pub fn is_dirty(py: Python<'_>) -> bool {
    let bpy = match py.import("bpy") {
        Ok(b) => b,
        Err(_) => return false,
    };
    let background = bpy
        .getattr("app")
        .and_then(|a| a.getattr("background"))
        .and_then(|b| b.extract::<bool>())
        .unwrap_or(false);
    if background {
        DIRTY.load(Ordering::SeqCst)
    } else {
        bpy.getattr("data")
            .and_then(|d| d.getattr("is_dirty"))
            .and_then(|d| d.extract::<bool>())
            .unwrap_or(false)
    }
}

/// True when the client asked to cancel the job that is running now.
pub fn cancelled() -> bool {
    handles().is_some_and(|(shared, _)| shared.cancel.load(Ordering::SeqCst))
}

pub fn run_job(py: Python<'_>, shared: &Shared, job: Job) {
    let key = JobKey {
        conn: job.conn.id,
        id: job.id,
    };
    let began = py.detach(|| shared.begin(key, &job.conn));
    let result = if !began {
        Err(Failure::new(
            FailKind::Cancelled,
            "cancelled before it started",
        ))
    } else {
        let outcome = if matches!(job.op, Op::Shutdown) && !shared.headless {
            Ok(Err(Failure::new(
                FailKind::Denied,
                "Only headless Blender can be shut down by the bridge.",
            )
            .into()))
        } else if job.conn.read_only && job.op.mutates() {
            Ok(Err(Failure::new(
                FailKind::Denied,
                format!(
                    "'{}' modifies the scene and the server is in read-only mode.",
                    job.op.name()
                ),
            )
            .into()))
        } else {
            let queued_ms = job.queued.elapsed().as_secs_f64() * 1000.0;
            crate::prof::begin(queued_ms);
            let started = Instant::now();
            let what = if matches!(job.op, Op::Batch(_)) {
                "the batch"
            } else {
                "this call"
            };
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                ops::util::check_guard(py, &job.op, what)?;
                ops::dispatch(py, &job)
            }));
            crate::prof::mark("rest");
            let timing = crate::prof::finish();
            let run_ms = started.elapsed().as_secs_f64() * 1000.0;
            outcome.map(|r| {
                r.map(|mut reply| {
                    if let Some(t) = timing {
                        reply.text.push_str(&format!("\n{t}\n"));
                    }
                    if let Some(serde_json::Value::Object(data)) = &mut reply.data {
                        data.entry("revision").or_insert(revision().into());
                        let ms = |v: f64| (v * 100.0).round() / 100.0;
                        data.entry("timings_ms").or_insert(serde_json::json!({
                            "queue": ms(queued_ms),
                            "run": ms(run_ms),
                        }));
                    }
                    reply
                })
            })
        };
        py.detach(|| shared.finish());
        clear_interrupt(py);
        match outcome {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(e)) => Err(e.into_failure(py)),
            Err(panic) => {
                let msg = panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_else(|| "unknown panic".into());
                Err(Failure::new(
                    FailKind::Internal,
                    format!("bridge bug: {msg}"),
                ))
            }
        }
    };
    if result.is_ok() && matches!(job.op, Op::Shutdown) {
        shared.shutdown.store(true, Ordering::SeqCst);
    }
    let conn = job.conn.clone();
    let id = job.id;
    // Large replies can block on the pipe: do not hold the GIL meanwhile.
    py.detach(move || conn.send(&BridgeMsg::Done { id, result }));
}

/// How long a tick waits for the next request after finishing one. A client
/// that works through a list of calls sends the next one well within this,
/// and so skips Blender's event loop (about 5 ms when idle, a full redraw
/// after a change) between calls.
const LINGER: Duration = Duration::from_millis(3);
/// Longest a tick keeps Blender's interface waiting before it lets it redraw.
const TICK_BUDGET: Duration = Duration::from_millis(80);

/// Timer body. Returns the delay until the next call.
pub fn tick(py: Python<'_>) -> Option<f64> {
    let (shared, rx) = handles()?;
    if shared.shutdown.load(Ordering::SeqCst) {
        return None;
    }
    let start = Instant::now();
    // Work deferred by the previous tick runs first, after Blender had one
    // turn of its event loop and the caller its reply.
    let mut ran = run_deferred(py);
    let mut next = rx.try_recv().ok();
    while let Some(job) = next.take() {
        run_job(py, &shared, job);
        ran = true;
        if shared.shutdown.load(Ordering::SeqCst) || start.elapsed() > TICK_BUDGET {
            break;
        }
        next = py.detach(|| rx.recv_timeout(LINGER)).ok();
    }
    let mut last = lock(&LAST_ACTIVITY);
    if ran {
        *last = Some(Instant::now());
        return Some(0.0);
    }
    // Checking the queue costs microseconds, so stay responsive for as long
    // as a session plausibly lasts and only then let an idle Blender rest.
    let idle = last.map(|t| t.elapsed()).unwrap_or(Duration::MAX);
    Some(if idle < Duration::from_secs(600) {
        0.0
    } else {
        0.05
    })
}

/// Blocking loop for background mode, where timers never fire.
pub fn serve_forever(py: Python<'_>, exit_when_orphaned: bool) -> PyResult<()> {
    let Some((shared, rx)) = handles() else {
        return Ok(());
    };
    let started = Instant::now();
    loop {
        if shared.shutdown.load(Ordering::SeqCst) {
            break;
        }
        let job = py.detach(|| rx.recv_timeout(Duration::from_millis(200)));
        match job {
            Ok(job) => {
                run_job(py, &shared, job);
                run_deferred(py);
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                py.check_signals()?;
                if exit_when_orphaned && shared.connections.load(Ordering::SeqCst) == 0 {
                    let gone =
                        lock(&shared.last_disconnect).map(|t| t.elapsed() > Duration::from_secs(2));
                    let never = !shared.ever_connected.load(Ordering::SeqCst)
                        && started.elapsed() > Duration::from_secs(60);
                    if gone == Some(true) || never {
                        break;
                    }
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

/// Work a call accepted and left for the next tick, so that the call itself
/// returns at once (a background save_copy of a large scene).
struct DeferredWork {
    id: String,
    args: FileArgs,
}

enum DeferredState {
    Pending,
    Running,
    Done(Box<Result<Reply, Failure>>),
}

static DEFERRED_QUEUE: Mutex<Vec<DeferredWork>> = Mutex::new(Vec::new());
static DEFERRED: Mutex<Vec<(String, DeferredState)>> = Mutex::new(Vec::new());
static NEXT_DEFERRED: AtomicU64 = AtomicU64::new(1);
/// Finished results kept for a server that has not fetched them yet.
const DEFERRED_KEPT: usize = 64;

/// Queues a file save for the next tick and returns its id.
pub fn defer_save(args: FileArgs) -> String {
    let id = format!(
        "save-{}-{}",
        std::process::id(),
        NEXT_DEFERRED.fetch_add(1, Ordering::SeqCst)
    );
    lock(&DEFERRED).push((id.clone(), DeferredState::Pending));
    lock(&DEFERRED_QUEUE).push(DeferredWork {
        id: id.clone(),
        args,
    });
    id
}

fn set_deferred(id: &str, state: DeferredState) {
    let mut all = lock(&DEFERRED);
    if let Some(slot) = all.iter_mut().find(|(i, _)| i == id) {
        slot.1 = state;
    }
    // Forget the oldest finished results nobody fetched.
    while all.len() > DEFERRED_KEPT {
        match all
            .iter()
            .position(|(_, s)| matches!(s, DeferredState::Done(_)))
        {
            Some(i) => {
                all.remove(i);
            }
            None => break,
        }
    }
}

/// Runs the deferred work queued so far. True when something ran.
pub fn run_deferred(py: Python<'_>) -> bool {
    let work: Vec<DeferredWork> = std::mem::take(&mut *lock(&DEFERRED_QUEUE));
    let ran = !work.is_empty();
    for w in work {
        set_deferred(&w.id, DeferredState::Running);
        let started = Instant::now();
        let source_revision = revision();
        let outcome = catch_unwind(AssertUnwindSafe(|| ops::io::file(py, &w.args)));
        clear_interrupt(py);
        let result = match outcome {
            Ok(Ok(mut reply)) => {
                let data = reply.data.get_or_insert_with(|| serde_json::json!({}));
                if let serde_json::Value::Object(data) = data {
                    data.insert("source_revision".into(), source_revision.into());
                    data.insert(
                        "seconds".into(),
                        ((started.elapsed().as_secs_f64() * 100.0).round() / 100.0).into(),
                    );
                }
                Ok(reply)
            }
            Ok(Err(e)) => Err(e.into_failure(py)),
            Err(_) => Err(Failure::new(
                FailKind::Internal,
                "bridge bug: the deferred save panicked",
            )),
        };
        set_deferred(&w.id, DeferredState::Done(Box::new(result)));
    }
    ran
}

/// The state of deferred work; a finished result is handed over once.
/// cancel withdraws work that has not started.
pub fn deferred_status(a: &DeferredArgs) -> Result<Reply, crate::error::OpErr> {
    let mut all = lock(&DEFERRED);
    let Some(index) = all.iter().position(|(i, _)| *i == a.id) else {
        return Err(crate::error::not_found(format!(
            "unknown deferred work '{}' (results are handed over once)",
            a.id
        )));
    };
    let state = match &all[index].1 {
        DeferredState::Pending if a.cancel => {
            lock(&DEFERRED_QUEUE).retain(|w| w.id != a.id);
            all.remove(index);
            return Ok(Reply {
                text: format!("Withdrew {} before it started.", a.id),
                data: Some(serde_json::json!({"id": a.id, "state": "cancelled"})),
                blobs: Vec::new(),
            });
        }
        DeferredState::Pending => "pending",
        DeferredState::Running => "running",
        DeferredState::Done(_) => "done",
    };
    if state != "done" {
        return Ok(Reply {
            text: format!("{} is {state}.", a.id),
            data: Some(serde_json::json!({"id": a.id, "state": state})),
            blobs: Vec::new(),
        });
    }
    let (_, DeferredState::Done(result)) = all.remove(index) else {
        unreachable!("checked above");
    };
    Ok(match *result {
        Ok(reply) => Reply {
            data: Some(serde_json::json!({
                "id": a.id,
                "state": "succeeded",
                "text": reply.text,
                "result": reply.data,
            })),
            text: reply.text,
            blobs: Vec::new(),
        },
        Err(f) => Reply {
            text: f.message.clone(),
            data: Some(serde_json::json!({
                "id": a.id,
                "state": "failed",
                "error": {"code": f.error_code().as_str(), "message": f.message},
            })),
            blobs: Vec::new(),
        },
    })
}

/// True while a deferred save to this path waits for its tick. (One that
/// runs holds the main thread, so no call can ask meanwhile.)
pub fn deferred_save_pending(path: &str) -> bool {
    lock(&DEFERRED_QUEUE)
        .iter()
        .any(|w| w.args.path.as_deref() == Some(path))
}

/// A refusal for work that cannot be deferred right now.
pub fn busy(message: impl Into<String>) -> crate::error::OpErr {
    crate::error::OpErr::Fail(Failure::new(FailKind::Invalid, message).with_code(ErrorCode::Busy))
}
