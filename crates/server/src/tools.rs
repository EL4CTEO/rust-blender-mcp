//! MCP tool surface. Each tool forwards a typed operation to the bridge and
//! shapes the reply for the model.

use crate::artifacts::Artifacts;
use crate::assets::{self, AssetKind};
use crate::client::{CallError, Client, Progress};
use crate::idempotency::{Idempotency, Lookup};
use crate::jobs::{JobKind, Jobs, MAX_WAIT_MS};
use crate::sessions::{Sessions, discover};
use base64::Engine;
use bmcp_proto::{
    AnimateArgs, AssetArgs, BakeArgs, BatchArgs, ErrorCode, ExecArgs, FailKind, FileAction,
    FileArgs, Guard, InspectArgs, LookArgs, MaterialArgs, MeasureArgs, MeshEditArgs, ModifierArgs,
    NodesArgs, ObjectArgs, Op, RenderAction, RenderArgs, Reply, SceneArgs, SetArgs, StageArgs,
    UndoArgs, UvArgs, app_dir,
};
use rmcp::handler::server::{router::tool::ToolRouter, tool::ToolCallContext, wrapper::Parameters};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, GetPromptRequestParams,
    GetPromptResult, Implementation, ListPromptsResult, ListResourcesResult,
    PaginatedRequestParams, ProgressNotificationParam, Prompt, PromptArgument, PromptMessage,
    ReadResourceRequestParams, ReadResourceResult, RequestMetaObject, Resource, ResourceContents,
    Role, ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{
    ErrorData as McpError, Peer, RoleServer, ServerHandler, schemars, tool, tool_handler,
    tool_router,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::future::Future;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const INSTRUCTIONS: &str = include_str!("instructions.md");

/// The arguments an idempotent call is keyed by, serialized only when the
/// call carries a request_id.
fn keyed<T: serde::Serialize>(guard: &Guard, args: &T) -> Option<Value> {
    guard
        .request_id
        .as_ref()
        .map(|_| serde_json::to_value(args).unwrap_or_default())
}

/// Calls on their way to Blender: id, tool, since when.
type InFlight = Arc<Mutex<Vec<(u64, &'static str, Instant)>>>;

#[derive(Clone)]
pub struct BlenderServer {
    sessions: Arc<Sessions>,
    jobs: Arc<Jobs>,
    idempotency: Arc<Idempotency>,
    in_flight: InFlight,
    tool_router: ToolRouter<Self>,
}

/// Removes a call from the in-flight list when it ends, however it ends.
struct Flight(InFlight, u64);

impl Drop for Flight {
    fn drop(&mut self) {
        if let Ok(mut list) = self.0.lock() {
            list.retain(|(id, ..)| *id != self.1);
        }
    }
}

static NEXT_FLIGHT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SessionAction {
    /// Show running Blender instances and which one is active.
    List,
    /// Make the instance with the given pid the active one.
    Use,
    /// Start a new Blender and make it active.
    Launch,
    /// Shut down a headless instance started by this server.
    Close,
    /// Whether Blender answers, and the running jobs and calls.
    Status,
    /// Background jobs: one (job_id) or all of them.
    Jobs,
    /// Stop a running job (job_id).
    CancelJob,
    /// Run a failed or interrupted job (job_id) again from its snapshot.
    ResumeJob,
    /// Files written through this server: one (artifact_id) or the newest.
    Artifact,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SessionArgs {
    pub action: SessionAction,
    /// Process id, for use and close.
    #[serde(default)]
    pub pid: Option<u32>,
    /// For launch: run without a window (fast, good for batch work). Default false.
    #[serde(default)]
    pub headless: bool,
    /// For launch: a .blend file to open.
    #[serde(default)]
    pub file: Option<String>,
    /// For launch: pass --factory-startup to skip user addons and startup file. Default false.
    #[serde(default)]
    pub factory_startup: bool,
    /// For jobs, cancel_job and resume_job.
    #[serde(default)]
    pub job_id: Option<String>,
    /// For jobs with job_id: only events numbered above this.
    #[serde(default)]
    pub since_event: Option<u64>,
    /// For jobs with job_id: wait up to this many ms (max 30000) for news.
    #[serde(default)]
    pub wait_ms: Option<u64>,
    /// For artifact.
    #[serde(default)]
    pub artifact_id: Option<String>,
    /// For artifact: hash and decode the file again and compare.
    #[serde(default)]
    pub verify: bool,
    /// For jobs and artifact listings: most entries (default 50 and 20).
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum AssetsAction {
    /// Find assets by words in their name, categories and tags.
    Search,
    /// Download an asset and bring it into the scene.
    Import,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AssetsArgs {
    pub action: AssetsAction,
    /// For search: which library to search (default texture).
    #[serde(default)]
    pub kind: Option<AssetKind>,
    /// For search: words to match, e.g. "brick wall" or "sunset".
    #[serde(default)]
    pub query: Option<String>,
    /// For import: the asset id from a search.
    #[serde(default)]
    pub id: Option<String>,
    /// For import: 1k, 2k, 4k or 8k. Default 2k (1k for models).
    #[serde(default)]
    pub resolution: Option<String>,
    /// For importing a texture: object that receives the new material.
    #[serde(default)]
    pub object: Option<String>,
    /// For search: maximum results (default 20).
    #[serde(default)]
    pub limit: Option<usize>,
}

fn text_result(text: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(text.into())])
}

fn data_result(text: impl Into<String>, data: Value) -> CallToolResult {
    let mut result = text_result(text);
    result.structured_content = Some(data);
    result
}

/// A failed call: the text for the model, and {"error": {code, message}}
/// for a client that acts on the reason.
fn error_with(code: ErrorCode, text: impl Into<String>) -> CallToolResult {
    let text = text.into();
    let mut result = CallToolResult::error(vec![ContentBlock::text(text.clone())]);
    result.structured_content = Some(json!({"error": {"code": code.as_str(), "message": text}}));
    result
}

/// A failure found by the server itself, its code read from the wording.
fn error_result(text: impl Into<String>) -> CallToolResult {
    let text = text.into();
    let code = if text.starts_with("Denied") {
        ErrorCode::Denied
    } else {
        ErrorCode::infer(FailKind::Invalid, &text)
    };
    error_with(code, text)
}

fn read_only_denied() -> CallToolResult {
    error_with(
        ErrorCode::Denied,
        "Denied: the server is in read-only mode.",
    )
}

/// The text of a failure from Blender, prefixed by its kind as before.
fn failure_text(f: &bmcp_proto::Failure) -> String {
    match f.kind {
        FailKind::Python => f.message.clone(),
        FailKind::Denied => format!("Denied: {}", f.message),
        FailKind::Invalid => format!("Invalid arguments: {}", f.message),
        FailKind::Cancelled => format!("Cancelled: {}", f.message),
        FailKind::Internal => format!("Internal error: {}", f.message),
    }
}

/// What kind of file a call writes, if any.
#[derive(Clone, Debug, PartialEq)]
enum Writes {
    Render,
    File(FileAction),
    Bake,
    /// What each step of a batch writes, by step index.
    Batch(Vec<Option<Writes>>),
}

fn writes_of(op: &Op) -> Option<Writes> {
    Some(match op {
        Op::Render(a) if a.action == RenderAction::Run => Writes::Render,
        Op::File(a) => Writes::File(a.action),
        Op::Bake(_) => Writes::Bake,
        Op::Batch(b) => Writes::Batch(
            b.steps
                .iter()
                .map(|s| s.to_op().ok().as_ref().and_then(writes_of))
                .collect(),
        ),
        _ => return None,
    })
}

/// A file a reply says was written: kind, path and the hash Blender already
/// computed.
type Written = (&'static str, String, Option<String>);

fn written_files(writes: &Writes, data: &Value) -> Vec<Written> {
    let s = |v: &Value| v.as_str().map(String::from);
    let mut out = Vec::new();
    match writes {
        Writes::Render => {
            if let Some(p) = s(&data["output"]["path"]) {
                out.push(("render", p, None));
            }
        }
        Writes::Bake => {
            if let Some(p) = s(&data["output"]) {
                out.push(("bake", p, None));
            }
        }
        Writes::File(action) => {
            let kind = match *action {
                FileAction::Export => Some("export"),
                FileAction::Save | FileAction::SaveAs | FileAction::SaveCopy => Some("save"),
                _ => None,
            };
            // A queued background save is recorded by its job once written.
            if let (Some(kind), Some(p)) = (kind, s(&data["path"]))
                && data.get("deferred").is_none()
            {
                out.push((kind, p, s(&data["sha256"])));
            }
            if let Some(p) = s(&data["recovery_copy"]["path"]) {
                out.push(("recovery", p, None));
            }
        }
        Writes::Batch(steps) => {
            for step in data["results"].as_array().into_iter().flatten() {
                let writes = step["index"]
                    .as_u64()
                    .and_then(|i| steps.get(i as usize))
                    .and_then(Option::as_ref);
                if let (true, Some(w)) = (step["ok"] == true, writes) {
                    out.extend(written_files(w, &step["data"]));
                }
            }
        }
    }
    out
}

/// The reply of a render job that started: its cells and warnings.
fn render_started(data: Value) -> CallToolResult {
    let cells = data["cells"].as_array().map_or(0, |c| c.len());
    let mut text = format!(
        "Started background render job {} with {cells} cell(s) -> {}. Poll with render(action='status', job_id='{}').",
        data["job_id"].as_str().unwrap_or(""),
        data["output"].as_str().unwrap_or(""),
        data["job_id"].as_str().unwrap_or("")
    );
    if cells > 1 {
        for c in data["cells"].as_array().into_iter().flatten() {
            text.push_str(&format!(
                "\n  {} -> {}",
                c["camera"].as_str().unwrap_or("?"),
                c["output"].as_str().unwrap_or("?")
            ));
        }
    }
    if let Some(w) = data["warnings"].as_array().filter(|w| !w.is_empty()) {
        text.push_str(&format!(
            "\nWarnings: {}",
            w.iter()
                .filter_map(|w| w.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    data_result(text, data)
}

pub fn reply_to_result(reply: Reply) -> CallToolResult {
    let data = reply.data;
    let mut content = Vec::with_capacity(1 + reply.blobs.len());
    if !reply.text.is_empty() {
        content.push(ContentBlock::text(reply.text));
    }
    for blob in reply.blobs {
        if blob.mime.starts_with("image/") {
            content.push(ContentBlock::image(
                base64::engine::general_purpose::STANDARD.encode(&blob.bytes),
                blob.mime,
            ));
        }
    }
    let mut result = CallToolResult::success(content);
    result.structured_content = data;
    result
}

/// One line about an instance: pid first (callers parse it), then versions,
/// mode and what its bridge supports.
fn instance_line(
    pid: u32,
    blender: &str,
    bridge: &str,
    headless: bool,
    capabilities: &[String],
) -> String {
    format!(
        "pid {pid} | Blender {blender} | bridge {bridge} | {} | capabilities: {}",
        if headless { "headless" } else { "interactive" },
        if capabilities.is_empty() {
            "none announced (older bridge: no batch, no revisions)".to_string()
        } else {
            capabilities.join(", ")
        }
    )
}

fn instance_json(
    pid: u32,
    blender: &str,
    bridge: &str,
    headless: bool,
    capabilities: &[String],
) -> Value {
    json!({
        "pid": pid,
        "blender_version": blender,
        "bridge_version": bridge,
        "headless": headless,
        "capabilities": capabilities,
    })
}

impl BlenderServer {
    pub fn new(sessions: Arc<Sessions>) -> Self {
        let mut tool_router = Self::tool_router();
        for route in tool_router.map.values_mut() {
            crate::schema::compact_tool(&mut route.attr);
        }
        let dir = app_dir();
        let artifacts = Artifacts::open(dir.join("artifacts"));
        Self {
            sessions,
            jobs: Jobs::open(dir.join("jobs"), artifacts),
            idempotency: Idempotency::open(dir.join("idempotency")),
            in_flight: InFlight::default(),
            tool_router,
        }
    }

    /// Runs `run` at most once per request_id: a retry with the same
    /// arguments gets the first (successful) reply back.
    async fn idempotent<F>(
        &self,
        tool: &str,
        args: Option<Value>,
        guard: Option<&Guard>,
        run: F,
    ) -> Result<CallToolResult, McpError>
    where
        F: Future<Output = Result<CallToolResult, McpError>>,
    {
        let Some(request_id) = guard.and_then(|g| g.request_id.as_deref()) else {
            return run.await;
        };
        if request_id.trim().is_empty() || request_id.len() > 200 {
            return Ok(error_with(
                ErrorCode::InvalidArgument,
                "request_id must be 1 to 200 characters",
            ));
        }
        let args = args.unwrap_or_default();
        match self.idempotency.lookup(request_id, tool, &args) {
            Lookup::Busy => Ok(error_with(
                ErrorCode::Busy,
                format!(
                    "a call with request_id '{request_id}' is still running; wait for its reply"
                ),
            )),
            Lookup::Conflict { tool, age_s } => Ok(error_with(
                ErrorCode::IdempotencyConflict,
                format!(
                    "request_id '{request_id}' was used {age_s} s ago for a {tool} call with other arguments. Nothing was run: give a new request_id for a new call."
                ),
            )),
            Lookup::Replay(stored) => match serde_json::from_value::<CallToolResult>(stored) {
                Ok(mut result) => {
                    match &mut result.structured_content {
                        Some(Value::Object(data)) => {
                            data.insert("replayed".into(), json!(true));
                        }
                        None => result.structured_content = Some(json!({"replayed": true})),
                        Some(_) => {}
                    }
                    Ok(result)
                }
                Err(_) => Ok(error_with(
                    ErrorCode::Internal,
                    format!("the stored reply of request_id '{request_id}' cannot be read"),
                )),
            },
            Lookup::Run(ticket) => {
                let result = run.await?;
                if result.is_error != Some(true)
                    && let Ok(v) = serde_json::to_value(&result)
                {
                    ticket.store(&v);
                }
                Ok(result)
            }
        }
    }

    /// The active instance, or the error result that explains how to get one.
    #[allow(
        clippy::result_large_err,
        reason = "the error is the finished tool result, returned as it is"
    )]
    async fn client(&self) -> Result<Arc<Client>, CallToolResult> {
        self.sessions.client().await.map_err(|e| {
            error_with(
                ErrorCode::Unavailable,
                if self.sessions.cfg.remote.is_some() {
                    format!(
                        "{e:#}\nCheck that the remote Blender is running with BMCP_TCP_LISTEN set, and that --token (BMCP_TOKEN) is the token of its current process: it changes every time Blender starts."
                    )
                } else {
                    format!(
                        "{e:#}\nOpen Blender with the rust-blender-mcp extension enabled, or call the session tool with action=launch."
                    )
                },
            )
        })
    }

    /// Sends one operation, without recording what it wrote.
    #[allow(
        clippy::result_large_err,
        reason = "the error is the finished tool result, returned as it is"
    )]
    async fn call_raw(&self, op: Op, progress: Option<Progress>) -> Result<Reply, CallToolResult> {
        let client = self.client().await?;
        // An older bridge would ignore the guard instead of enforcing it.
        if op
            .guard()
            .is_some_and(|g| g.expected_revision.is_some() || g.expect_count.is_some())
            && !client.ack.capabilities.iter().any(|c| c == "guards")
        {
            return Err(error_with(
                ErrorCode::Unsupported,
                format!(
                    "The Blender bridge (version {}) does not check expected_revision or expect_count. Update the rust-blender-mcp extension or launch a new session.",
                    client.ack.bridge_version
                ),
            ));
        }
        let flight = NEXT_FLIGHT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.in_flight
            .lock()
            .unwrap()
            .push((flight, op.name(), Instant::now()));
        let _flight = Flight(self.in_flight.clone(), flight);
        let started = Instant::now();
        match client.call(op, progress).await {
            Ok(mut reply) => {
                if let Some(Value::Object(data)) = &mut reply.data
                    && let Some(Value::Object(t)) = data.get_mut("timings_ms")
                {
                    let ms = started.elapsed().as_secs_f64() * 1000.0;
                    t.insert("total".into(), json!((ms * 100.0).round() / 100.0));
                }
                Ok(reply)
            }
            Err(CallError::Failed(f)) => Err(error_with(f.error_code(), failure_text(&f))),
            Err(CallError::Transport(msg)) => Err(error_with(
                ErrorCode::Unavailable,
                format!("Lost the connection to Blender: {msg}. Call again to reconnect."),
            )),
        }
    }

    /// Records the files a successful call wrote and lists them in its data.
    async fn record_written(&self, writes: Writes, reply: &mut Reply) {
        let Some(data) = reply.data.as_mut() else {
            return;
        };
        let files = written_files(&writes, data);
        if files.is_empty() {
            return;
        }
        let revision = data["revision"].as_u64();
        let artifacts = self.jobs.artifacts.clone();
        let ids = tokio::task::spawn_blocking(move || {
            files
                .into_iter()
                .filter_map(|(kind, path, sha)| {
                    artifacts
                        .record(kind, &path, sha, revision, None, None)
                        .map(|a| a.id)
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        if !ids.is_empty()
            && let Value::Object(map) = data
        {
            map.insert("artifacts".into(), json!(ids));
        }
    }

    /// Saves a snapshot of the scene for a background worker. The guard's
    /// expected_revision and expect_count are checked by this save, before
    /// anything is written.
    #[allow(
        clippy::result_large_err,
        reason = "the error is the finished tool result, returned as it is"
    )]
    async fn snapshot(
        &self,
        guard: &Guard,
        objects: Vec<String>,
    ) -> Result<(PathBuf, Option<u64>), CallToolResult> {
        let path = self.jobs.snapshot_path();
        let reply = self
            .call_raw(
                Op::File(FileArgs {
                    action: FileAction::SaveCopy,
                    path: Some(path.to_string_lossy().replace('\\', "/")),
                    objects,
                    guard: Guard {
                        request_id: None,
                        ..guard.clone()
                    },
                    ..Default::default()
                }),
                None,
            )
            .await?;
        let revision = reply.data.as_ref().and_then(|d| d["revision"].as_u64());
        Ok((path, revision))
    }

    /// Refuses background work that needs this machine's disk and Blender.
    #[allow(
        clippy::result_large_err,
        reason = "the error is the finished tool result, returned as it is"
    )]
    fn local_jobs_only(&self, what: &str) -> Result<(), CallToolResult> {
        if self.sessions.cfg.remote.is_some() {
            return Err(error_with(
                ErrorCode::Unsupported,
                format!(
                    "{what} runs a worker Blender on this machine from a snapshot of the scene, which a --connect session cannot share; run it in the foreground instead."
                ),
            ));
        }
        Ok(())
    }

    fn job_started(kind: &str, data: Value) -> CallToolResult {
        let id = data["job_id"].as_str().unwrap_or("").to_string();
        let output = data["output"].as_str().unwrap_or("-").to_string();
        let done = data["state"] != "running";
        data_result(
            if done {
                format!(
                    "Background {kind} job {id} -> {output}: {} at once.",
                    data["state"].as_str().unwrap_or("?")
                )
            } else {
                format!(
                    "Started background {kind} job {id} -> {output}. Follow it with session(action='jobs', job_id='{id}', wait_ms=...)."
                )
            },
            data,
        )
    }

    /// file action=export|validate|save_copy with background=true.
    async fn file_background(&self, args: FileArgs) -> Result<CallToolResult, McpError> {
        let read_only = self.sessions.cfg.read_only;
        Ok(match args.action {
            FileAction::SaveCopy => {
                if read_only {
                    return Ok(read_only_denied());
                }
                let client = match self.client().await {
                    Ok(c) => c,
                    Err(e) => return Ok(e),
                };
                if !client.ack.capabilities.iter().any(|c| c == "deferred") {
                    return Ok(error_with(
                        ErrorCode::Unsupported,
                        format!(
                            "The Blender bridge (version {}) cannot save in the background. Update the rust-blender-mcp extension or launch a new session.",
                            client.ack.bridge_version
                        ),
                    ));
                }
                let reply = match self.call_raw(Op::File(args.clone()), None).await {
                    Ok(r) => r,
                    Err(e) => return Ok(e),
                };
                let data = reply.data.unwrap_or_default();
                let (Some(bridge_id), Some(path)) =
                    (data["deferred"].as_str(), data["path"].as_str())
                else {
                    return Ok(error_with(
                        ErrorCode::Internal,
                        "Blender did not queue the background save",
                    ));
                };
                let started = self.jobs.start_save(
                    client,
                    bridge_id.to_string(),
                    path,
                    &args,
                    data["revision"].as_u64(),
                );
                Self::job_started("save", started)
            }
            FileAction::Export => {
                if read_only {
                    return Ok(read_only_denied());
                }
                if let Err(e) = self.local_jobs_only("A background export") {
                    return Ok(e);
                }
                if args.path.as_deref().is_none_or(|p| p.trim().is_empty()) {
                    return Ok(error_with(
                        ErrorCode::InvalidArgument,
                        "export needs a path",
                    ));
                }
                let (snapshot, revision) =
                    match self.snapshot(&args.guard, args.objects.clone()).await {
                        Ok(s) => s,
                        Err(e) => return Ok(e),
                    };
                let op = Op::File(FileArgs {
                    background: false,
                    guard: Guard::default(),
                    ..args
                });
                self.start_worker(snapshot, op, revision, None).await
            }
            FileAction::Validate => {
                if let Err(e) = self.local_jobs_only("A background validation") {
                    return Ok(e);
                }
                let path = match args.path.clone() {
                    Some(p) => p,
                    None => match self.call_raw(Op::File(FileArgs::default()), None).await {
                        Ok(r) => match r.data.as_ref().and_then(|d| d["path"].as_str()) {
                            Some(p) => p.to_string(),
                            None => {
                                return Ok(error_with(
                                    ErrorCode::InvalidArgument,
                                    "the current file has never been saved; give the path of a .blend to validate",
                                ));
                            }
                        },
                        Err(e) => return Ok(e),
                    },
                };
                if !path.to_lowercase().ends_with(".blend") {
                    return Ok(error_with(
                        ErrorCode::InvalidArgument,
                        "the path must end in .blend",
                    ));
                }
                match self
                    .jobs
                    .start_validate(self.sessions.cfg.blender.as_deref(), &path)
                {
                    Ok(data) => Self::job_started("validate", data),
                    Err(e) => error_result(format!("{e:#}")),
                }
            }
            _ => error_with(
                ErrorCode::InvalidArgument,
                "background=true applies to save_copy, export and validate",
            ),
        })
    }

    /// Starts an export or bake worker on a snapshot; gives the snapshot
    /// back to `resumed` when the new job cannot start.
    async fn start_worker(
        &self,
        snapshot: PathBuf,
        op: Op,
        revision: Option<u64>,
        resumed: Option<&crate::jobs::JobRecord>,
    ) -> CallToolResult {
        let kind = op.name();
        let bridge_dir =
            match tokio::task::spawn_blocking(crate::sessions::runtime_bridge_dir).await {
                Ok(Ok(d)) => d,
                Ok(Err(e)) => return error_with(ErrorCode::Unsupported, format!("{e:#}")),
                Err(e) => return error_with(ErrorCode::Internal, e.to_string()),
            };
        match self.jobs.start_bridge_worker(
            self.sessions.cfg.blender.as_deref(),
            self.sessions.cfg.factory_startup,
            &bridge_dir,
            snapshot,
            op,
            revision,
            resumed,
        ) {
            Ok(data) => Self::job_started(if kind == "file" { "export" } else { kind }, data),
            Err(e) => error_result(format!("{e:#}")),
        }
    }

    /// render action=start: the editing Blender checks the arguments and
    /// plans the cells, free space is checked where the outputs go, and a
    /// worker renders from a snapshot of the scene.
    async fn render_start(&self, mut args: RenderArgs) -> CallToolResult {
        // Refused as the blocking render refuses it, before anything
        // (a checkpoint, a worker) is created.
        if let Some(frames) = args.frames
            && let Err(e) = bmcp_proto::render::check_frames(frames)
        {
            return error_result(format!("Invalid arguments: {e}"));
        }
        let id = crate::jobs::new_id(JobKind::Render);
        if args.output.is_none() {
            let base = std::env::temp_dir()
                .join(format!("bmcp_{id}"))
                .to_string_lossy()
                .replace('\\', "/");
            let (output, format) = bmcp_proto::render::start_defaults(&base, &args);
            args.output = Some(output);
            if let Some(f) = format {
                args.file_format = Some(f.into());
            }
        }
        // The editing Blender checks every argument and lists the cells.
        let mut plan = match self.call(Op::Render(args.clone())).await {
            Ok(reply) => reply.data.unwrap_or_default(),
            Err(e) => return e,
        };
        // Outputs come back absolute, for the worker.
        if let Some(o) = plan["output"].as_str() {
            args.output = Some(o.to_string());
        }
        let (min_gb, min_warning) = crate::jobs::min_free_gb();
        let mut warnings: Vec<String> = min_warning.into_iter().collect();
        let free = plan["disk"]["free_bytes"].as_u64();
        let disk = plan["disk"]["path"].as_str().unwrap_or("").to_string();
        // Before the checkpoint is written, then with its size.
        match crate::jobs::admit(free, min_gb, 0, &disk) {
            Ok(w) => warnings.extend(w),
            Err(e) => return error_result(e),
        }
        let (ckpt, revision) = match self.snapshot(&args.guard, Vec::new()).await {
            Ok(s) => s,
            Err(e) => return e,
        };
        let ckpt_bytes = std::fs::metadata(&ckpt).map(|m| m.len()).unwrap_or(0);
        if let Err(e) = crate::jobs::admit(free, min_gb, ckpt_bytes, &disk) {
            let _ = std::fs::remove_file(&ckpt);
            return error_result(e);
        }
        if let Some(planned) = plan["warnings"].as_array() {
            warnings.extend(planned.iter().filter_map(|w| w.as_str().map(String::from)));
        }
        plan["warnings"] = json!(warnings);
        match self.jobs.start_render(
            id,
            self.sessions.cfg.blender.as_deref(),
            self.sessions.cfg.factory_startup,
            ckpt,
            &args,
            &plan,
            revision,
            None,
        ) {
            Ok(data) => render_started(data),
            Err(e) => error_result(format!("{e:#}")),
        }
    }

    /// Runs one operation on the active instance and records the files it
    /// wrote. The error is the tool result to hand back as it is.
    #[allow(
        clippy::result_large_err,
        reason = "the error is the finished tool result, returned as it is"
    )]
    pub async fn call(&self, op: Op) -> Result<Reply, CallToolResult> {
        self.call_with(op, None).await
    }

    /// Like call, forwarding progress events from Blender to the sender.
    #[allow(
        clippy::result_large_err,
        reason = "the error is the finished tool result, returned as it is"
    )]
    pub async fn call_with(
        &self,
        op: Op,
        progress: Option<Progress>,
    ) -> Result<Reply, CallToolResult> {
        let writes = writes_of(&op);
        let mut reply = self.call_raw(op, progress).await?;
        if let Some(w) = writes {
            self.record_written(w, &mut reply).await;
        }
        Ok(reply)
    }

    /// Runs an operation whose image blobs become one compressed picture:
    /// a labelled contact sheet for several tiles, a plain preview for one.
    async fn run_visual(
        &self,
        op: Op,
        max_side: u32,
        progress: Option<Progress>,
    ) -> Result<CallToolResult, McpError> {
        let look = matches!(op, Op::Look(_));
        let reply = match self.call_with(op, progress).await {
            Ok(r) => r,
            Err(e) => return Ok(e),
        };
        let mut text = reply.text;
        let mut data = reply.data;
        let mut tiles: Vec<(String, Vec<u8>)> =
            reply.blobs.into_iter().map(|b| (b.name, b.bytes)).collect();
        if look && !tiles.is_empty() {
            let (done, line) = tokio::task::spawn_blocking(move || {
                let line = crate::images::look_overlays(&mut tiles, &mut data, max_side);
                ((tiles, data), line)
            })
            .await
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
            (tiles, data) = done;
            match line {
                Ok(Some(line)) => {
                    text.push('\n');
                    text.push_str(&line);
                }
                Ok(None) => {}
                Err(e) => return Ok(error_result(format!("{e:#}"))),
            }
        }
        let mut content = vec![ContentBlock::text(text)];
        if !tiles.is_empty() && max_side > 0 {
            let jpeg = tokio::task::spawn_blocking(move || {
                if tiles.len() == 1 {
                    crate::images::preview(&tiles[0].1, max_side)
                } else {
                    crate::images::contact_sheet(&tiles, max_side)
                }
            })
            .await
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
            match jpeg {
                Ok(bytes) => {
                    if let Some(Value::Object(data)) = &mut data
                        && let Ok((width, height)) = image::ImageReader::with_format(
                            Cursor::new(&bytes),
                            image::ImageFormat::Jpeg,
                        )
                        .into_dimensions()
                    {
                        data.insert("preview_size".into(), json!([width, height]));
                    }
                    content.push(ContentBlock::image(
                        base64::engine::general_purpose::STANDARD.encode(bytes),
                        "image/jpeg",
                    ));
                }
                Err(e) => content.push(ContentBlock::text(format!(
                    "(could not encode the image: {e:#})"
                ))),
            }
        }
        let mut result = CallToolResult::success(content);
        result.structured_content = data;
        Ok(result)
    }

    async fn run(&self, op: Op) -> Result<CallToolResult, McpError> {
        let guard = op.guard().cloned();
        let tool = op.name();
        let args = guard.as_ref().and_then(|g| keyed(g, &op));
        self.idempotent(tool, args, guard.as_ref(), async move {
            Ok(match self.call(op).await {
                Ok(reply) => reply_to_result(reply),
                Err(e) => e,
            })
        })
        .await
    }
}

impl BlenderServer {
    /// What is running now: this server's jobs and the calls on their way
    /// to Blender.
    fn busy(&self) -> Value {
        let jobs = self.jobs.running();
        let ops: Vec<Value> = self
            .in_flight
            .lock()
            .unwrap()
            .iter()
            .map(|(_, op, since)| {
                json!({"op": op, "seconds": (since.elapsed().as_secs_f64() * 100.0).round() / 100.0})
            })
            .collect();
        json!({"busy": !jobs.is_empty() || !ops.is_empty(), "jobs": jobs, "ops_in_flight": ops})
    }

    async fn session_status(&self, server: Value) -> CallToolResult {
        let busy = self.busy();
        let (ready, instance, why) = match self.sessions.client().await {
            Ok(c) => {
                // A Blender busy with a long call answers late: that is not ready.
                let ping =
                    tokio::time::timeout(Duration::from_secs(2), c.call(Op::Ping, None)).await;
                let ready = matches!(ping, Ok(Ok(_)));
                let instance = instance_json(
                    c.info.pid,
                    &c.ack.blender_version,
                    &c.ack.bridge_version,
                    c.ack.headless,
                    &c.ack.capabilities,
                );
                let why = (!ready).then(|| match ping {
                    Err(_) => {
                        "Blender did not answer within 2 s (it is working on a call)".to_string()
                    }
                    Ok(Err(CallError::Failed(f))) => f.message,
                    Ok(Err(CallError::Transport(m))) => m,
                    Ok(Ok(_)) => String::new(),
                });
                (ready, instance, why)
            }
            Err(e) => (false, Value::Null, Some(format!("{e:#}"))),
        };
        let mut lines = vec![format!(
            "ready: {}{}",
            if ready { "yes" } else { "no" },
            why.as_deref()
                .map(|w| format!(" ({w})"))
                .unwrap_or_default()
        )];
        if let Some(pid) = instance["pid"].as_u64() {
            lines.push(format!("active: pid {pid}"));
        }
        let jobs: Vec<String> = busy["jobs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|j| j.as_str().map(String::from))
            .collect();
        lines.push(format!(
            "running jobs: {}",
            if jobs.is_empty() {
                "none".to_string()
            } else {
                jobs.join(", ")
            }
        ));
        let ops: Vec<String> = busy["ops_in_flight"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|o| format!("{} ({} s)", o["op"].as_str().unwrap_or("?"), o["seconds"]))
            .collect();
        lines.push(format!(
            "calls in flight: {}",
            if ops.is_empty() {
                "none".to_string()
            } else {
                ops.join(", ")
            }
        ));
        data_result(
            lines.join("\n"),
            json!({
                "ready": ready,
                "busy": busy,
                "instance": instance,
                "reason": why,
                "server": server,
            }),
        )
    }

    async fn session_jobs(&self, args: &SessionArgs) -> CallToolResult {
        let Some(id) = args.job_id.as_deref() else {
            let mut all = self.jobs.all();
            let total = all.len();
            let limit = args.limit.unwrap_or(50).max(1);
            if all.len() > limit {
                all.drain(..all.len() - limit);
            }
            let text = if all.is_empty() {
                "No background jobs.".to_string()
            } else {
                let mut lines: Vec<String> = all.iter().map(|j| j.line()).collect();
                if total > all.len() {
                    lines.insert(0, format!("(the newest {} of {total})", all.len()));
                }
                lines.join("\n")
            };
            let list: Vec<Value> = all.iter().map(|j| j.to_json(None)).collect();
            return data_result(
                text,
                json!({"jobs": list, "total": total, "running": self.jobs.running()}),
            );
        };
        let current = match self.jobs.get(id) {
            Some(r) => r,
            None => return error_with(ErrorCode::NotFound, format!("unknown job '{id}'")),
        };
        // Waiting without since_event waits for the next event.
        let since = args.since_event.unwrap_or(if args.wait_ms.is_some() {
            current.last_event
        } else {
            0
        });
        let rec = match args.wait_ms {
            Some(ms) if ms > 0 => {
                // Waiting sends nothing to Blender: later calls need not wait too.
                crate::order::let_next_go();
                match self.jobs.wait(id, since, ms.min(MAX_WAIT_MS)).await {
                    Ok(r) => r,
                    Err(e) => return error_result(format!("{e:#}")),
                }
            }
            _ => current,
        };
        let mut text = rec.line();
        for e in rec.events.iter().filter(|e| e.seq > since) {
            text.push_str(&format!("\n  #{} {}", e.seq, e.message));
        }
        if let Some(err) = rec.error.as_ref().and_then(|e| e["message"].as_str()) {
            text.push_str(&format!("\nerror: {err}"));
        }
        if !rec.artifacts.is_empty() {
            text.push_str(&format!("\nartifacts: {}", rec.artifacts.join(", ")));
        }
        data_result(text, rec.to_json(Some(since)))
    }

    async fn resume_job(&self, args: &SessionArgs) -> CallToolResult {
        let Some(id) = args.job_id.as_deref() else {
            return error_with(ErrorCode::InvalidArgument, "resume_job needs job_id");
        };
        if self.sessions.cfg.read_only {
            return read_only_denied();
        }
        if let Err(e) = self.local_jobs_only("Resuming a job") {
            return e;
        }
        let (old, snapshot) = match self.jobs.take_for_resume(id) {
            Ok(v) => v,
            Err(e) => return error_result(format!("{e:#}")),
        };
        let result = match old.kind {
            JobKind::Render => match serde_json::from_value::<RenderArgs>(old.args.clone()) {
                Ok(a) => match self.jobs.start_render(
                    crate::jobs::new_id(JobKind::Render),
                    self.sessions.cfg.blender.as_deref(),
                    self.sessions.cfg.factory_startup,
                    snapshot.clone(),
                    &a,
                    &Jobs::plan_of(&old),
                    old.source_revision,
                    Some(&old),
                ) {
                    Ok(data) => render_started(data),
                    Err(e) => error_result(format!("{e:#}")),
                },
                Err(e) => error_with(
                    ErrorCode::Internal,
                    format!("the recorded arguments of job {id} cannot be read: {e}"),
                ),
            },
            _ => match serde_json::from_value::<Op>(old.args.clone()) {
                Ok(op) => {
                    self.start_worker(snapshot.clone(), op, old.source_revision, Some(&old))
                        .await
                }
                Err(e) => error_with(
                    ErrorCode::Internal,
                    format!("the recorded arguments of job {id} cannot be read: {e}"),
                ),
            },
        };
        if result.is_error == Some(true) {
            self.jobs.give_back(&old, &snapshot);
        }
        result
    }

    async fn session_artifact(&self, args: &SessionArgs) -> CallToolResult {
        // Only the disk is read (a verify may hash a large file): later
        // calls need not wait for it.
        crate::order::let_next_go();
        let artifacts = self.jobs.artifacts.clone();
        let Some(id) = args.artifact_id.clone() else {
            let limit = args.limit.unwrap_or(20).max(1);
            let list = tokio::task::spawn_blocking(move || artifacts.list(limit))
                .await
                .unwrap_or_default();
            let text = if list.is_empty() {
                "No artifacts recorded.".to_string()
            } else {
                list.iter()
                    .map(|a| {
                        format!(
                            "{} | {} | {} | {} bytes{}",
                            a.id,
                            a.kind,
                            a.path,
                            a.bytes,
                            a.job_id
                                .as_deref()
                                .map(|j| format!(" | job {j}"))
                                .unwrap_or_default()
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            return data_result(text, json!({"artifacts": list}));
        };
        let verify = args.verify;
        let found = tokio::task::spawn_blocking(move || {
            if verify {
                artifacts.verify(&id)
            } else {
                artifacts
                    .get(&id)
                    .ok_or_else(|| anyhow::anyhow!("unknown artifact '{id}'"))
                    .and_then(|a| {
                        let text = format!(
                            "Artifact {} ({}): {}, {} bytes, sha256 {}{}{}",
                            a.id,
                            a.kind,
                            a.path,
                            a.bytes,
                            a.sha256.as_deref().unwrap_or("(still hashing)"),
                            match (a.width, a.height) {
                                (Some(w), Some(h)) => format!(", {w}x{h}"),
                                _ => String::new(),
                            },
                            a.source_revision
                                .map(|r| format!(", scene revision {r}"))
                                .unwrap_or_default()
                        );
                        Ok((text, serde_json::to_value(&a)?))
                    })
            }
        })
        .await;
        match found {
            Ok(Ok((text, data))) => data_result(text, data),
            Ok(Err(e)) => error_result(format!("{e:#}")),
            Err(e) => error_with(ErrorCode::Internal, e.to_string()),
        }
    }
}

#[tool_router]
impl BlenderServer {
    #[tool(
        description = "Run Python in Blender as one transaction. Returns printed output, the value of a trailing expression, and a diff of what changed in the scene. On an exception the scene is rolled back. Use it for anything the dedicated tools do not cover."
    )]
    async fn exec(
        &self,
        Parameters(args): Parameters<ExecArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Exec(args)).await
    }

    #[tool(
        description = "Compact scene overview: settings, collections, and one line per object with the columns you pick. Filter by name glob, type, collection or selection. Start here to learn what exists. instances=true lists the evaluated instances. With view_layer_action it manages view layers instead: list them with their material override and per-collection exclude/holdout/indirect_only flags, create, activate, set those, or delete (each change is one undo step)."
    )]
    async fn scene(
        &self,
        Parameters(args): Parameters<SceneArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Scene(args)).await
    }

    #[tool(
        description = "Read-only lookups, picked by action. datablock (default): everything about one datablock or struct (target): its properties (those changed from default unless all=true), nested data, custom properties; works on any type through RNA introspection. docs: the Blender Python API read from the running Blender, so it matches this exact version: an operator, a type or a member for full signatures and enum values, or search by keywords (query); use it before guessing at an API. mesh: mesh geometry in bulk (object): counts and bounds, and on request vertex positions, faces, edges, normals or UVs, paged, with modifiers applied or in world space.",
        annotations(read_only_hint = true)
    )]
    async fn inspect(
        &self,
        Parameters(args): Parameters<InspectArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Inspect(args)).await
    }

    #[tool(
        description = "See the scene. Returns one image: several orthographic angles on a labelled sheet (default), the scene camera, the user's viewport, the camera across frames, saved viewpoints or cameras on one sheet, a free view (pose), a section, image datablocks and files, or a comparison of two images with difference metrics. Diagnostic shadings (clay, face_orientation, material_id, uv_checker, wireframe) expose form, flipped normals, material assignments and UVs; labels names objects in the picture, crop zooms into a detail, clip cuts away near or far geometry. Nothing in the scene changes.",
        annotations(read_only_hint = true)
    )]
    async fn look(
        &self,
        Parameters(args): Parameters<LookArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run_visual(Op::Look(args), 2048, None).await
    }

    #[tool(
        description = "Final render with the scene's engine (or an override): blocking still or animation (action=run, default), or a background worker from a checkpoint (start, then status, image with optional crop, cell and pass, or cancel). cameras or viewpoints render as cells, passes (with light groups and exposure variants) go to a multilayer EXR or PNGs, skip_existing resumes. settings reads the effective configuration (fields picks groups) and warns about conflicts such as GPU without a compute device; configure applies the typed fields and raw scene paths in `settings` as one undo step, returning the changes, what the engine cannot take, warnings and the effective result. For quick checks use look."
    )]
    async fn render(
        &self,
        Parameters(args): Parameters<RenderArgs>,
        meta: RequestMetaObject,
        peer: Peer<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let max_side = args.preview_size.unwrap_or(1024);
        match args.action {
            RenderAction::Start => {
                if self.sessions.cfg.read_only {
                    return Ok(read_only_denied());
                }
                if self.sessions.cfg.remote.is_some() {
                    return Ok(error_with(
                        ErrorCode::Unsupported,
                        "render start needs the server and Blender to share a disk, which a --connect session does not guarantee; use action=run, which renders inside the remote Blender.",
                    ));
                }
                let guard = args.guard.clone();
                self.idempotent("render", keyed(&guard, &args), Some(&guard), async {
                    Ok(self.render_start(args.clone()).await)
                })
                .await
            }
            RenderAction::Status => match self.jobs.render_status(args.job_id.as_deref()) {
                Ok((text, data)) => {
                    let mut res = text_result(text);
                    res.structured_content = Some(data);
                    Ok(res)
                }
                Err(e) => Ok(error_result(format!("{e:#}"))),
            },
            RenderAction::Cancel => {
                let Some(id) = args.job_id.as_deref() else {
                    return Ok(error_result("cancel needs job_id"));
                };
                match self.jobs.cancel(id).await {
                    Ok((text, data)) => {
                        let mut res = text_result(text);
                        res.structured_content = Some(data);
                        Ok(res)
                    }
                    Err(e) => Ok(error_result(format!("{e:#}"))),
                }
            }
            RenderAction::Image => {
                let Some(id) = args.job_id.as_deref() else {
                    return Ok(error_result("image needs job_id"));
                };
                let (path, mut data, sha) = match self.jobs.output_for_image(
                    id,
                    args.camera.as_deref(),
                    args.pass.as_deref(),
                ) {
                    Ok(v) => v,
                    Err(e) => return Ok(error_result(format!("{e:#}"))),
                };
                if max_side == 0 {
                    let mut res = text_result(format!("Render job {id}: {}.", path.display()));
                    res.structured_content = Some(data);
                    return Ok(res);
                }
                let bytes = match std::fs::read(&path) {
                    Ok(b) => b,
                    Err(e) => return Ok(error_result(format!("reading {}: {e}", path.display()))),
                };
                let crop = args.crop;
                let encoded = tokio::task::spawn_blocking(move || {
                    crate::images::crop_preview(&bytes, crop, max_side)
                })
                .await
                .map_err(|e| McpError::internal_error(e.to_string(), None))?;
                match encoded {
                    Ok((jpeg, full, prev)) => {
                        let rect = crop.map_or([0, 0, full[0], full[1]], |c| {
                            crate::images::crop_rect(full, c)
                        });
                        if let Some(obj) = data.as_object_mut() {
                            obj.insert("full_size".into(), json!(full));
                            obj.insert("full_resolution".into(), json!(full));
                            obj.insert("crop_rect".into(), json!(rect));
                            obj.insert("preview_size".into(), json!(prev));
                            obj.insert("path".into(), json!(path.to_string_lossy()));
                            obj.insert("sha256".into(), json!(sha));
                            if let Some(c) = crop {
                                obj.insert("crop".into(), json!(c));
                            }
                        }
                        let what = match (data["cell"].as_str(), args.pass.as_deref()) {
                            (Some(cell), Some(pass)) => format!(" {cell} pass {pass}"),
                            (Some(cell), None)
                                if data["cells"].as_array().is_some_and(|c| c.len() > 1) =>
                            {
                                format!(" {cell}")
                            }
                            _ => String::new(),
                        };
                        let mut res = CallToolResult::success(vec![
                            ContentBlock::text(format!(
                                "Render job {id}{what}: {} ({}x{}, crop [{}, {}, {}, {}], preview {}x{}){}.",
                                path.display(),
                                full[0],
                                full[1],
                                rect[0],
                                rect[1],
                                rect[2],
                                rect[3],
                                prev[0],
                                prev[1],
                                sha.as_deref()
                                    .map(|s| format!(", sha256={s}"))
                                    .unwrap_or_default()
                            )),
                            ContentBlock::image(
                                base64::engine::general_purpose::STANDARD.encode(jpeg),
                                "image/jpeg",
                            ),
                        ]);
                        res.structured_content = Some(data);
                        Ok(res)
                    }
                    Err(e) => Ok(error_result(format!("{e:#}"))),
                }
            }
            RenderAction::Settings | RenderAction::Configure => self.run(Op::Render(args)).await,
            RenderAction::Run => {
                // Clients that sent a progress token get one notification per frame.
                let progress = meta.get_progress_token().map(|token| {
                    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(f32, String)>();
                    tokio::spawn(async move {
                        while let Some((fraction, message)) = rx.recv().await {
                            let update =
                                ProgressNotificationParam::new(token.clone(), fraction as f64)
                                    .with_total(1.0)
                                    .with_message(message);
                            if peer.notify_progress(update).await.is_err() {
                                break;
                            }
                        }
                    });
                    tx
                });
                let guard = args.guard.clone();
                let op = Op::Render(args);
                self.idempotent("render", keyed(&guard, &op), Some(&guard), async move {
                    self.run_visual(op, max_side, progress).await
                })
                .await
            }
        }
    }

    #[tool(
        description = "Node trees as data, for shader materials, worlds, geometry nodes and the compositor. get dumps a tree as JSON; apply builds or edits one from the same JSON (nodes, values, links, group interface) in one call and lays new nodes out; describe lists a node type's sockets and properties; search finds node types by name. Prefer this over writing node code by hand."
    )]
    async fn nodes(
        &self,
        Parameters(args): Parameters<NodesArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Nodes(args)).await
    }

    #[tool(
        description = "Files: the .blend (info, open, save, save_as, save_copy, new, deps, relink, purge, dedupe, validate, diff) and 3D exchange (export, import). save_copy leaves the working file alone (a checkpoint); atomic=true makes save_as and save_copy write a temporary file, check it and rename it into place, so a failed save never damages an existing file. Opening or starting a new file refuses to drop unsaved changes unless told to; with discard_changes it first keeps them in a recovery copy and reports its path. background=true returns a job_id at once: save_copy runs on Blender's next tick, export runs in a worker from a snapshot, validate reopens the file in a fresh Blender. export: presets for unity, unreal, godot, web and print; verify_reimport reads the file back and compares objects, triangles and materials; exports the given objects, else the selection with selected=true, else the whole scene. import: a 3D file, or objects or collections appended or linked from a .blend (one undo step)."
    )]
    async fn file(
        &self,
        Parameters(args): Parameters<FileArgs>,
    ) -> Result<CallToolResult, McpError> {
        if args.background {
            let guard = args.guard.clone();
            return self
                .idempotent(
                    "file",
                    keyed(&guard, &args),
                    Some(&guard),
                    self.file_background(args.clone()),
                )
                .await;
        }
        self.run(Op::File(args)).await
    }

    #[tool(
        description = "Undo or redo steps in Blender's history and report what changed. Every mutating tool call is one step."
    )]
    async fn undo(
        &self,
        Parameters(args): Parameters<UndoArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Undo(args)).await
    }

    #[tool(
        description = "Free CC0 assets from Poly Haven. search finds HDRIs, PBR textures or models; import downloads one (cached) and sets it up: an HDRI becomes the world lighting, a texture becomes a full PBR material (optionally assigned to an object), a model is added to the scene."
    )]
    async fn assets(
        &self,
        Parameters(args): Parameters<AssetsArgs>,
    ) -> Result<CallToolResult, McpError> {
        let blocking_err =
            |e: tokio::task::JoinError| McpError::internal_error(e.to_string(), None);
        match args.action {
            AssetsAction::Search => {
                let kind = args.kind.unwrap_or(AssetKind::Texture);
                let query = args.query.unwrap_or_default();
                let limit = args.limit.unwrap_or(20).clamp(1, 100);
                // Nothing goes to Blender: later calls need not wait for the web.
                crate::order::let_next_go();
                let found =
                    tokio::task::spawn_blocking(move || assets::search(kind, &query, limit))
                        .await
                        .map_err(blocking_err)?;
                Ok(match found {
                    Ok(text) => text_result(text),
                    Err(e) => error_result(format!("{e:#}")),
                })
            }
            AssetsAction::Import => {
                let Some(id) = args.id else {
                    return Ok(error_result(
                        "import needs an id; use action=search to find one",
                    ));
                };
                if self.sessions.cfg.read_only {
                    return Ok(error_result("Denied: the server is in read-only mode."));
                }
                if self.sessions.cfg.remote.is_some() {
                    return Ok(error_result(
                        "assets import downloads files to this machine, which the remote Blender cannot read; search works, import does not over --connect.",
                    ));
                }
                let (id2, res) = (id.clone(), args.resolution.clone());
                let fetched =
                    tokio::task::spawn_blocking(move || assets::fetch(&id2, res.as_deref()))
                        .await
                        .map_err(blocking_err)?;
                let fetched = match fetched {
                    Ok(f) => f,
                    Err(e) => return Ok(error_result(format!("{e:#}"))),
                };
                let path_of = |role: &str| {
                    fetched
                        .files
                        .iter()
                        .find(|(r, _)| r == role)
                        .map(|(_, p)| p.to_string_lossy().replace('\\', "/"))
                };
                let op = match fetched.kind {
                    AssetKind::Model => Op::File(FileArgs {
                        action: FileAction::Import,
                        path: path_of("model"),
                        ..Default::default()
                    }),
                    kind => {
                        let mut files = serde_json::Map::new();
                        for (role, path) in &fetched.files {
                            files.insert(
                                role.clone(),
                                serde_json::json!(path.to_string_lossy().replace('\\', "/")),
                            );
                        }
                        Op::Asset(AssetArgs {
                            kind: if kind == AssetKind::Hdri {
                                "hdri".into()
                            } else {
                                "texture".into()
                            },
                            name: id.clone(),
                            files,
                            object: args.object,
                        })
                    }
                };
                Ok(match self.call(op).await {
                    Ok(mut reply) => {
                        reply.text = format!(
                            "Poly Haven {id} at {}.
{}",
                            fetched.resolution, reply.text
                        );
                        reply_to_result(reply)
                    }
                    Err(e) => e,
                })
            }
        }
    }

    #[tool(
        description = "Objects without a script: create primitives, lights, cameras, empties, text, curves from points or splines and collection instances; transform (yaw_only keeps objects upright); duplicate; delete; parent; join; apply transforms; move the origin; collections (move, create, rename, reparent, flags); select; show or hide; rename; convert to mesh; drop onto the surface below; drape onto chosen surface objects (rigidly by origin or lowest point, optionally tilted to the surface normal, or vertex by vertex); scatter seeded copies (linked by default) over surface meshes, avoiding exclude footprints, with structured placement data; set or remove custom properties; proxy (lighter viewport only). shared_policy decides what apply, origin, convert and join do to data shared with other objects. Takes names or globs. One undo step."
    )]
    async fn object(
        &self,
        Parameters(args): Parameters<ObjectArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Object(Box::new(args))).await
    }

    #[tool(
        description = "Set properties of any datablock or struct by name: the write side of inspect. Works for objects, modifiers, materials, lights, cameras, render and scene settings, custom properties. Wrong names or values come back with the valid ones."
    )]
    async fn set(&self, Parameters(args): Parameters<SetArgs>) -> Result<CallToolResult, McpError> {
        self.run(Op::Set(args)).await
    }

    #[tool(
        description = "The modifier stack of one or more objects: list it, add a modifier with its properties, change it, toggle it in viewport and render, apply it into the mesh, remove it, or reorder it. Geometry Nodes inputs are listed and set by socket name or identifier."
    )]
    async fn modifier(
        &self,
        Parameters(args): Parameters<ModifierArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Modifier(args)).await
    }

    #[tool(
        description = "Principled materials from plain values: colour, metallic, roughness, emission, alpha, transmission, and image textures per channel (correct colour spaces and normal map wired), with tiling via uv_scale, uv_offset and uv_rotation. set creates or updates and can assign to objects; linked_policy decides what happens to values aimed at texture-driven inputs. assign and list do the rest; replace swaps one material for another keeping slots; textures lists, packs, unpacks, recolours, repoints or reloads images; repair fixes imported FBX and OBJ materials; manifest gives JSON. For anything more elaborate use nodes."
    )]
    async fn material(
        &self,
        Parameters(args): Parameters<MaterialArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Material(args)).await
    }

    #[tool(
        description = "Process meshes in one call: merge by distance, recalculate or flip normals, triangulate, tris to quads, decimate to a ratio or triangle count, subdivide, voxel remesh, fill holes, delete loose geometry, remove degenerates, limited dissolve, shade smooth/flat/auto, convex hull, boolean with another object (applied, or kept as a live modifier), symmetrize, separate loose parts or by material, and modelling on parts of a mesh: extrude, inset, bevel, set_face_material, set_sharp. select restricts an edit to faces, edges or vertices by index, material or bounding box. preserve_normals keeps custom split normals through triangulate, dissolve and shade_auto. set_geometry creates a mesh object, or replaces the geometry of an existing one, from verts and faces in one call: fast for any size, objects[0] names it. Reports counts before and after. The fixes for what measure action=check reports."
    )]
    async fn mesh_edit(
        &self,
        Parameters(args): Parameters<MeshEditArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::MeshEdit(args)).await
    }

    #[tool(
        description = "UVs: smart project, seam-based unwrap, cube, cylinder, sphere, lightmap pack, repack existing islands, planar projection (optionally in real-world metres per tile), transform (scale, rotate, offset existing UVs), transfer from another object, align (islands to a direction along +U), and a read-only audit (coverage, degenerate faces, islands outside 0-1, custom normals, texel density, orientation). Can write to a named UV layer. Needed before textures and baking."
    )]
    async fn uv(&self, Parameters(args): Parameters<UvArgs>) -> Result<CallToolResult, McpError> {
        self.run(Op::Uv(args)).await
    }

    #[tool(
        description = "Bake textures with Cycles: normal, ambient occlusion, diffuse, roughness, emission, combined and more, from high-poly objects onto a low-poly one or from an object's own shading. Creates the image, bakes, optionally saves it and wires it into the material. Returns a preview. background=true bakes to output in a worker from a snapshot and returns a job_id at once."
    )]
    async fn bake(
        &self,
        Parameters(args): Parameters<BakeArgs>,
    ) -> Result<CallToolResult, McpError> {
        let guard = args.guard.clone();
        if args.background {
            if self.sessions.cfg.read_only {
                return Ok(read_only_denied());
            }
            if let Err(e) = self.local_jobs_only("A background bake") {
                return Ok(e);
            }
            if args.output.as_deref().is_none_or(|o| o.trim().is_empty()) {
                return Ok(error_with(
                    ErrorCode::InvalidArgument,
                    "a background bake needs output: the worker's scene is thrown away, so the image must be saved to a file",
                ));
            }
            return self
                .idempotent("bake", keyed(&guard, &args), Some(&guard), async {
                    let (snapshot, revision) =
                        match self.snapshot(&args.guard, vec![args.object.clone()]).await {
                            Ok(s) => s,
                            Err(e) => return Ok(e),
                        };
                    let op = Op::Bake(BakeArgs {
                        background: false,
                        preview_size: Some(0),
                        connect: Some(false),
                        guard: Guard::default(),
                        ..args.clone()
                    });
                    Ok(self.start_worker(snapshot, op, revision, None).await)
                })
                .await;
        }
        let max_side = args.preview_size.unwrap_or(768);
        let op = Op::Bake(args);
        self.idempotent("bake", keyed(&guard, &op), Some(&guard), async move {
            self.run_visual(op, max_side, None).await
        })
        .await
    }

    #[tool(
        description = "Keyframe animation: insert keyframes on any property (with values and interpolation), read the channels and keys of a datablock, clear them, and set the scene's frame range, frame rate and current frame. camera_path keys an orbit, a fly-through or a ride along a curve. Check the motion with look view=frames."
    )]
    async fn animate(
        &self,
        Parameters(args): Parameters<AnimateArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Animate(args)).await
    }

    #[tool(
        description = "Set up a scene for a good render in one call: a camera that frames the targets (with optional 2-point architectural perspective, clip, lens shift and depth of field), studio or sun lighting sized to them, a world colour or local HDRI with rotation, a ground plane or shadow catcher, colour management (view transform, exposure, look), and engine, samples and resolution. Everything it makes is named Stage_* and replaced when called again. viewpoint_action saves the scene camera's pose, lens, shift, clipping, depth of field, resolution and colour management under a name in the .blend, and loads, lists or deletes saved viewpoints."
    )]
    async fn stage(
        &self,
        Parameters(args): Parameters<StageArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Stage(args)).await
    }

    #[tool(
        description = "Spatial facts in world space with modifiers applied, picked by action: bounds, distance, raycast (one or a batch, with hit material), overlaps, islands, nearest surface points, camera_pick (image [x, y] to object/face/material), surface_sample (a height grid), section (a plane through meshes) and placement (ground gap, tilt, no-go overlap). Use it to place things precisely, inspect renders and find floating or interpenetrating parts. check validates meshes or the whole scene for a destination (profile general, game, print, scene or heavy) and reports problems with counts: non-manifold edges, flipped normals, zero-area faces, loose vertices, n-gons, missing UVs, unapplied scale, triangle budget, watertightness; scene profile: missing textures and libraries, wrong colour spaces, visibility mismatches, orphans; heavy: render weight. mesh_edit does the fixing. Results also come back as structured data.",
        annotations(read_only_hint = true)
    )]
    async fn measure(
        &self,
        Parameters(args): Parameters<MeasureArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Measure(args)).await
    }

    #[tool(
        description = "Several tool calls in one round trip. Each step names a tool (object, set, modifier, material, mesh_edit, nodes, uv, animate, stage, scene, inspect, measure, file, exec, or render with action settings or configure) and its usual arguments, including its action. Every step is checked before any runs. By default the batch is atomic: one undo step, and if any step fails all of them are rolled back. dry_run only validates. expected_revision (the revision scene and file report) refuses to run if the scene changed meanwhile. Returns each step's result and the revision before and after."
    )]
    async fn batch(
        &self,
        Parameters(args): Parameters<BatchArgs>,
    ) -> Result<CallToolResult, McpError> {
        // A bridge that predates batch could not even decode the request.
        if let Ok(client) = self.sessions.client().await
            && !client.ack.capabilities.iter().any(|c| c == "batch")
        {
            return Ok(error_result(format!(
                "The Blender bridge (pid {}, version {}) does not support batch. Update the rust-blender-mcp extension or launch a new session.",
                client.info.pid, client.ack.bridge_version
            )));
        }
        self.run(Op::Batch(args)).await
    }

    #[tool(
        description = "Manage Blender instances: list them, pick the active one, launch a new one (windowed or headless), or close a headless one. status: whether Blender answers and what is busy. jobs: background renders, exports, bakes, saves and validations with progress and numbered events (since_event, wait_ms to wait for news); they outlive the server (a job running when it stopped reads interrupted). cancel_job stops one; resume_job runs a failed or interrupted render, export or bake again from its snapshot, skipping outputs that already validate. artifact: files written through this server with size, SHA-256, pixel size and source revision; verify hashes and decodes again."
    )]
    async fn session(
        &self,
        Parameters(args): Parameters<SessionArgs>,
    ) -> Result<CallToolResult, McpError> {
        let policy = format!(
            "this server: exec policy {}, {}",
            format!("{:?}", self.sessions.cfg.policy).to_lowercase(),
            if self.sessions.cfg.read_only {
                "read-only"
            } else {
                "read-write"
            }
        );
        let server_json = json!({
            "exec_policy": self.sessions.cfg.policy,
            "read_only": self.sessions.cfg.read_only,
        });
        let describe = |c: &crate::client::Client| {
            (
                format!(
                    "{}{}",
                    instance_line(
                        c.info.pid,
                        &c.ack.blender_version,
                        &c.ack.bridge_version,
                        c.ack.headless,
                        &c.ack.capabilities,
                    ),
                    match (&c.remote, &c.info.tcp) {
                        (Some(addr), _) => format!(" | remote tcp {addr}"),
                        (None, Some(addr)) => format!(" | also on tcp {addr}"),
                        (None, None) => String::new(),
                    }
                ),
                instance_json(
                    c.info.pid,
                    &c.ack.blender_version,
                    &c.ack.bridge_version,
                    c.ack.headless,
                    &c.ack.capabilities,
                ),
            )
        };
        let active_result = |prefix: &str, c: &crate::client::Client| {
            let (line, mut data) = describe(c);
            data["server"] = server_json.clone();
            let mut result = text_result(format!("{prefix}: {line}\n{policy}"));
            result.structured_content = Some(data);
            result
        };
        Ok(match args.action {
            SessionAction::List if self.sessions.cfg.remote.is_some() => {
                match self.sessions.client().await {
                    Ok(c) => {
                        let (line, _) = describe(&c);
                        text_result(format!(
                            "* {line}
(* = active)"
                        ))
                    }
                    Err(e) => error_result(format!("{e:#}")),
                }
            }
            SessionAction::List => {
                let active = self.sessions.active_pid().await;
                let found = discover();
                if found.is_empty() {
                    text_result(
                        "No local Blender instances are running. Use action=launch to start one.",
                    )
                } else {
                    let lines: Vec<String> = found
                        .iter()
                        .map(|i| {
                            format!(
                                "{} {}",
                                if active == Some(i.pid) { "*" } else { " " },
                                instance_line(
                                    i.pid,
                                    &i.blender_version,
                                    &i.bridge_version,
                                    i.headless,
                                    &i.capabilities
                                )
                            )
                        })
                        .collect();
                    let instances: Vec<Value> = found
                        .iter()
                        .map(|i| {
                            let mut v = instance_json(
                                i.pid,
                                &i.blender_version,
                                &i.bridge_version,
                                i.headless,
                                &i.capabilities,
                            );
                            v["active"] = json!(active == Some(i.pid));
                            v
                        })
                        .collect();
                    let mut result =
                        text_result(format!("{}\n(* = active)\n{policy}", lines.join("\n")));
                    result.structured_content = Some(json!({
                        "active_pid": active,
                        "instances": instances,
                        "server": server_json,
                    }));
                    result
                }
            }
            SessionAction::Use => match args.pid {
                None => error_result("pid is required for action=use"),
                Some(pid) => match self.sessions.select(pid).await {
                    Ok(c) => active_result("Active", &c),
                    Err(e) => error_result(format!("{e:#}")),
                },
            },
            SessionAction::Launch => match self
                .sessions
                .launch(args.headless, args.file.as_deref(), args.factory_startup)
                .await
            {
                Ok(c) => active_result("Launched and active", &c),
                Err(e) => error_result(format!("{e:#}")),
            },
            SessionAction::Close => match self.sessions.close(args.pid).await {
                Ok(pid) => text_result(format!("Closed pid {pid}")),
                Err(e) => error_result(format!("{e:#}")),
            },
            SessionAction::Status => self.session_status(server_json.clone()).await,
            SessionAction::Jobs => self.session_jobs(&args).await,
            SessionAction::CancelJob => match args.job_id.as_deref() {
                None => error_with(ErrorCode::InvalidArgument, "cancel_job needs job_id"),
                Some(id) => match self.jobs.cancel(id).await {
                    Ok((text, data)) => data_result(text, data),
                    Err(e) => error_result(format!("{e:#}")),
                },
            },
            SessionAction::ResumeJob => self.resume_job(&args).await,
            SessionAction::Artifact => self.session_artifact(&args).await,
        })
    }
}

/// name, description, argument (name, description), text. {arg} is replaced
/// by the argument's value.
const PROMPTS: &[(&str, &str, (&str, &str), &str)] = &[
    (
        "game_asset",
        "Model a game-ready asset and export it for an engine",
        (
            "asset",
            "What to make and for which engine, e.g. \"a wooden crate for Unity\"",
        ),
        "Build this in Blender as a game-ready asset: {arg}\n\n1. scene to see what exists. Block out the shape with object create and mesh_edit (or mesh_edit op=set_geometry for exact geometry), real-world scale in metres, origin at the bottom centre (object origin=bottom).\n2. look after each step and fix what looks wrong before adding detail.\n3. Materials with material or nodes; uv method=smart before any texture.\n4. For a high-to-low workflow, bake normal and diffuse from the detailed model onto the low-poly one.\n5. object apply for rotation and scale, then measure action=check with profile game and fix every error with mesh_edit.\n6. file action=export with the preset of the target engine, and report the triangle count and file size.",
    ),
    (
        "product_render",
        "Light and render an object like a product shot",
        ("subject", "The object or objects to present"),
        "Make a clean product render of: {arg}\n\n1. scene and look to see the subject. measure bounds if scale matters.\n2. stage with camera=iso (or a better angle), lighting=studio, ground=plane, engine=CYCLES, samples around 128, resolution 1920x1080.\n3. look view=camera shading=rendered to judge framing and light. Adjust with set (light energy, camera lens) or stage again with another angle.\n4. Improve materials if they look flat (material, or assets for Poly Haven textures and an HDRI).\n5. render to a file and describe what the image shows.",
    ),
    (
        "print_ready",
        "Make a mesh watertight and export it for 3D printing",
        (
            "object",
            "The object to prepare, and its intended size if known",
        ),
        "Prepare this for 3D printing: {arg}\n\n1. measure action=check with profile print. Read every error.\n2. Fix in this order with mesh_edit: merge, delete_loose, degenerate, fill_holes, normals. If it is still not watertight, remesh with a voxel size small enough to keep the detail.\n3. Apply modifiers and transforms (modifier apply, object apply).\n4. measure action=check again until it reports watertight with zero errors, and confirm the size in millimetres is what is wanted.\n5. file action=export with the print preset (STL in millimetres) and report volume and dimensions.",
    ),
    (
        "review_scene",
        "Inspect the open scene and report problems",
        ("focus", "Optional: what to pay attention to"),
        "Review the current Blender scene and report what should be fixed. Focus: {arg}\n\nUse scene for the inventory, look (angles, then camera if there is one) to see it, measure action=check for mesh problems, measure overlaps for interpenetrating parts, and material list for unused or default materials. Do not change anything. Finish with a short list of concrete problems ordered by importance, each with the tool call that would fix it.",
    ),
];

const RESOURCES: &[(&str, &str, &str)] = &[
    (
        "blender://scene",
        "scene",
        "Overview of the current scene: settings, collections and objects",
    ),
    (
        "blender://file",
        "file",
        "The open .blend file: path, unsaved changes, statistics",
    ),
    (
        "blender://instances",
        "instances",
        "Running Blender instances this server can reach",
    ),
];

#[tool_handler(router = self.tool_router)]
impl ServerHandler for BlenderServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_prompts()
                .enable_resources()
                .build(),
        )
        .with_server_info(Implementation::new(
            "rust-blender-mcp",
            env!("CARGO_PKG_VERSION"),
        ))
        .with_instructions(INSTRUCTIONS)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        mut context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let cancelled = context.ct.clone();
        let turn = context.extensions.remove::<Arc<crate::order::Turn>>();
        let call = ToolCallContext::new(self, request, context);
        tokio::select! {
            biased;
            _ = cancelled.cancelled() => Ok(error_result("Request cancelled.").into()),
            reply = crate::order::in_turn(turn, self.tool_router.call(call)) => reply,
        }
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, McpError> {
        let prompts = PROMPTS
            .iter()
            .map(|(name, description, (arg, arg_desc), _)| {
                Prompt::new(
                    *name,
                    Some(*description),
                    Some(vec![
                        PromptArgument::new(*arg)
                            .with_description(*arg_desc)
                            .with_required(*name != "review_scene"),
                    ]),
                )
            })
            .collect();
        Ok(ListPromptsResult {
            prompts,
            ..Default::default()
        })
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::GetPromptResponse, McpError> {
        let Some((_, description, (arg, _), text)) =
            PROMPTS.iter().find(|(name, ..)| *name == request.name)
        else {
            return Err(McpError::invalid_params(
                format!("unknown prompt '{}'", request.name),
                None,
            ));
        };
        let value = request
            .arguments
            .as_ref()
            .and_then(|a| a.get(*arg))
            .and_then(|v| v.as_str())
            .filter(|v| !v.trim().is_empty())
            .unwrap_or("(not specified)");
        Ok(GetPromptResult::new(vec![PromptMessage::new_text(
            Role::User,
            text.replace("{arg}", value),
        )])
        .with_description(*description)
        .into())
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let resources = RESOURCES
            .iter()
            .map(|(uri, name, description)| {
                Resource::new(*uri, *name)
                    .with_description(*description)
                    .with_mime_type("text/plain")
            })
            .collect();
        Ok(ListResourcesResult {
            resources,
            ..Default::default()
        })
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::ReadResourceResponse, McpError> {
        let text = match request.uri.as_str() {
            "blender://instances" => {
                let found = discover();
                if found.is_empty() {
                    "No Blender instances are running.".to_string()
                } else {
                    found
                        .iter()
                        .map(|i| {
                            instance_line(
                                i.pid,
                                &i.blender_version,
                                &i.bridge_version,
                                i.headless,
                                &i.capabilities,
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            }
            uri @ ("blender://scene" | "blender://file") => {
                let op = if uri == "blender://scene" {
                    Op::Scene(SceneArgs::default())
                } else {
                    Op::File(FileArgs::default())
                };
                match self.call(op).await {
                    Ok(reply) => reply.text,
                    Err(_) => {
                        return Err(McpError::internal_error(
                            "no Blender instance is reachable; open Blender or use the session tool",
                            None,
                        ));
                    }
                }
            }
            other => {
                return Err(McpError::resource_not_found(
                    format!("unknown resource '{other}'"),
                    None,
                ));
            }
        };
        Ok(ReadResourceResult::new(vec![ResourceContents::text(text, request.uri)]).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_data_becomes_structured_content() {
        let result = reply_to_result(Reply {
            text: "1 ray(s): 1 hit, 0 missed.".into(),
            data: Some(json!({"hits": 1})),
            ..Default::default()
        });
        assert_eq!(result.structured_content, Some(json!({"hits": 1})));
        assert_eq!(result.content.len(), 1);
        assert!(
            reply_to_result(Reply::text("plain"))
                .structured_content
                .is_none()
        );
    }

    #[test]
    fn errors_carry_their_code_next_to_the_text() {
        let e = error_with(ErrorCode::RevisionConflict, "revision conflict: expected 1");
        assert_eq!(e.is_error, Some(true));
        assert_eq!(
            e.structured_content,
            Some(
                json!({"error": {"code": "REVISION_CONFLICT", "message": "revision conflict: expected 1"}})
            )
        );
        let code = |r: CallToolResult| r.structured_content.unwrap()["error"]["code"].clone();
        assert_eq!(code(error_result("Denied: read-only")), "DENIED");
        assert_eq!(code(error_result("unknown job 'x'")), "NOT_FOUND");
        assert_eq!(code(error_result("file not found: a.blend")), "NOT_FOUND");
        assert_eq!(
            code(error_result("cancel needs job_id")),
            "INVALID_ARGUMENT"
        );
        assert_eq!(code(read_only_denied()), "DENIED");
        // A failure from Blender keeps its kind prefix and its own code.
        let f = bmcp_proto::Failure::new(FailKind::Invalid, "cannot create /x: denied")
            .with_code(ErrorCode::IoError);
        assert_eq!(
            failure_text(&f),
            "Invalid arguments: cannot create /x: denied"
        );
        assert_eq!(f.error_code(), ErrorCode::IoError);
    }

    #[test]
    fn written_files_follow_the_action_that_wrote_them() {
        let export = json!({"path": "/o/a.glb", "format": "glb", "sha256": "ab"});
        assert_eq!(
            written_files(&Writes::File(FileAction::Export), &export),
            vec![("export", "/o/a.glb".to_string(), Some("ab".to_string()))]
        );
        // Reading the file's path is not writing it; a queued save is
        // recorded by its job.
        let info = json!({"path": "/o/scene.blend", "unsaved_changes": false});
        assert!(written_files(&Writes::File(FileAction::Info), &info).is_empty());
        let queued = json!({"path": "/o/c.blend", "deferred": "save-1"});
        assert!(written_files(&Writes::File(FileAction::SaveCopy), &queued).is_empty());
        let opened = json!({"recovery_copy": {"path": "/r/x.blend"}});
        assert_eq!(
            written_files(&Writes::File(FileAction::Open), &opened)[0].0,
            "recovery"
        );
        let render = json!({"output": {"path": "/o/r.png", "size_bytes": 3}});
        assert_eq!(written_files(&Writes::Render, &render)[0].1, "/o/r.png");
        assert!(written_files(&Writes::Bake, &json!({"output": null})).is_empty());
        // In a batch, each step by its own arguments.
        let op = Op::Batch(
            serde_json::from_value(json!({"steps": [
                {"op": "file", "args": {"action": "info"}},
                {"op": "export", "args": {"path": "/o/b.fbx"}},
                {"op": "object", "args": {"action": "create", "kind": "cube"}}]}))
            .unwrap(),
        );
        let writes = writes_of(&op).unwrap();
        let data = json!({"results": [
            {"index": 0, "ok": true, "op": "file", "data": {"path": "/o/scene.blend"}},
            {"index": 1, "ok": true, "op": "export", "data": {"path": "/o/b.fbx", "sha256": "cd"}},
            {"index": 2, "ok": true, "op": "object", "data": null}]});
        assert_eq!(
            written_files(&writes, &data),
            vec![("export", "/o/b.fbx".to_string(), Some("cd".to_string()))]
        );
        assert!(writes_of(&Op::Ping).is_none());
    }

    #[test]
    fn only_calls_with_a_request_id_are_keyed() {
        let mut g = Guard::default();
        assert!(keyed(&g, &json!({"a": 1})).is_none());
        g.request_id = Some("r".into());
        assert_eq!(keyed(&g, &json!({"a": 1})), Some(json!({"a": 1})));
    }
}
