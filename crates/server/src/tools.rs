//! MCP tool surface. Each tool forwards a typed operation to the bridge and
//! shapes the reply for the model.

use crate::assets::{self, AssetKind};
use crate::client::{CallError, Progress};
use crate::jobs::RenderJobs;
use crate::sessions::{Sessions, discover};
use base64::Engine;
use bmcp_proto::{
    AnimateArgs, AssetArgs, BakeArgs, CheckArgs, DocsArgs, ExecArgs, ExportArgs, FailKind,
    FileAction, FileArgs, ImportArgs, InspectArgs, LookArgs, MaterialArgs, MeasureArgs,
    MeshEditArgs, MeshGetArgs, MeshSetArgs, ModifierArgs, NodesArgs, ObjectArgs, Op, RenderAction,
    RenderArgs, Reply, SceneArgs, SetArgs, StageArgs, UndoArgs, UvArgs,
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
use std::io::Cursor;
use std::sync::Arc;

const INSTRUCTIONS: &str = include_str!("instructions.md");

#[derive(Clone)]
pub struct BlenderServer {
    sessions: Arc<Sessions>,
    jobs: Arc<RenderJobs>,
    tool_router: ToolRouter<Self>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SessionAction {
    /// Show running Blender instances and which one is active.
    List,
    /// Make the instance with the given pid the active one.
    Use,
    /// Start a new Blender and make it active.
    Launch,
    /// Shut down a headless instance started by this server.
    Close,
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

fn error_result(text: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(text.into())])
}

pub fn reply_to_result(reply: Reply) -> CallToolResult {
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
    CallToolResult::success(content)
}

impl BlenderServer {
    pub fn new(sessions: Arc<Sessions>) -> Self {
        Self {
            sessions,
            jobs: RenderJobs::new(),
            tool_router: Self::tool_router(),
        }
    }

    /// Runs one operation on the active instance. The error is the tool
    /// result to hand back as it is.
    #[allow(clippy::result_large_err)]
    pub async fn call(&self, op: Op) -> Result<Reply, CallToolResult> {
        self.call_with(op, None).await
    }

    /// Like call, forwarding progress events from Blender to the sender.
    #[allow(clippy::result_large_err)]
    pub async fn call_with(
        &self,
        op: Op,
        progress: Option<Progress>,
    ) -> Result<Reply, CallToolResult> {
        let client = self.sessions.client().await.map_err(|e| {
            error_result(format!(
                "{e:#}\nOpen Blender with the rust-blender-mcp extension enabled, or call the session tool with action=launch."
            ))
        })?;
        match client.call(op, progress).await {
            Ok(reply) => Ok(reply),
            Err(CallError::Failed(f)) => Err(error_result(match f.kind {
                FailKind::Python => f.message,
                FailKind::Denied => format!("Denied: {}", f.message),
                FailKind::Invalid => format!("Invalid arguments: {}", f.message),
                FailKind::Cancelled => format!("Cancelled: {}", f.message),
                FailKind::Internal => format!("Internal error: {}", f.message),
            })),
            Err(CallError::Transport(msg)) => Err(error_result(format!(
                "Lost the connection to Blender: {msg}. Call again to reconnect."
            ))),
        }
    }

    /// Runs an operation whose image blobs become one compressed picture:
    /// a labelled contact sheet for several tiles, a plain preview for one.
    async fn run_visual(
        &self,
        op: Op,
        max_side: u32,
        progress: Option<Progress>,
    ) -> Result<CallToolResult, McpError> {
        let reply = match self.call_with(op, progress).await {
            Ok(r) => r,
            Err(e) => return Ok(e),
        };
        let mut content = vec![ContentBlock::text(reply.text)];
        let mut data = reply.data;
        let tiles: Vec<(String, Vec<u8>)> =
            reply.blobs.into_iter().map(|b| (b.name, b.bytes)).collect();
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
        Ok(match self.call(op).await {
            Ok(reply) => reply_to_result(reply),
            Err(e) => e,
        })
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
        description = "Compact scene overview: settings, collections, and one line per object with the columns you pick. Filter by name glob, type, collection or selection. Start here to learn what exists.",
        annotations(read_only_hint = true)
    )]
    async fn scene(
        &self,
        Parameters(args): Parameters<SceneArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Scene(args)).await
    }

    #[tool(
        description = "Everything about one datablock or struct: its properties (those changed from default unless all=true), nested data, custom properties. Works on any type through RNA introspection.",
        annotations(read_only_hint = true)
    )]
    async fn inspect(
        &self,
        Parameters(args): Parameters<InspectArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Inspect(args)).await
    }

    #[tool(
        description = "Blender Python API reference read from the running Blender, so it matches this exact version. Look up an operator, a type or a member for full signatures and enum values, or search by keywords. Use it before guessing at an API.",
        annotations(read_only_hint = true)
    )]
    async fn docs(
        &self,
        Parameters(args): Parameters<DocsArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Docs(args)).await
    }

    #[tool(
        description = "See the scene. Returns one image: several orthographic angles on a labelled sheet (default), the scene camera, the user's viewport, the camera across frames, or image datablocks and files (textures, bakes). Use it after changes to verify shape, placement and materials.",
        annotations(read_only_hint = true)
    )]
    async fn look(
        &self,
        Parameters(args): Parameters<LookArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run_visual(Op::Look(args), 2048, None).await
    }

    #[tool(
        description = "Final render with the scene's engine (or an override): blocking still/animation (action=run, default), or non-blocking background worker from a checkpoint snapshot (action=start -> status -> image with optional normalized crop, or cancel). For quick checks use look."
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
                    return Ok(error_result("Denied: the server is in read-only mode."));
                }
                let ckpt = std::env::temp_dir().join(format!(
                    "bmcp_ckpt_{}_{}.blend",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or(0)
                ));
                let ckpt_s = ckpt.to_string_lossy().replace('\\', "/");
                if let Err(e) = self
                    .call(Op::File(FileArgs {
                        action: FileAction::SaveCopy,
                        path: Some(ckpt_s),
                        ..Default::default()
                    }))
                    .await
                {
                    return Ok(e);
                }
                match self
                    .jobs
                    .start(self.sessions.cfg.blender.as_deref(), ckpt, &args)
                {
                    Ok(data) => {
                        let mut res = text_result(format!(
                            "Started background render job {} -> {}. Poll with render(action='status', job_id='{}').",
                            data["job_id"].as_str().unwrap_or(""),
                            data["output"].as_str().unwrap_or(""),
                            data["job_id"].as_str().unwrap_or("")
                        ));
                        res.structured_content = Some(data);
                        Ok(res)
                    }
                    Err(e) => Ok(error_result(format!("{e:#}"))),
                }
            }
            RenderAction::Status => match self.jobs.status(args.job_id.as_deref()) {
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
                match self.jobs.cancel(id) {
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
                let (path, mut data) = match self.jobs.output_for_image(id) {
                    Ok(v) => v,
                    Err(e) => return Ok(error_result(format!("{e:#}"))),
                };
                let bytes = match std::fs::read(&path) {
                    Ok(b) => b,
                    Err(e) => return Ok(error_result(format!("reading {}: {e}", path.display()))),
                };
                let crop = args.crop;
                let encoded = tokio::task::spawn_blocking(move || {
                    crate::images::crop_preview(&bytes, crop, max_side.max(1))
                })
                .await
                .map_err(|e| McpError::internal_error(e.to_string(), None))?;
                match encoded {
                    Ok((jpeg, full, prev)) => {
                        if let Some(obj) = data.as_object_mut() {
                            obj.insert("full_size".into(), json!(full));
                            obj.insert("preview_size".into(), json!(prev));
                            if let Some(c) = crop {
                                obj.insert("crop".into(), json!(c));
                            }
                        }
                        let mut res = CallToolResult::success(vec![
                            ContentBlock::text(format!(
                                "Render job {id}: {} ({}x{}, preview {}x{}).",
                                path.display(),
                                full[0],
                                full[1],
                                prev[0],
                                prev[1]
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
                self.run_visual(Op::Render(args), max_side, progress).await
            }
        }
    }

    #[tool(
        description = "Read mesh geometry in bulk: counts and bounds, and on request vertex positions, faces, edges, normals or UVs, paged. Can read with modifiers applied and in world space.",
        annotations(read_only_hint = true)
    )]
    async fn mesh_get(
        &self,
        Parameters(args): Parameters<MeshGetArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::MeshGet(args)).await
    }

    #[tool(
        description = "Create a mesh object, or replace the geometry of an existing one, from vertex and face arrays in a single call. Fast for any size. One undo step."
    )]
    async fn mesh_set(
        &self,
        Parameters(args): Parameters<MeshSetArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::MeshSet(args)).await
    }

    #[tool(
        description = "Validate meshes and report concrete problems with counts: non-manifold and boundary edges, flipped normals, zero-area faces, duplicate and loose vertices, n-gons, missing UVs, unapplied scale, triangle budget, watertightness and volume. Pick the profile for the destination: general, game or print. Run it before exporting.",
        annotations(read_only_hint = true)
    )]
    async fn check(
        &self,
        Parameters(args): Parameters<CheckArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Check(args)).await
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
        description = "Export to glTF/GLB, FBX, OBJ, STL, PLY, USD or Alembic. Presets set axes, scale and options for the destination: unity, unreal, godot, web, print. Exports the given objects, else the selection, else the scene; the selection is left as it was."
    )]
    async fn export(
        &self,
        Parameters(args): Parameters<ExportArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Export(args)).await
    }

    #[tool(
        description = "Import a 3D file (glTF/GLB, FBX, OBJ, STL, PLY, USD, Alembic, SVG) or append the objects of a .blend. Reports what was added. One undo step."
    )]
    async fn import(
        &self,
        Parameters(args): Parameters<ImportArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Import(args)).await
    }

    #[tool(
        description = "The .blend file: info, open, save, save_as, save_copy (a checkpoint that leaves the working file alone), new. Opening or starting a new file refuses to drop unsaved changes unless told to."
    )]
    async fn file(
        &self,
        Parameters(args): Parameters<FileArgs>,
    ) -> Result<CallToolResult, McpError> {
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
                    AssetKind::Model => Op::Import(ImportArgs {
                        path: path_of("model").unwrap_or_default(),
                        options: Default::default(),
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
        description = "Objects without a script: create primitives, lights, cameras, empties, text and curves; transform; duplicate; delete; parent; join; apply transforms; move the origin; move to a collection; select; show or hide; rename; convert to mesh; drop onto the surface below. Takes names or globs. One undo step."
    )]
    async fn object(
        &self,
        Parameters(args): Parameters<ObjectArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Object(args)).await
    }

    #[tool(
        description = "Set properties of any datablock or struct by name: the write side of inspect. Works for objects, modifiers, materials, lights, cameras, render and scene settings, custom properties. Wrong names or values come back with the valid ones."
    )]
    async fn set(&self, Parameters(args): Parameters<SetArgs>) -> Result<CallToolResult, McpError> {
        self.run(Op::Set(args)).await
    }

    #[tool(
        description = "The modifier stack of one or more objects: add a modifier with its properties, change it, apply it into the mesh, remove it, or reorder it."
    )]
    async fn modifier(
        &self,
        Parameters(args): Parameters<ModifierArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Modifier(args)).await
    }

    #[tool(
        description = "Principled materials from plain values: colour, metallic, roughness, emission, alpha, transmission, and image textures per channel (wired with correct colour spaces and normal map). set creates or updates and can assign to objects; assign and list do the rest. For anything more elaborate use nodes."
    )]
    async fn material(
        &self,
        Parameters(args): Parameters<MaterialArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Material(args)).await
    }

    #[tool(
        description = "Process meshes in one call: merge by distance, recalculate or flip normals, triangulate, tris to quads, decimate to a ratio or triangle count, subdivide, voxel remesh, fill holes, delete loose geometry, remove degenerates, limited dissolve, shade smooth/flat/auto, convex hull, boolean with another object, symmetrize. Reports counts before and after. The fixes for what check reports."
    )]
    async fn mesh_edit(
        &self,
        Parameters(args): Parameters<MeshEditArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::MeshEdit(args)).await
    }

    #[tool(
        description = "Unwrap UVs: smart project, seam-based unwrap, cube, cylinder, sphere, lightmap pack, or repack existing islands. Can write to a named UV layer. Needed before textures and baking."
    )]
    async fn uv(&self, Parameters(args): Parameters<UvArgs>) -> Result<CallToolResult, McpError> {
        self.run(Op::Uv(args)).await
    }

    #[tool(
        description = "Bake textures with Cycles: normal, ambient occlusion, diffuse, roughness, emission, combined and more, from high-poly objects onto a low-poly one or from an object's own shading. Creates the image, bakes, optionally saves it and wires it into the material. Returns a preview."
    )]
    async fn bake(
        &self,
        Parameters(args): Parameters<BakeArgs>,
    ) -> Result<CallToolResult, McpError> {
        let max_side = args.preview_size.unwrap_or(768);
        self.run_visual(Op::Bake(args), max_side, None).await
    }

    #[tool(
        description = "Keyframe animation: insert keyframes on any property (with values and interpolation), read the channels and keys of a datablock, clear them, and set the scene's frame range, frame rate and current frame. Check the motion with look view=frames."
    )]
    async fn animate(
        &self,
        Parameters(args): Parameters<AnimateArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Animate(args)).await
    }

    #[tool(
        description = "Set up a scene for a good render in one call: a camera that frames the targets, studio or sun lighting sized to them, a world colour, a ground plane or shadow catcher, and engine, samples and resolution. Everything it makes is named Stage_* and replaced when called again."
    )]
    async fn stage(
        &self,
        Parameters(args): Parameters<StageArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Stage(args)).await
    }

    #[tool(
        description = "Spatial facts in world space with modifiers applied: bounding boxes, distance and closest points between two objects, a ray cast, and which objects intersect. Use it to place things precisely and to find floating or interpenetrating parts.",
        annotations(read_only_hint = true)
    )]
    async fn measure(
        &self,
        Parameters(args): Parameters<MeasureArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.run(Op::Measure(args)).await
    }

    #[tool(
        description = "Manage Blender instances: list them, pick the active one, launch a new one (windowed or headless), or close a headless one."
    )]
    async fn session(
        &self,
        Parameters(args): Parameters<SessionArgs>,
    ) -> Result<CallToolResult, McpError> {
        let describe = |c: &crate::client::Client| {
            format!(
                "pid {} | Blender {} | {}",
                c.info.pid,
                c.ack.blender_version,
                if c.ack.headless {
                    "headless"
                } else {
                    "interactive"
                }
            )
        };
        Ok(match args.action {
            SessionAction::List => {
                let active = self.sessions.active_pid().await;
                let found = discover();
                if found.is_empty() {
                    text_result("No Blender instances are running. Use action=launch to start one.")
                } else {
                    let lines: Vec<String> = found
                        .iter()
                        .map(|i| {
                            format!(
                                "{} pid {} | Blender {} | {}",
                                if active == Some(i.pid) { "*" } else { " " },
                                i.pid,
                                i.blender_version,
                                if i.headless {
                                    "headless"
                                } else {
                                    "interactive"
                                }
                            )
                        })
                        .collect();
                    text_result(format!("{}\n(* = active)", lines.join("\n")))
                }
            }
            SessionAction::Use => match args.pid {
                None => error_result("pid is required for action=use"),
                Some(pid) => match self.sessions.select(pid).await {
                    Ok(c) => text_result(format!("Active: {}", describe(&c))),
                    Err(e) => error_result(format!("{e:#}")),
                },
            },
            SessionAction::Launch => match self
                .sessions
                .launch(args.headless, args.file.as_deref())
                .await
            {
                Ok(c) => text_result(format!("Launched and active: {}", describe(&c))),
                Err(e) => error_result(format!("{e:#}")),
            },
            SessionAction::Close => match self.sessions.close(args.pid).await {
                Ok(pid) => text_result(format!("Closed pid {pid}")),
                Err(e) => error_result(format!("{e:#}")),
            },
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
        "Build this in Blender as a game-ready asset: {arg}\n\n1. scene to see what exists. Block out the shape with object create and mesh_edit (or mesh_set for exact geometry), real-world scale in metres, origin at the bottom centre (object origin=bottom).\n2. look after each step and fix what looks wrong before adding detail.\n3. Materials with material or nodes; uv method=smart before any texture.\n4. For a high-to-low workflow, bake normal and diffuse from the detailed model onto the low-poly one.\n5. object apply for rotation and scale, then check with profile game and fix every error with mesh_edit.\n6. export with the preset of the target engine, and report the triangle count and file size.",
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
        "Prepare this for 3D printing: {arg}\n\n1. check with profile print. Read every error.\n2. Fix in this order with mesh_edit: merge, delete_loose, degenerate, fill_holes, normals. If it is still not watertight, remesh with a voxel size small enough to keep the detail.\n3. Apply modifiers and transforms (modifier apply, object apply).\n4. check again until it reports watertight with zero errors, and confirm the size in millimetres is what is wanted.\n5. export with the print preset (STL in millimetres) and report volume and dimensions.",
    ),
    (
        "review_scene",
        "Inspect the open scene and report problems",
        ("focus", "Optional: what to pay attention to"),
        "Review the current Blender scene and report what should be fixed. Focus: {arg}\n\nUse scene for the inventory, look (angles, then camera if there is one) to see it, check for mesh problems, measure overlaps for interpenetrating parts, and material list for unused or default materials. Do not change anything. Finish with a short list of concrete problems ordered by importance, each with the tool call that would fix it.",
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
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let cancelled = context.ct.clone();
        let call = ToolCallContext::new(self, request, context);
        tokio::select! {
            biased;
            _ = cancelled.cancelled() => Ok(error_result("Request cancelled.").into()),
            reply = self.tool_router.call(call) => reply,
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
                            format!(
                                "pid {} | Blender {} | {}",
                                i.pid,
                                i.blender_version,
                                if i.headless {
                                    "headless"
                                } else {
                                    "interactive"
                                }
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
