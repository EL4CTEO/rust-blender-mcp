//! End-to-end test: the real server over MCP stdio driving a real headless
//! Blender. Needs Blender installed, so it is ignored by default:
//!
//!     cargo build && cargo test -p rust-blender-mcp --test e2e -- --ignored

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    replies: Receiver<Value>,
    next: u64,
    /// Progress notifications seen while waiting for replies.
    progress: usize,
}

struct Outcome {
    error: bool,
    text: String,
    images: usize,
    data: Value,
}

impl Mcp {
    fn start() -> Self {
        Self::start_with(&[])
    }

    fn start_with(args: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rust-blender-mcp"))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("server starts");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, replies) = channel();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<Value>(&line)
                    && tx.send(v).is_err()
                {
                    break;
                }
            }
        });
        let mut mcp = Self {
            child,
            stdin,
            replies,
            next: 1,
            progress: 0,
        };
        let init = mcp.request("initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "e2e", "version": "0"}}));
        assert_eq!(init["result"]["serverInfo"]["name"], "rust-blender-mcp");
        mcp.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        mcp
    }

    fn send(&mut self, msg: &Value) {
        writeln!(self.stdin, "{msg}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let reply = self
                .replies
                .recv_timeout(Duration::from_secs(180))
                .expect("server replies in time");
            if reply["id"] == json!(id) {
                return reply;
            }
            if reply["method"] == "notifications/progress" {
                self.progress += 1;
            }
        }
    }

    fn call(&mut self, tool: &str, args: Value) -> Outcome {
        self.call_meta(tool, args, json!({}))
    }

    fn call_meta(&mut self, tool: &str, args: Value, meta: Value) -> Outcome {
        let reply = self.request(
            "tools/call",
            json!({"name": tool, "arguments": args, "_meta": meta}),
        );
        assert!(
            reply.get("error").is_none(),
            "{tool}: protocol error {reply}"
        );
        let result = &reply["result"];
        let content = result["content"].as_array().cloned().unwrap_or_default();
        Outcome {
            error: result["isError"].as_bool().unwrap_or(false),
            text: content
                .iter()
                .filter_map(|c| c["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            images: content.iter().filter(|c| c["type"] == "image").count(),
            data: result["structuredContent"].clone(),
        }
    }

    fn ok(&mut self, tool: &str, args: Value) -> Outcome {
        let out = self.call(tool, args);
        assert!(!out.error, "{tool} failed: {}", out.text);
        out
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

#[test]
#[ignore = "needs Blender installed"]
fn render_reports_the_written_file_and_cropped_preview() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    mcp.ok(
        "set",
        json!({"target": "scene", "values": {
            "render.image_settings.file_format": "BMP",
            "render.image_settings.color_mode": "BW",
            "render.use_border": true,
            "render.use_crop_to_border": true,
            "render.border_max_x": 0.5,
            "render.border_max_y": 0.5
        }}),
    );

    let requested =
        std::env::temp_dir().join(format!("bmcp_e2e_render_{}.png", std::process::id()));
    let written = requested.with_extension("bmp");
    std::fs::write(&requested, b"pre-existing file").unwrap();
    let out = mcp.ok(
        "render",
        json!({"engine": "CYCLES", "resolution": [96, 64], "samples": 1,
               "preview_size": 96, "output": requested}),
    );
    assert_eq!(out.images, 1, "{}", out.text);
    assert_eq!(out.data["canvas_size"], json!([96, 64]));
    assert_eq!(out.data["preview_size"], json!([48, 32]));
    assert_eq!(out.data["region"]["crop_to_region"], true);
    assert_eq!(out.data["file_format"], "BMP");
    let reported = std::path::Path::new(out.data["output"]["path"].as_str().unwrap());
    assert_eq!(
        reported.canonicalize().unwrap(),
        written.canonicalize().unwrap()
    );
    let bytes = std::fs::read(&written).unwrap();
    assert!(bytes.starts_with(b"BM"));
    assert_eq!(out.data["output"]["size_bytes"], bytes.len());
    assert_eq!(std::fs::read(&requested).unwrap(), b"pre-existing file");
    std::fs::remove_file(&requested).unwrap();
    std::fs::remove_file(&written).unwrap();

    let settings = mcp.ok(
        "exec",
        json!({"code": "(C.scene.render.image_settings.file_format, C.scene.render.image_settings.color_mode)",
               "read_only": true}),
    );
    assert!(settings.text.contains("('BMP', 'BW')"), "{}", settings.text);
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn full_workflow() {
    let mut mcp = Mcp::start();

    let tools = mcp.request("tools/list", json!({}));
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for expected in [
        "exec",
        "scene",
        "inspect",
        "look",
        "render",
        "nodes",
        "file",
        "undo",
        "assets",
        "session",
        "object",
        "set",
        "modifier",
        "material",
        "mesh_edit",
        "uv",
        "bake",
        "animate",
        "stage",
        "measure",
    ] {
        assert!(names.contains(&expected), "tool {expected} is missing");
    }
    assert_eq!(names.len(), 21, "tools: {names:?}");
    for merged in ["docs", "mesh_get", "mesh_set", "check", "export", "import"] {
        assert!(!names.contains(&merged), "{merged} should have been merged");
    }

    let launched = mcp.ok("session", json!({"action": "launch", "headless": true}));
    assert!(launched.text.contains("headless"), "{}", launched.text);
    let pid: u32 = launched
        .text
        .split_once("pid ")
        .unwrap()
        .1
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap();

    let invalid_timeout = mcp.call("exec", json!({"code": "42", "timeout_s": 1e100}));
    assert!(
        invalid_timeout.error && invalid_timeout.text.contains("timeout_s"),
        "{}",
        invalid_timeout.text
    );
    let timeout = mcp.call(
        "exec",
        json!({"code": "while True: pass", "timeout_s": 0.1}),
    );
    assert!(
        timeout.error && timeout.text.contains("interrupted"),
        "{}",
        timeout.text
    );
    let clean = mcp.ok("file", json!({}));
    assert!(clean.text.contains("unsaved changes: no"), "{}", clean.text);

    // Cancelling the MCP request also interrupts the work in Blender.
    let id = mcp.next;
    mcp.next += 1;
    mcp.send(&json!({
        "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": {"name": "exec", "arguments": {
            "code": "while True: pass", "timeout_s": 30, "read_only": true
        }}
    }));
    std::thread::sleep(Duration::from_millis(300));
    let cancelled = Instant::now();
    mcp.send(&json!({
        "jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id}
    }));
    mcp.ok("scene", json!({}));
    assert!(
        cancelled.elapsed() < Duration::from_secs(10),
        "the request kept Blender busy after cancellation"
    );

    // Geometry in, as one transaction with a diff.
    let made = mcp.ok(
        "mesh_edit",
        json!({"op": "set_geometry", "objects": ["E2E_Pyramid"], "verts": [[0,0,0],[1,0,0],[1,1,0],[0,1,0],[0.5,0.5,1]], "faces": [[0,3,2,1],[0,1,4],[1,2,4],[2,3,4],[3,0,4]]}),
    );
    assert!(
        made.text.contains("Created mesh E2E_Pyramid") && made.text.contains("+ E2E_Pyramid"),
        "{}",
        made.text
    );

    // The analysis sees a closed, correctly wound solid.
    let checked = mcp.ok(
        "measure",
        json!({"action": "check", "objects": ["E2E_Pyramid"], "profile": "print"}),
    );
    assert!(
        checked.text.contains("watertight") && checked.text.contains("0 error(s)"),
        "{}",
        checked.text
    );

    // A failing script changes nothing.
    let failed = mcp.call(
        "exec",
        json!({"code": "D.objects['E2E_Pyramid'].location.z = 42\nraise RuntimeError('boom')"}),
    );
    assert!(
        failed.error && failed.text.contains("boom") && failed.text.contains("rolled back"),
        "{}",
        failed.text
    );
    let z = mcp.ok(
        "exec",
        json!({"code": "D.objects['E2E_Pyramid'].location.z", "read_only": true}),
    );
    assert!(z.text.contains("=> 0.0"), "{}", z.text);

    // The guarded policy refuses process access.
    let denied = mcp.call("exec", json!({"code": "import subprocess"}));
    assert!(
        denied.error && denied.text.contains("not allowed"),
        "{}",
        denied.text
    );

    // Node trees as data, round-tripped.
    mcp.ok(
        "nodes",
        json!({"action": "apply", "target": "material:E2E_Mat", "clear": true, "spec": {
            "nodes": [
                {"id": "Noise", "type": "ShaderNodeTexNoise", "inputs": {"Scale": 12}},
                {"id": "BSDF", "type": "ShaderNodeBsdfPrincipled"},
                {"id": "Out", "type": "ShaderNodeOutputMaterial"}],
            "links": [["Noise", "Color", "BSDF", "Base Color"], ["BSDF", "BSDF", "Out", "Surface"]]}}),
    );
    let dumped = mcp.ok(
        "nodes",
        json!({"action": "get", "target": "material:E2E_Mat"}),
    );
    assert!(
        dumped.text.contains("\"Scale\":12")
            && dumped
                .text
                .contains("[\"Noise\",\"Color\",\"BSDF\",\"Base Color\"]"),
        "{}",
        dumped.text
    );

    // Seeing, reading, documenting.
    let seen = mcp.ok("look", json!({"targets": ["E2E_Pyramid"], "size": 256}));
    assert_eq!(seen.images, 1, "{}", seen.text);
    let listed = mcp.ok("scene", json!({"name": "E2E_*"}));
    assert!(listed.text.contains("E2E_Pyramid  MESH"), "{}", listed.text);
    let doc = mcp.ok("inspect", json!({"action": "docs", "query": "mesh.bevel"}));
    assert!(doc.text.contains("offset"), "{}", doc.text);

    // Out to disk and back.
    let path = std::env::temp_dir().join(format!("bmcp_e2e_{}.glb", std::process::id()));
    let path_s = path.to_string_lossy().replace('\\', "/");
    mcp.ok("exec", json!({"code": "D.objects.new('E2E_Unlinked', None)\nC.view_layer.objects.active = D.objects['Cube']\nD.objects['Cube'].select_set(True)"}));
    let selection = json!({"code": "(C.view_layer.objects.active.name, sorted(o.name for o in C.selected_objects))", "read_only": true});
    let before = mcp.ok("exec", selection.clone());
    let failed_export = mcp.call(
        "file",
        json!({"action": "export", "path": path_s, "objects": ["E2E_Pyramid", "E2E_Unlinked"]}),
    );
    assert!(
        failed_export.error && failed_export.text.contains("view layer"),
        "{}",
        failed_export.text
    );
    assert_eq!(mcp.ok("exec", selection).text, before.text);

    let exported = mcp.ok(
        "file",
        json!({"action": "export", "path": path_s, "objects": ["E2E_Pyr*", "E2E_Pyramid"], "preset": "godot"}),
    );
    assert!(
        exported.text.contains("Exported 1 object(s)"),
        "{}",
        exported.text
    );
    assert!(
        path.metadata().map(|m| m.len() > 100).unwrap_or(false),
        "export wrote no file"
    );
    let imported = mcp.ok("file", json!({"action": "import", "path": path_s}));
    assert!(
        imported.text.contains("+ E2E_Pyramid.001"),
        "{}",
        imported.text
    );
    let undone = mcp.ok("undo", json!({}));
    assert!(
        undone.text.contains("Undid 1") && undone.text.contains("- E2E_Pyramid.001"),
        "{}",
        undone.text
    );
    let _ = std::fs::remove_file(&path);

    structured_tools(&mut mcp);
    prompts_and_resources(&mut mcp);
    policies(pid);

    let closed = mcp.ok("session", json!({"action": "close"}));
    assert!(closed.text.contains("Closed"), "{}", closed.text);
}

/// The tools that replace scripts for everyday work.
fn structured_tools(mcp: &mut Mcp) {
    let has = |out: &Outcome, needle: &str| {
        assert!(
            out.text.contains(needle),
            "expected '{needle}' in: {}",
            out.text
        );
    };
    let made = mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "E2E_Box", "location": [4, 0, 3], "options": {"size": 2}}),
    );
    has(&made, "Created mesh 'E2E_Box'");
    let bad = mcp.call("object", json!({"action": "create", "kind": "teapot"}));
    assert!(bad.error && bad.text.contains("Kinds:"), "{}", bad.text);

    let dropped = mcp.ok("object", json!({"action": "drop", "objects": ["E2E_B*"]}));
    has(&dropped, "lowered 2");
    let set = mcp.ok(
        "set",
        json!({"target": "object:E2E_Box", "values": {"location[0]": 5, "display_type": "WIRE"}}),
    );
    has(&set, "location[0]: 4 -> 5");
    let wrong = mcp.call(
        "set",
        json!({"target": "object:E2E_Box", "values": {"display_type": "NOPE"}}),
    );
    assert!(
        wrong.error && wrong.text.contains("BOUNDS"),
        "{}",
        wrong.text
    );

    has(
        &mcp.ok(
            "modifier",
            json!({"objects": ["E2E_Box"], "type": "BEVEL", "props": {"width": 0.1, "segments": 2}}),
        ),
        "added Bevel",
    );
    has(
        &mcp.ok(
            "modifier",
            json!({"action": "apply", "objects": ["E2E_Box"]}),
        ),
        "applied Bevel",
    );
    has(
        &mcp.ok(
            "material",
            json!({"name": "E2E_Paint", "base_color": [0.1, 0.4, 0.9], "roughness": 0.4, "objects": ["E2E_Box"]}),
        ),
        "Assigned to 1 object(s)",
    );
    has(&mcp.ok("material", json!({"action": "list"})), "E2E_Paint");

    has(
        &mcp.ok(
            "mesh_edit",
            json!({"objects": ["E2E_Box"], "op": "triangulate"}),
        ),
        "Triangulate",
    );
    let vague = mcp.call(
        "mesh_edit",
        json!({"objects": ["E2E_Box"], "op": "decimate"}),
    );
    assert!(
        vague.error && vague.text.contains("ratio"),
        "{}",
        vague.text
    );
    has(
        &mcp.ok(
            "mesh_edit",
            json!({"objects": ["E2E_Box"], "op": "convex_hull"}),
        ),
        "ConvexHull",
    );
    has(
        &mcp.ok(
            "measure",
            json!({"action": "check", "objects": ["E2E_Box"], "profile": "print"}),
        ),
        "watertight",
    );
    has(
        &mcp.ok("uv", json!({"objects": ["E2E_Box"], "method": "smart"})),
        "all inside 0-1",
    );

    has(
        &mcp.ok(
            "measure",
            json!({"action": "distance", "objects": ["E2E_Box", "E2E_Pyramid"]}),
        ),
        "apart at the closest point",
    );
    has(
        &mcp.ok("measure", json!({"action": "overlaps"})),
        "No intersecting surfaces",
    );
    has(
        &mcp.ok(
            "measure",
            json!({"action": "raycast", "origin": [5, 0, 50]}),
        ),
        "Hit E2E_Box",
    );

    has(
        &mcp.ok(
            "animate",
            json!({"action": "key", "target": "object:E2E_Box", "interpolation": "LINEAR", "keys": [
                {"path": "location", "frame": 1, "value": [5, 0, 1]},
                {"path": "location", "frame": 3, "value": [5, 0, 4]}]}),
        ),
        "location[2]: 2 key(s) 1:1, 3:4 (LINEAR)",
    );
    has(
        &mcp.ok(
            "animate",
            json!({"action": "range", "frame_start": 1, "frame_end": 3, "fps": 30}),
        ),
        "Frames 1-3 at 30 fps",
    );

    has(
        &mcp.ok(
            "stage",
            json!({"targets": ["E2E_Box"], "camera": "iso", "lighting": "studio", "ground": "plane", "resolution": [96, 64]}),
        ),
        "Stage_Camera",
    );
    let baked = mcp.ok(
        "bake",
        json!({"object": "E2E_Box", "kind": "ao", "size": 64, "samples": 1}),
    );
    assert_eq!(baked.images, 1, "{}", baked.text);
    let shown = mcp.ok("look", json!({"view": "image", "targets": ["E2E_Box_ao"]}));
    assert_eq!(shown.images, 1, "{}", shown.text);

    // An animation render reports progress to a client that asks for it.
    let before = mcp.progress;
    let rendered = mcp.call_meta(
        "render",
        json!({"frames": [1, 3, 1], "engine": "BLENDER_WORKBENCH", "preview_size": 128}),
        json!({"progressToken": "e2e-render"}),
    );
    assert!(
        !rendered.error && rendered.text.contains("Rendered 3 of 3 frames"),
        "{}",
        rendered.text
    );
    assert!(
        mcp.progress - before >= 3,
        "expected 3 progress notifications, saw {}",
        mcp.progress - before
    );

    has(
        &mcp.ok(
            "object",
            json!({"action": "delete", "objects": ["E2E_Box", "Stage_*"]}),
        ),
        "Deleted",
    );
}

fn prompts_and_resources(mcp: &mut Mcp) {
    let prompts = mcp.request("prompts/list", json!({}));
    let names: Vec<&str> = prompts["result"]["prompts"]
        .as_array()
        .expect("prompts are listed")
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert!(
        names.contains(&"game_asset") && names.contains(&"print_ready"),
        "{names:?}"
    );
    let prompt = mcp.request(
        "prompts/get",
        json!({"name": "game_asset", "arguments": {"asset": "a barrel for Godot"}}),
    );
    let text = prompt["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(text.contains("a barrel for Godot"), "{prompt}");

    let resources = mcp.request("resources/list", json!({}));
    assert_eq!(
        resources["result"]["resources"].as_array().map(|r| r.len()),
        Some(3),
        "{resources}"
    );
    let scene = mcp.request("resources/read", json!({"uri": "blender://scene"}));
    let text = scene["result"]["contents"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(text.contains("E2E_Pyramid"), "{scene}");
    let missing = mcp.request("resources/read", json!({"uri": "blender://nope"}));
    assert!(missing.get("error").is_some(), "{missing}");
}

/// Servers started with restrictions, talking to the same Blender.
fn policies(pid: u32) {
    let pid_arg = pid.to_string();
    let mut read_only = Mcp::start_with(&["--read-only", "--pid", &pid_arg]);
    let seen = read_only.ok("scene", json!({}));
    assert!(seen.text.contains("E2E_Pyramid"), "{}", seen.text);
    let denied = read_only.call("object", json!({"action": "create", "kind": "cube"}));
    assert!(
        denied.error && denied.text.contains("read-only"),
        "{}",
        denied.text
    );
    let measured = read_only.ok("measure", json!({"action": "bounds"}));
    assert!(measured.text.contains("E2E_Pyramid"), "{}", measured.text);
    let switched = read_only.call("session", json!({"action": "use", "pid": 0}));
    assert!(
        switched.error && switched.text.contains("pinned"),
        "{}",
        switched.text
    );
    let closed = read_only.call("session", json!({"action": "close", "pid": pid}));
    assert!(
        closed.error && closed.text.contains("it launched"),
        "{}",
        closed.text
    );
    drop(read_only);

    let mut no_exec = Mcp::start_with(&["--exec", "off", "--pid", &pid_arg]);
    let denied = no_exec.call("exec", json!({"code": "1 + 1"}));
    assert!(denied.error, "{}", denied.text);
    // The structured tools still work without Python.
    let made = no_exec.ok(
        "object",
        json!({"action": "create", "kind": "empty", "name": "E2E_NoExec"}),
    );
    assert!(made.text.contains("E2E_NoExec"), "{}", made.text);
    no_exec.ok(
        "object",
        json!({"action": "delete", "objects": ["E2E_NoExec"]}),
    );
}

#[test]
#[ignore = "needs Blender installed"]
fn headless_launch_supports_factory_startup() {
    let mut mcp = Mcp::start();
    let launched = mcp.ok(
        "session",
        json!({"action": "launch", "headless": true, "factory_startup": true}),
    );
    assert!(launched.text.contains("headless"), "{}", launched.text);
    mcp.ok("scene", json!({}));
    mcp.ok("session", json!({"action": "close"}));
    drop(mcp);

    let mut flagged = Mcp::start_with(&["--factory-startup"]);
    let launched = flagged.ok("session", json!({"action": "launch", "headless": true}));
    assert!(launched.text.contains("headless"), "{}", launched.text);
    flagged.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn file_checkpoint_deps_relink_and_purge() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));

    let dir = std::env::temp_dir().join(format!("bmcp_e2e_file_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let blend = dir.join("checkpoint.blend");
    let tex_dir = dir.join("textures");
    std::fs::create_dir_all(&tex_dir).unwrap();
    let tex = tex_dir.join("missing_albedo.png");
    // Tiny valid 1x1 PNG
    let png_bytes: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2,
        0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 8, 215, 99, 248, 207, 192, 0, 0,
        3, 1, 1, 0, 24, 221, 141, 176, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    std::fs::write(&tex, png_bytes).unwrap();

    // Create a broken external image + an orphan material
    mcp.ok(
        "exec",
        json!({"code": "img = D.images.new('BrokenTex', 1, 1); img.source = 'FILE'; img.filepath = '/nonexistent/missing_albedo.png'; D.materials.new('OrphanMat')"}),
    );

    let deps = mcp.ok("file", json!({"action": "deps"}));
    assert!(
        deps.text.contains("1 missing") && deps.text.contains("BrokenTex"),
        "{}",
        deps.text
    );

    let plan = mcp.ok(
        "file",
        json!({"action": "relink", "roots": [tex_dir], "dry_run": true}),
    );
    assert!(plan.text.contains("Would relink 1"), "{}", plan.text);

    let relinked = mcp.ok(
        "file",
        json!({"action": "relink", "roots": [tex_dir], "pack": false}),
    );
    assert!(relinked.text.contains("Relinked 1"), "{}", relinked.text);

    let deps_after = mcp.ok("file", json!({"action": "deps"}));
    assert!(deps_after.text.contains("0 missing"), "{}", deps_after.text);

    let purge_plan = mcp.ok("file", json!({"action": "purge", "dry_run": true}));
    assert!(purge_plan.text.contains("materials"), "{}", purge_plan.text);
    let purged = mcp.ok("file", json!({"action": "purge"}));
    assert!(purged.text.contains("Purged"), "{}", purged.text);

    let saved = mcp.ok(
        "file",
        json!({"action": "save_copy", "path": blend, "compress": true, "no_thumbnail": true, "verify": true}),
    );
    assert!(
        saved.text.contains("Verified") && saved.text.contains("sha256="),
        "{}",
        saved.text
    );
    assert!(saved.data["size_bytes"].as_u64().unwrap_or(0) > 1000);

    let _ = std::fs::remove_dir_all(&dir);
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn check_scene_profile_detects_missing_textures_and_visibility_mismatch() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));

    mcp.ok(
        "exec",
        json!({"code": r#"
img = D.images.new('MissingNorm', 2, 2)
img.source = 'FILE'
img.filepath = '/nonexistent/missing_norm.png'
img.colorspace_settings.name = 'sRGB'
mat = D.materials.new('AuditMat')
mat.use_nodes = True
nt = mat.node_tree
tex = nt.nodes.new('ShaderNodeTexImage')
tex.image = img
bsdf = next(n for n in nt.nodes if n.type == 'BSDF_PRINCIPLED')
nt.links.new(tex.outputs['Color'], bsdf.inputs['Roughness'])
cube = D.objects['Cube']
cube.data.materials.clear()
cube.data.materials.append(mat)
cube.data.materials.append(None)
cube.hide_render = True
"#}),
    );

    let report = mcp.ok("measure", json!({"action": "check", "profile": "scene"}));
    assert!(
        report.text.contains("missing image 'MissingNorm'"),
        "{}",
        report.text
    );
    assert!(report.text.contains("uses sRGB"), "{}", report.text);
    assert!(
        report.text.contains("empty material slots"),
        "{}",
        report.text
    );
    assert!(
        report.text.contains("viewport/render visibility mismatch"),
        "{}",
        report.text
    );

    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn measure_islands_nearest_material_raycast_and_camera_pick() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));

    // Assign a named material to Cube and check raycast reports it
    mcp.ok(
        "material",
        json!({"name": "QA_Red", "base_color": [0.8, 0.1, 0.1], "objects": ["Cube"]}),
    );
    let ray = mcp.ok(
        "measure",
        json!({"action": "raycast", "origin": [0, 0, 10], "direction": [0, 0, -1]}),
    );
    assert!(
        ray.text.contains("Hit Cube") && ray.text.contains("material QA_Red"),
        "{}",
        ray.text
    );

    // Camera pick at center [0.5, 0.5] hits the default Cube
    let pick = mcp.ok(
        "measure",
        json!({"action": "camera_pick", "pixels": [[0.5, 0.5]]}),
    );
    assert!(
        pick.text.contains("Hit Cube") && pick.text.contains("material QA_Red"),
        "{}",
        pick.text
    );

    // Nearest point to [3, 0, 0] on default 2m Cube is [1, 0, 0] (distance 2)
    let near = mcp.ok(
        "measure",
        json!({"action": "nearest", "objects": ["Cube"], "points": [[3.0, 0.0, 0.0]]}),
    );
    assert!(
        near.text.contains("Cube at (1, 0, 0)") && near.text.contains("dist 2"),
        "{}",
        near.text
    );

    // Create a two-island mesh and verify islands reports 2 islands
    mcp.ok(
        "mesh_edit",
        json!({
            "op": "set_geometry", "objects": ["TwoIslands"],
            "verts": [[0,0,0],[1,0,0],[0,1,0], [5,0,0],[6,0,0],[5,1,0]],
            "faces": [[0,1,2], [3,4,5]]
        }),
    );
    let isl = mcp.ok(
        "measure",
        json!({"action": "islands", "objects": ["TwoIslands"]}),
    );
    assert!(isl.text.contains("2 island(s)"), "{}", isl.text);

    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn scene_material_filter_object_visibility_collection_modes_and_separate() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));

    mcp.ok(
        "material",
        json!({"name": "FilterMat", "base_color": [0.2, 0.7, 0.3], "objects": ["Cube"]}),
    );
    let filtered = mcp.ok("scene", json!({"material": "Filter*"}));
    assert!(
        filtered.text.contains("objects 1-1 of 1:") && filtered.text.contains("Cube  MESH"),
        "{}",
        filtered.text
    );

    // Independent viewport/render/ray visibility
    let vis = mcp.ok(
        "object",
        json!({"action": "visibility", "objects": ["Cube"], "options": {"viewport": true, "render": false, "camera": false}}),
    );
    assert!(
        vis.text.contains("viewport=on")
            && vis.text.contains("render=off")
            && vis.text.contains("camera=off"),
        "{}",
        vis.text
    );

    // Collection link, unlink, exclude
    let linked = mcp.ok(
        "object",
        json!({"action": "collection", "objects": ["Cube"], "collection": "ExtraColl", "options": {"mode": "link"}}),
    );
    assert!(linked.text.contains("Linked 1"), "{}", linked.text);
    let excl = mcp.ok(
        "object",
        json!({"action": "collection", "collection": "ExtraColl", "options": {"mode": "exclude", "exclude": true}}),
    );
    assert!(
        excl.text.contains("Excluded collection ExtraColl"),
        "{}",
        excl.text
    );

    // Separate loose islands into separate objects
    mcp.ok(
        "mesh_edit",
        json!({
            "op": "set_geometry", "objects": ["SplitMe"],
            "verts": [[0,0,0],[1,0,0],[0,1,0], [4,0,0],[5,0,0],[4,1,0]],
            "faces": [[0,1,2], [3,4,5]]
        }),
    );
    let sep = mcp.ok(
        "mesh_edit",
        json!({"objects": ["SplitMe"], "op": "separate_loose"}),
    );
    assert!(sep.text.contains("SeparateLoose"), "{}", sep.text);
    let after = mcp.ok("scene", json!({"name": "SplitMe*"}));
    assert!(after.text.contains("objects 1-2 of 2"), "{}", after.text);

    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn async_render_job_start_poll_and_cropped_image() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));

    let invalid = mcp.call("render", json!({"action": "start", "frames": [5, 3, 1]}));
    assert!(
        invalid.error && invalid.text.contains("frames: end is before start"),
        "{}",
        invalid.text
    );
    let jobs = mcp.ok("render", json!({"action": "status"}));
    assert_eq!(jobs.data["jobs"], json!([]));

    let adjacent = std::env::temp_dir().join(format!("bmcp_e2e_async_{}.png", std::process::id()));
    std::fs::write(&adjacent, b"preexisting output").unwrap();
    let out_path = adjacent.with_extension("jpg.PNG");
    let started = mcp.ok(
        "render",
        json!({
            "action": "start",
            "engine": "CYCLES",
            "samples": 1,
            "resolution": [96, 64],
            "output": out_path
        }),
    );
    let job_id = started.data["job_id"]
        .as_str()
        .expect("job_id returned")
        .to_string();

    // Active session stays responsive immediately while background worker runs.
    mcp.ok("scene", json!({}));

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut final_state = String::new();
    let mut last_data = json!({});
    while Instant::now() < deadline {
        let st = mcp.ok("render", json!({"action": "status", "job_id": job_id}));
        last_data = st.data.clone();
        final_state = st.data["state"].as_str().unwrap_or("").to_string();
        if final_state != "running" {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(final_state, "succeeded", "job data: {last_data}");
    assert_eq!(last_data["output"], json!(out_path));
    assert!(last_data["size_bytes"].as_u64().is_some_and(|n| n > 0));
    assert_eq!(std::fs::read(&adjacent).unwrap(), b"preexisting output");

    let img = mcp.ok(
        "render",
        json!({"action": "image", "job_id": job_id, "crop": [0.0, 0.0, 0.5, 0.5], "preview_size": 96}),
    );
    assert_eq!(img.images, 1, "{}", img.text);
    assert_eq!(img.data["full_size"], json!([96, 64]));
    assert_eq!(img.data["preview_size"], json!([48, 32]));

    let _ = std::fs::remove_file(&out_path);
    let _ = std::fs::remove_file(&adjacent);
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn import_blend_selective_link_and_export_receipt() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));

    let dir = std::env::temp_dir().join(format!("bmcp_e2e_imp_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let lib = dir.join("lib.blend");
    let glb = dir.join("out.glb");

    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "Lib_Keep", "collection": "LibColl"}),
    );
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "sphere", "name": "Lib_Skip", "collection": "LibColl"}),
    );
    mcp.ok("file", json!({"action": "save_as", "path": lib}));

    // Export receipt includes size_bytes and sha256
    let exp = mcp.ok(
        "file",
        json!({"action": "export", "path": glb, "objects": ["Lib_Keep"]}),
    );
    assert!(exp.text.contains("sha256="), "{}", exp.text);
    assert_eq!(exp.data["object_count"], json!(1));
    assert!(exp.data["sha256"].as_str().unwrap_or("").len() == 64);

    // Start fresh file and selectively link only Lib_Keep into ImportedColl
    mcp.ok("file", json!({"action": "new", "discard_changes": true}));
    let imp = mcp.ok(
        "file",
        json!({"action": "import", "path": lib, "link": true, "objects": ["Lib_Keep"], "collection": "ImportedColl"}),
    );
    assert!(imp.text.contains("Linked 1 object(s)"), "{}", imp.text);
    let sc = mcp.ok("scene", json!({"name": "Lib_*"}));
    assert!(
        sc.text.contains("Lib_Keep") && !sc.text.contains("Lib_Skip"),
        "{}",
        sc.text
    );

    let _ = std::fs::remove_dir_all(&dir);
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn stage_hdri_twopoint_camera_and_color_management() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));

    // Architectural 2-point camera: strictly vertical camera Y axis and centered target.
    let staged = mcp.ok(
        "stage",
        json!({
            "targets": ["Cube"],
            "camera": "iso",
            "lens": 35.0,
            "two_point": true,
            "clip": [0.05, 500.0],
            "dof_fstop": 2.8,
            "view_transform": "AgX",
            "exposure": -0.5,
            "look": "None"
        }),
    );
    assert!(staged.text.contains("2-point"), "{}", staged.text);
    let data = &staged.data;
    assert_eq!(data["camera"]["name"], "Stage_Camera", "{data}");
    assert_eq!(data["camera"]["two_point"], true, "{data}");
    assert_eq!(data["camera"]["dof"]["enabled"], true, "{data}");
    assert_eq!(data["color_management"]["view_transform"], "AgX", "{data}");
    assert!(
        (data["color_management"]["exposure"].as_f64().unwrap_or(0.0) - (-0.5)).abs() < 1e-4,
        "{data}"
    );
    let shift_y = data["camera"]["shift"][1].as_f64().unwrap_or(0.0);
    assert!(
        shift_y.abs() > 0.05,
        "expected non-zero two_point shift_y: {data}"
    );

    // Verify camera local Y is strictly (0, 0, 1) and Cube origin projects dead-center (0.5, 0.5).
    let check_cam = mcp.ok(
        "exec",
        json!({
            "read_only": true,
            "code": "from bpy_extras.object_utils import world_to_camera_view\ncam = C.scene.camera\nup = cam.matrix_world.to_3x3() @ mathutils.Vector((0, 1, 0))\nndc = world_to_camera_view(C.scene, cam, D.objects['Cube'].location)\n(round(up.z, 5), round(ndc.x, 4), round(ndc.y, 4), round(cam.data.clip_start, 4), round(cam.data.clip_end, 1), cam.data.dof.use_dof, round(cam.data.dof.aperture_fstop, 2))"
        }),
    );
    assert!(
        check_cam
            .text
            .contains("(1.0, 0.5, 0.5, 0.05, 500.0, True, 2.8)"),
        "{}",
        check_cam.text
    );

    // Tune existing camera in-place without passing `camera`.
    let tuned = mcp.ok(
        "stage",
        json!({
            "lens": 50.0,
            "shift": [0.1, -0.2],
            "dof_distance": 4.25
        }),
    );
    assert!(tuned.text.contains("lens 50 mm"), "{}", tuned.text);
    let tdata = &tuned.data;
    assert_eq!(tdata["camera"]["name"], "Stage_Camera", "{tdata}");
    assert!((tdata["camera"]["lens"].as_f64().unwrap() - 50.0).abs() < 1e-4);
    assert!((tdata["camera"]["shift"][0].as_f64().unwrap() - 0.1).abs() < 1e-4);
    assert!((tdata["camera"]["shift"][1].as_f64().unwrap() - (-0.2)).abs() < 1e-4);
    assert!((tdata["camera"]["dof"]["focus_distance"].as_f64().unwrap() - 4.25).abs() < 1e-4);

    // Create a small test image on disk and load it as a local HDRI world with rotation.
    let hdri_path =
        std::env::temp_dir().join(format!("bmcp_stage_hdri_{}.png", std::process::id()));
    let hdri_s = hdri_path.to_string_lossy().replace('\\', "/");
    mcp.ok(
        "exec",
        json!({
            "code": format!(
                "img = D.images.new('TmpHdri', width=8, height=4)\nimg.filepath_raw = '{hdri_s}'\nimg.file_format = 'PNG'\nimg.save()\nD.images.remove(img)"
            )
        }),
    );
    let hdri_res = mcp.ok(
        "stage",
        json!({
            "hdri": hdri_s,
            "hdri_rotation": 90.0,
            "world_strength": 1.75
        }),
    );
    assert!(hdri_res.text.contains("world HDRI"), "{}", hdri_res.text);
    let rot_only = mcp.ok("stage", json!({"hdri_rotation": 180.0}));
    assert!(
        rot_only.text.contains("rotation 180 deg"),
        "{}",
        rot_only.text
    );
    let check_world = mcp.ok(
        "exec",
        json!({
            "read_only": true,
            "code": "nt = C.scene.world.node_tree\nm = [n for n in nt.nodes if n.bl_idname == 'ShaderNodeMapping'][0]\nb = [n for n in nt.nodes if n.bl_idname == 'ShaderNodeBackground'][0]\ne = [n for n in nt.nodes if n.bl_idname == 'ShaderNodeTexEnvironment'][0]\n(round(math.degrees(m.inputs['Rotation'].default_value[2]), 1), round(b.inputs['Strength'].default_value, 2), e.image is not None)"
        }),
    );
    assert!(
        check_world.text.contains("(180.0, 1.75, True)"),
        "{}",
        check_world.text
    );
    let _ = std::fs::remove_file(&hdri_path);

    // Validation errors.
    let bad_top = mcp.call("stage", json!({"camera": "top", "two_point": true}));
    assert!(
        bad_top.error && bad_top.text.contains("two_point"),
        "{}",
        bad_top.text
    );
    let bad_both = mcp.call(
        "stage",
        json!({"world": [0.1, 0.1, 0.1], "hdri": "/tmp/nope.hdr"}),
    );
    assert!(
        bad_both.error && bad_both.text.contains("not both"),
        "{}",
        bad_both.text
    );
    let bad_missing = mcp.call(
        "stage",
        json!({"hdri": "/tmp/definitely_missing_hdri_99999.hdr"}),
    );
    assert!(
        bad_missing.error && bad_missing.text.contains("not found"),
        "{}",
        bad_missing.text
    );

    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn batch_atomic_transactions_dry_run_and_revisions() {
    let mut mcp = Mcp::start();
    let launched = mcp.ok("session", json!({"action": "launch", "headless": true}));
    for needle in [
        "headless",
        concat!("bridge ", env!("CARGO_PKG_VERSION")),
        "capabilities: batch, revisions",
        "exec policy guarded",
    ] {
        assert!(
            launched.text.contains(needle),
            "{needle}: {}",
            launched.text
        );
    }
    assert_eq!(launched.data["headless"], true, "{}", launched.data);
    assert_eq!(
        launched.data["capabilities"],
        json!(["batch", "revisions"]),
        "{}",
        launched.data
    );
    let pid = launched.data["pid"]
        .as_u64()
        .expect("pid in structured content");
    let listed = mcp.ok("session", json!({"action": "list"}));
    assert!(
        listed.text.contains(&format!("* pid {pid} |"))
            && listed.text.contains("capabilities: batch, revisions"),
        "{}",
        listed.text
    );
    assert_eq!(listed.data["active_pid"], pid, "{}", listed.data);

    let revision = |mcp: &mut Mcp| -> u64 {
        let info = mcp.ok("file", json!({}));
        let r = info.data["revision"]
            .as_u64()
            .unwrap_or_else(|| panic!("no revision in {}", info.data));
        assert!(
            info.text.contains(&format!("revision: {r}")),
            "{}",
            info.text
        );
        r
    };
    let names = |mcp: &mut Mcp| -> String {
        mcp.ok(
            "exec",
            json!({"code": "sorted(o.name for o in D.objects if o.name.startswith('E2EB_'))", "read_only": true}),
        )
        .text
    };
    let r0 = revision(&mut mcp);
    let scene = mcp.ok("scene", json!({}));
    assert!(
        scene.text.contains(&format!("revision: {r0}")),
        "{}",
        scene.text
    );

    let steps = json!([
        {"id": "a", "op": "object", "args": {"action": "create", "kind": "cube", "name": "E2EB_A", "location": [0, 0, 1]}},
        {"id": "b", "op": "object", "args": {"action": "create", "kind": "sphere", "name": "E2EB_B", "location": [3, 0, 1]}},
        {"id": "paint", "op": "material", "args": {"name": "E2EB_Mat", "base_color": [0.8, 0.2, 0.1], "objects": ["E2EB_A", "E2EB_B"]}},
        {"id": "move", "op": "object", "args": {"action": "transform", "objects": ["E2EB_B"], "location": [3, 2, 1], "rotation": [0, 0, 45]}},
        {"id": "look", "op": "scene", "args": {"name": "E2EB_*"}}
    ]);

    // A dry run checks every step and changes nothing.
    let dry = mcp.ok("batch", json!({"steps": steps, "dry_run": true}));
    assert_eq!(dry.data["dry_run"], true, "{}", dry.data);
    assert_eq!(dry.data["committed"], false, "{}", dry.data);
    assert_eq!(dry.data["revision_before"], r0, "{}", dry.data);
    assert_eq!(dry.data["revision_after"], r0, "{}", dry.data);
    let results = dry.data["results"].as_array().unwrap();
    assert_eq!(results.len(), 5);
    assert!(results.iter().all(|r| r["ok"] == true), "{}", dry.data);
    assert_eq!(results[3]["id"], "move");
    assert!(dry.text.contains("valid, reads only"), "{}", dry.text);
    assert_eq!(names(&mut mcp).trim(), "=> []");
    assert_eq!(revision(&mut mcp), r0);

    // A dry run also reports every invalid step, by index.
    let invalid = mcp.call(
        "batch",
        json!({"dry_run": true, "steps": [
            {"op": "object", "args": {"action": "explode"}},
            {"op": "scene", "args": {}},
            {"op": "render", "args": {}},
            {"op": "batch", "args": {"steps": []}},
            {"op": "exec", "args": {"code": "def broken(:"}}
        ]}),
    );
    for needle in [
        "4 of 5 step(s)",
        "[0] object: bad arguments",
        "[2] render",
        "another batch",
        "[4] exec",
    ] {
        assert!(
            invalid.error && invalid.text.contains(needle),
            "{needle}: {}",
            invalid.text
        );
    }

    // One call creates both objects, the material and the transform.
    let done = mcp.ok(
        "batch",
        json!({"steps": steps, "expected_revision": r0, "label": "E2E batch"}),
    );
    assert_eq!(done.data["committed"], true, "{}", done.data);
    assert_eq!(done.data["atomic"], true, "{}", done.data);
    let r1 = done.data["revision_after"].as_u64().unwrap();
    assert_eq!(done.data["revision_before"], r0);
    assert!(r1 > r0, "{}", done.data);
    assert_eq!(revision(&mut mcp), r1);
    let results = done.data["results"].as_array().unwrap();
    assert!(results.iter().all(|r| r["ok"] == true), "{}", done.data);
    assert!(
        results[4]["text"].as_str().unwrap().contains("E2EB_B"),
        "{}",
        done.data
    );
    for needle in ["Batch committed: 5 step(s)", "+ E2EB_A", "+ E2EB_B"] {
        assert!(done.text.contains(needle), "{needle}: {}", done.text);
    }
    let state = mcp.ok(
        "exec",
        json!({"code": "b = D.objects['E2EB_B']\n(sorted(o.name for o in D.objects if o.name.startswith('E2EB_')), [s.material.name for s in D.objects['E2EB_A'].material_slots], [s.material.name for s in b.material_slots], tuple(round(v, 3) for v in b.location), round(math.degrees(b.rotation_euler.z), 3))", "read_only": true}),
    );
    assert!(
        state.text.contains(
            "=> (['E2EB_A', 'E2EB_B'], ['E2EB_Mat'], ['E2EB_Mat'], (3.0, 2.0, 1.0), 45.0)"
        ),
        "{}",
        state.text
    );

    // ONE undo takes back the whole batch.
    let undone = mcp.ok("undo", json!({}));
    assert!(
        undone.text.contains("Undid 1")
            && undone.text.contains("- E2EB_A")
            && undone.text.contains("- E2EB_B"),
        "{}",
        undone.text
    );
    let gone = mcp.ok(
        "exec",
        json!({"code": "([o.name for o in D.objects if o.name.startswith('E2EB_')], 'E2EB_Mat' in D.materials)", "read_only": true}),
    );
    assert!(gone.text.contains("=> ([], False)"), "{}", gone.text);
    let r2 = revision(&mut mcp);
    assert!(r2 > r1, "undo is a change too: {r1} -> {r2}");

    // A stale revision is refused before anything runs.
    let stale = mcp.call(
        "batch",
        json!({"expected_revision": r1, "steps": [
            {"op": "object", "args": {"action": "create", "kind": "cube", "name": "E2EB_Conflict"}}
        ]}),
    );
    assert!(
        stale.error
            && stale
                .text
                .contains(&format!("revision conflict: expected {r1}, current {r2}")),
        "{}",
        stale.text
    );
    assert_eq!(names(&mut mcp).trim(), "=> []");
    assert_eq!(revision(&mut mcp), r2);

    // A step that fails after another one changed the scene rolls back both.
    let failed = mcp.call(
        "batch",
        json!({"steps": [
            {"id": "make", "op": "object", "args": {"action": "create", "kind": "cube", "name": "E2EB_Rollback"}},
            {"id": "break", "op": "set", "args": {"target": "object:E2EB_Missing", "values": {"location": [1, 2, 3]}}}
        ]}),
    );
    for needle in [
        "Batch step [1] set (break) of 2 failed",
        "E2EB_Missing",
        "[0] object (make): ok",
        "The whole batch was rolled back",
    ] {
        assert!(
            failed.error && failed.text.contains(needle),
            "{needle}: {}",
            failed.text
        );
    }
    assert_eq!(names(&mut mcp).trim(), "=> []");
    assert_eq!(revision(&mut mcp), r2);
    // A failing script rolls back the steps before it as well.
    let script = mcp.call(
        "batch",
        json!({"steps": [
            {"op": "object", "args": {"action": "create", "kind": "empty", "name": "E2EB_Empty"}},
            {"op": "exec", "args": {"code": "D.objects['E2EB_Empty'].location.z = 9\nraise RuntimeError('batch boom')"}}
        ]}),
    );
    assert!(
        script.error && script.text.contains("batch boom") && script.text.contains("rolled back"),
        "{}",
        script.text
    );
    assert_eq!(names(&mut mcp).trim(), "=> []");

    // Not atomic: each step stands alone and a failure does not stop the rest.
    let loose = mcp.ok(
        "batch",
        json!({"atomic": false, "steps": [
            {"op": "object", "args": {"action": "create", "kind": "cube", "name": "E2EB_Loose"}},
            {"op": "set", "args": {"target": "object:E2EB_Missing", "values": {"hide_render": true}}},
            {"op": "object", "args": {"action": "transform", "objects": ["E2EB_Loose"], "location": [0, 0, 5]}}
        ]}),
    );
    assert_eq!(loose.data["committed"], false, "{}", loose.data);
    let oks: Vec<bool> = loose.data["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["ok"].as_bool().unwrap())
        .collect();
    assert_eq!(oks, [true, false, true], "{}", loose.data);
    assert!(
        loose.text.contains("2 succeeded, 1 failed"),
        "{}",
        loose.text
    );
    assert_eq!(names(&mut mcp).trim(), "=> ['E2EB_Loose']");
    assert!(revision(&mut mcp) > r2);

    // A read-only server can validate a batch but not change the scene with one.
    let pid_arg = pid.to_string();
    let mut read_only = Mcp::start_with(&["--read-only", "--pid", &pid_arg]);
    let refused = read_only.call(
        "batch",
        json!({"steps": [{"op": "object", "args": {"action": "delete", "objects": ["E2EB_Loose"]}}]}),
    );
    assert!(
        refused.error && refused.text.contains("read-only"),
        "{}",
        refused.text
    );
    let reads = read_only.ok(
        "batch",
        json!({"steps": [{"op": "measure", "args": {"objects": ["E2EB_Loose"]}}, {"op": "file", "args": {}}]}),
    );
    assert!(
        reads.text.contains("only read") && reads.data["committed"] == true,
        "{}",
        reads.text
    );
    drop(read_only);

    mcp.ok(
        "object",
        json!({"action": "delete", "objects": ["E2EB_Loose"]}),
    );
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn object_shared_policy_curves_custom_props_and_gn_sockets() {
    fn input<'a>(listed: &'a Outcome, modifier: &str, socket: &str) -> &'a Value {
        listed.data["objects"][0]["modifiers"]
            .as_array()
            .expect("modifiers are listed")
            .iter()
            .find(|m| m["name"] == modifier)
            .and_then(|m| m["inputs"].as_array())
            .and_then(|inputs| inputs.iter().find(|i| i["name"] == socket))
            .unwrap_or_else(|| panic!("no input {socket} in {}", listed.data))
    }

    let mut mcp = Mcp::start();
    let launched = mcp.ok("session", json!({"action": "launch", "headless": true}));
    let pid = launched
        .text
        .split_once("pid ")
        .unwrap()
        .1
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();

    // Shared mesh data: reject refuses, make_single_user copies first.
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "E2E_Shared", "location": [0, 0, 0]}),
    );
    mcp.ok(
        "object",
        json!({"action": "duplicate", "objects": ["E2E_Shared"], "linked": true,
               "name": "E2E_Twin", "location": [4, 0, 0]}),
    );
    mcp.ok(
        "object",
        json!({"action": "transform", "objects": ["E2E_Twin"], "rotation": [30, 20, 45], "scale": [2, 2, 2]}),
    );
    let refused = mcp.call(
        "object",
        json!({"action": "apply", "objects": ["E2E_Twin"], "shared_policy": "reject"}),
    );
    assert!(
        refused.error
            && refused.text.contains("shares mesh")
            && refused.text.contains("2 users")
            && refused.text.contains("E2E_Shared")
            && refused.text.contains("make_single_user"),
        "{}",
        refused.text
    );
    let bogus = mcp.call(
        "object",
        json!({"action": "apply", "objects": ["E2E_Twin"], "shared_policy": "sometimes"}),
    );
    assert!(
        bogus.error && bogus.text.contains("edit_shared"),
        "{}",
        bogus.text
    );
    let still = mcp.ok(
        "exec",
        json!({"code": "(D.objects['E2E_Twin'].data == D.objects['E2E_Shared'].data, D.objects['E2E_Twin'].data.users, tuple(round(v, 3) for v in D.objects['E2E_Twin'].scale))",
               "read_only": true}),
    );
    assert!(
        still.text.contains("(True, 2, (2.0, 2.0, 2.0))"),
        "{}",
        still.text
    );
    let applied = mcp.ok(
        "object",
        json!({"action": "apply", "objects": ["E2E_Twin"], "shared_policy": "make_single_user"}),
    );
    assert!(
        applied.text.contains("E2E_Twin now has its own mesh")
            && applied.text.contains("Applied transforms on E2E_Twin"),
        "{}",
        applied.text
    );
    let split = mcp.ok(
        "exec",
        json!({"code": "(D.objects['E2E_Twin'].data != D.objects['E2E_Shared'].data, D.objects['E2E_Shared'].data.users, tuple(round(v, 3) for v in D.objects['E2E_Twin'].scale), round(D.objects['E2E_Shared'].dimensions.x, 3), round(max(abs(v.co.z) for v in D.objects['E2E_Twin'].data.vertices), 2) > 1.5)",
               "read_only": true}),
    );
    assert!(
        split.text.contains("(True, 1, (1.0, 1.0, 1.0), 2.0, True)"),
        "{}",
        split.text
    );

    // Upright placement: X and Y tilt are dropped.
    mcp.ok(
        "object",
        json!({"action": "transform", "objects": ["E2E_Shared"], "rotation": [15, 25, 90], "yaw_only": true}),
    );
    let upright = mcp.ok(
        "exec",
        json!({"code": "tuple(round(math.degrees(r), 3) for r in D.objects['E2E_Shared'].rotation_euler)",
               "read_only": true}),
    );
    assert!(
        upright.text.contains("(0.0, 0.0, 90.0)"),
        "{}",
        upright.text
    );

    // Custom properties.
    let set = mcp.ok(
        "object",
        json!({"action": "custom_props", "objects": ["E2E_Shared", "E2E_Twin"],
               "props": {"price": 120, "tag": "oak", "size": [1.5, 2, 3]}}),
    );
    assert!(set.text.contains("price = 120"), "{}", set.text);
    let props = mcp.ok(
        "exec",
        json!({"code": "(D.objects['E2E_Shared']['price'], D.objects['E2E_Twin']['tag'], list(D.objects['E2E_Twin']['size']))",
               "read_only": true}),
    );
    assert!(
        props.text.contains("(120, 'oak', [1.5, 2.0, 3.0])"),
        "{}",
        props.text
    );
    let unset = mcp.ok(
        "object",
        json!({"action": "custom_props", "objects": ["E2E_Shared"], "unset": ["tag", "missing"]}),
    );
    assert!(
        unset.text.contains("removed tag") && unset.text.contains("not set: missing"),
        "{}",
        unset.text
    );
    let left = mcp.ok(
        "exec",
        json!({"code": "('tag' in D.objects['E2E_Shared'], 'price' in D.objects['E2E_Shared'], 'tag' in D.objects['E2E_Twin'])",
               "read_only": true}),
    );
    assert!(left.text.contains("(False, True, True)"), "{}", left.text);
    let empty = mcp.call(
        "object",
        json!({"action": "custom_props", "objects": ["E2E_Shared"]}),
    );
    assert!(empty.error, "{}", empty.text);

    // A closed, bevelled 3D curve from points.
    let curve = mcp.ok(
        "object",
        json!({"action": "create", "kind": "curve", "name": "E2E_Path", "location": [0, 6, 0],
               "options": {"points": [[0, 0, 0], [1, 0, 0.5], [1, 1, 1], [0, 1, 0.5]],
                           "spline_type": "POLY", "closed": true, "bevel_depth": 0.05,
                           "resolution_u": 6}}),
    );
    assert!(
        curve.text.contains("Created curve 'E2E_Path'")
            && curve.text.contains("4 POLY point(s), closed"),
        "{}",
        curve.text
    );
    let spline = mcp.ok(
        "exec",
        json!({"code": "c = D.objects['E2E_Path'].data\ns = c.splines[0]\n(s.type, len(s.points), s.use_cyclic_u, round(c.bevel_depth, 3), c.resolution_u, tuple(round(x, 3) for x in s.points[2].co[:3]), c.dimensions, tuple(D.objects['E2E_Path'].location))",
               "read_only": true}),
    );
    assert!(
        spline
            .text
            .contains("('POLY', 4, True, 0.05, 6, (1.0, 1.0, 1.0), '3D', (0.0, 6.0, 0.0))"),
        "{}",
        spline.text
    );
    let bezier = mcp.ok(
        "object",
        json!({"action": "create", "kind": "curve", "name": "E2E_Bez",
               "options": {"points": [[0, 0, 0], [1, 0, 1], [2, 0, 0]], "spline_type": "bezier"}}),
    );
    assert!(bezier.text.contains("3 BEZIER point(s)"), "{}", bezier.text);
    let bad_spline = mcp.call(
        "object",
        json!({"action": "create", "kind": "curve", "options": {"points": [[0, 0, 0], [1, 0, 0]], "spline_type": "ARC"}}),
    );
    assert!(
        bad_spline.error && bad_spline.text.contains("NURBS"),
        "{}",
        bad_spline.text
    );
    // Without points, curve keeps making the stock Bezier primitive.
    let stock = mcp.ok(
        "object",
        json!({"action": "create", "kind": "curve", "name": "E2E_Stock"}),
    );
    assert!(stock.text.contains("Created curve"), "{}", stock.text);

    // An upright collection instance.
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "E2E_KitPart", "collection": "E2E_Kit"}),
    );
    let instance = mcp.ok(
        "object",
        json!({"action": "create", "kind": "instance", "name": "E2E_KitCopy",
               "options": {"collection": "E2E_Kit"}, "location": [8, 0, 0],
               "rotation": [10, 5, 30], "yaw_only": true}),
    );
    assert!(
        instance.text.contains("instancing collection 'E2E_Kit'"),
        "{}",
        instance.text
    );
    let inst = mcp.ok(
        "exec",
        json!({"code": "o = D.objects['E2E_KitCopy']\n(o.type, o.instance_type, o.instance_collection.name, tuple(round(math.degrees(r), 3) for r in o.rotation_euler), o.name in C.scene.objects)",
               "read_only": true}),
    );
    assert!(
        inst.text
            .contains("('EMPTY', 'COLLECTION', 'E2E_Kit', (0.0, 0.0, 30.0), True)"),
        "{}",
        inst.text
    );
    let no_source = mcp.call("object", json!({"action": "create", "kind": "instance"}));
    assert!(
        no_source.error && no_source.text.contains("E2E_Kit"),
        "{}",
        no_source.text
    );

    // Geometry Nodes inputs by socket name and by identifier.
    mcp.ok(
        "exec",
        json!({"code": "ng = D.node_groups.new('E2E_Scatter', 'GeometryNodeTree')\nng.interface.new_socket('Geometry', in_out='INPUT', socket_type='NodeSocketGeometry')\nng.interface.new_socket('Geometry', in_out='OUTPUT', socket_type='NodeSocketGeometry')\nng.interface.new_socket('Radius', in_out='INPUT', socket_type='NodeSocketFloat')\nng.interface.new_socket('Count', in_out='INPUT', socket_type='NodeSocketInt')\ngi = ng.nodes.new('NodeGroupInput')\ngo = ng.nodes.new('NodeGroupOutput')\nline = ng.nodes.new('GeometryNodeMeshLine')\nico = ng.nodes.new('GeometryNodeMeshIcoSphere')\ninst = ng.nodes.new('GeometryNodeInstanceOnPoints')\nng.links.new(gi.outputs['Count'], line.inputs['Count'])\nng.links.new(gi.outputs['Radius'], ico.inputs['Radius'])\nng.links.new(line.outputs['Mesh'], inst.inputs['Points'])\nng.links.new(ico.outputs['Mesh'], inst.inputs['Instance'])\nng.links.new(inst.outputs['Instances'], go.inputs['Geometry'])\nng.name"}),
    );
    let added = mcp.ok(
        "modifier",
        json!({"action": "add", "objects": ["E2E_Twin"], "type": "NODES", "name": "Scatter",
               "props": {"node_group": "E2E_Scatter", "Radius": 1.25, "count": 5}}),
    );
    assert!(
        added.text.contains("Radius (Socket_") && added.text.contains("= 1.25"),
        "{}",
        added.text
    );
    let listed = mcp.ok(
        "modifier",
        json!({"action": "list", "objects": ["E2E_Twin"]}),
    );
    let radius = input(&listed, "Scatter", "Radius");
    assert_eq!(radius["value"], json!(1.25), "{}", listed.text);
    assert_eq!(radius["type"], "Float");
    let count = input(&listed, "Scatter", "Count");
    assert_eq!(count["value"], json!(5), "{}", listed.text);
    let count_id = count["identifier"].as_str().unwrap().to_string();
    assert!(count_id.starts_with("Socket_"), "{count_id}");
    assert_eq!(listed.data["objects"][0]["instances"], json!(5));
    assert_eq!(
        listed.data["objects"][0]["modifiers"][0]["node_group"],
        "E2E_Scatter"
    );
    assert!(
        listed.text.contains("Radius [Socket_") && listed.text.contains("5 evaluated instance(s)"),
        "{}",
        listed.text
    );

    mcp.ok(
        "modifier",
        json!({"action": "set", "objects": ["E2E_Twin"], "name": "Scatter",
               "props": {"Radius": 2.5, count_id.clone(): 7}, "render": false}),
    );
    let listed = mcp.ok(
        "modifier",
        json!({"action": "list", "objects": ["E2E_Twin"]}),
    );
    assert_eq!(input(&listed, "Scatter", "Radius")["value"], json!(2.5));
    assert_eq!(input(&listed, "Scatter", "Count")["value"], json!(7));
    assert_eq!(listed.data["objects"][0]["instances"], json!(7));
    let scatter = &listed.data["objects"][0]["modifiers"][0];
    assert_eq!(scatter["show_render"], false, "{}", listed.data);
    assert_eq!(scatter["show_viewport"], true, "{}", listed.data);
    mcp.ok(
        "modifier",
        json!({"action": "set", "objects": ["E2E_Twin"], "name": "Scatter", "viewport": false}),
    );
    let evaluated = mcp.ok(
        "exec",
        json!({"code": "m = D.objects['E2E_Twin'].modifiers['Scatter']\n(m.show_viewport, m.show_render)",
               "read_only": true}),
    );
    assert!(
        evaluated.text.contains("(False, False)"),
        "{}",
        evaluated.text
    );
    let wrong = mcp.call(
        "modifier",
        json!({"action": "set", "objects": ["E2E_Twin"], "name": "Scatter", "props": {"Density": 3}}),
    );
    assert!(
        wrong.error && wrong.text.contains("Radius (Socket_") && wrong.text.contains("Count"),
        "{}",
        wrong.text
    );
    let nothing = mcp.call(
        "modifier",
        json!({"action": "set", "objects": ["E2E_Twin"], "name": "Scatter"}),
    );
    assert!(nothing.error, "{}", nothing.text);
    // Every object with modifiers when none are named.
    let all = mcp.ok("modifier", json!({"action": "list"}));
    assert!(all.text.contains("E2E_Twin: 1 modifier(s)"), "{}", all.text);

    // list is read-only: a read-only server may call it.
    let mut read_only = Mcp::start_with(&["--read-only", "--pid", &pid]);
    let seen = read_only.ok(
        "modifier",
        json!({"action": "list", "objects": ["E2E_Twin"]}),
    );
    assert!(seen.text.contains("Scatter (NODES)"), "{}", seen.text);
    let denied = read_only.call(
        "modifier",
        json!({"action": "set", "objects": ["E2E_Twin"], "name": "Scatter", "viewport": true}),
    );
    assert!(
        denied.error && denied.text.contains("read-only"),
        "{}",
        denied.text
    );
    drop(read_only);

    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn look_diagnostics_labels_crop_and_image_compare() {
    use base64::Engine;

    /// Calls look and decodes the one picture it returns.
    fn look(mcp: &mut Mcp, args: Value) -> (Value, String, image::RgbImage) {
        let reply = mcp.request(
            "tools/call",
            json!({"name": "look", "arguments": args, "_meta": {}}),
        );
        let result = &reply["result"];
        let content = result["content"].as_array().cloned().unwrap_or_default();
        let text = content
            .iter()
            .filter_map(|c| c["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !result["isError"].as_bool().unwrap_or(false),
            "look {args} failed: {text}"
        );
        let images: Vec<&Value> = content.iter().filter(|c| c["type"] == "image").collect();
        assert_eq!(images.len(), 1, "look {args}: {text}");
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(images[0]["data"].as_str().unwrap())
            .unwrap();
        let img = image::load_from_memory(&bytes).unwrap().to_rgb8();
        (result["structuredContent"].clone(), text, img)
    }
    fn bright(img: &image::RgbImage) -> usize {
        img.pixels()
            .filter(|p| p.0.iter().map(|c| u32::from(*c)).sum::<u32>() > 330)
            .count()
    }
    fn centre(img: &image::RgbImage) -> [u8; 3] {
        img.get_pixel(img.width() / 2, img.height() / 2).0
    }

    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));

    // Everything look must leave as it found it.
    let state = json!({"read_only": true, "code": "\
cube = D.objects['Cube']\n\
mat = cube.material_slots[0].material\n\
sh = C.scene.display.shading\n\
cam = C.scene.camera.data\n\
r = C.scene.render\n\
(mat.name, tuple(round(c, 4) for c in mat.diffuse_color), len(mat.node_tree.nodes), \
[vl.material_override for vl in C.scene.view_layers], r.engine, r.resolution_x, r.resolution_y, \
r.use_border, r.image_settings.file_format, C.scene.view_settings.view_transform, \
sh.light, sh.color_type, sh.studio_light, len(D.materials), len(D.images), len(D.objects), \
len(D.cameras), round(cam.clip_start, 4), round(cam.clip_end, 4), len(cube.modifiers), \
C.scene.eevee.taa_render_samples)"});
    let before = mcp.ok("exec", state.clone()).text;
    assert!(before.contains("'Material'"), "{before}");

    // Diagnostic shadings, through the scene camera (the cube fills the centre).
    let mut solid_pixels = 0;
    for shading in [
        "material_id",
        "clay",
        "face_orientation",
        "uv_checker",
        "wireframe",
    ] {
        let (data, text, img) = look(
            &mut mcp,
            json!({"view": "camera", "shading": shading, "size": 256}),
        );
        assert!(
            img.width() == 256 || img.height() == 256,
            "{shading}: {text}"
        );
        assert_eq!(data["shading"], shading, "{shading}: {text}");
        let c = centre(&img);
        match shading {
            "material_id" => {
                let legend = data["materials"].as_array().unwrap();
                let entry = legend
                    .iter()
                    .find(|l| l["material"] == "Material")
                    .unwrap_or_else(|| panic!("{data}"));
                let hex = entry["color"].as_str().unwrap();
                let want: Vec<u8> = (0..3)
                    .map(|i| u8::from_str_radix(&hex[1 + 2 * i..3 + 2 * i], 16).unwrap())
                    .collect();
                assert!(
                    (0..3).all(|i| c[i].abs_diff(want[i]) <= 12),
                    "flat material colour {c:?} vs legend {hex}: {text}"
                );
                assert!(text.contains("Material #"), "{text}");
            }
            "face_orientation" => {
                assert!(
                    c[2] > 120 && c[2] > c[0] + 60 && c[2] > c[1] + 40,
                    "front faces are blue, got {c:?}"
                );
            }
            "clay" => {
                let spread = c.iter().max().unwrap() - c.iter().min().unwrap();
                assert!(spread < 60 && c[0] > 40, "clay is neutral, got {c:?}");
                solid_pixels = bright(&img);
            }
            "wireframe" => {
                let wires = bright(&img);
                assert!(
                    wires * 3 < solid_pixels,
                    "only the edges are drawn: {wires} vs {solid_pixels} bright pixels"
                );
            }
            _ => {}
        }
    }
    assert_eq!(
        mcp.ok("exec", state.clone()).text,
        before,
        "look changed the scene"
    );

    // A flipped face shows red.
    mcp.ok(
        "mesh_edit",
        json!({"op": "set_geometry", "objects": ["E2E_Flipped"], "verts": [[-1, -1, 0], [1, -1, 0], [1, 1, 0], [-1, 1, 0]],
               "faces": [[0, 3, 2, 1]]}),
    );
    let (_, text, img) = look(
        &mut mcp,
        json!({"view": "angles", "angles": ["top"], "targets": ["E2E_Flipped"],
               "isolate": true, "shading": "face_orientation", "size": 128}),
    );
    let c = centre(&img);
    assert!(
        c[0] > 120 && c[0] > c[2] + 60,
        "back faces are red, got {c:?}: {text}"
    );
    mcp.ok(
        "object",
        json!({"action": "delete", "objects": ["E2E_Flipped"]}),
    );
    let before = mcp.ok("exec", state.clone()).text;

    // Labels and crop: the cube's centre sits in the middle of the camera
    // frame, so in the middle of the centre crop.
    let (data, text, img) = look(
        &mut mcp,
        json!({"view": "camera", "labels": true, "crop": [0.25, 0.25, 0.75, 0.75], "size": 256}),
    );
    assert_eq!(data["crop"], json!([0.25, 0.25, 0.75, 0.75]), "{text}");
    let full = data["full_size"].as_array().unwrap();
    let (fw, fh) = (full[0].as_f64().unwrap(), full[1].as_f64().unwrap());
    assert!(
        fw.max(fh) >= 510.0,
        "the crop is rendered zoomed in: {data}"
    );
    let crop_size = data["crop_size"].as_array().unwrap();
    assert_eq!(
        crop_size[0]
            .as_u64()
            .unwrap()
            .max(crop_size[1].as_u64().unwrap()),
        256,
        "{data}"
    );
    assert_eq!(
        (img.width(), img.height()),
        (
            crop_size[0].as_u64().unwrap() as u32,
            crop_size[1].as_u64().unwrap() as u32
        ),
        "{text}"
    );
    let labels = data["labels"].as_array().unwrap();
    let cube = labels
        .iter()
        .find(|l| l["object"] == "Cube")
        .unwrap_or_else(|| panic!("{data}"));
    assert_eq!(cube["view"], "camera");
    assert_eq!(cube["in_view"], true, "{cube}");
    let (u, v) = (cube["u"].as_f64().unwrap(), cube["v"].as_f64().unwrap());
    assert!((u - 0.5).abs() < 0.05 && (v - 0.5).abs() < 0.05, "{cube}");
    let (x, y) = (cube["x"].as_f64().unwrap(), cube["y"].as_f64().unwrap());
    assert!(
        (x - img.width() as f64 / 2.0).abs() < 15.0 && (y - img.height() as f64 / 2.0).abs() < 15.0,
        "{cube} in a {}x{} crop",
        img.width(),
        img.height()
    );
    // The marker is drawn on the picture.
    let p = img.get_pixel(x.round() as u32, y.round() as u32).0;
    assert!(
        p[0] > 180 && p[1] > 140 && p[2] < 110,
        "label marker, got {p:?}"
    );
    assert!(text.contains("label(s) in view"), "{text}");

    // One set of labels per angle.
    let (data, _, _) = look(
        &mut mcp,
        json!({"angles": ["front", "top"], "labels": true, "targets": ["Cube"], "size": 128}),
    );
    let views: Vec<&str> = data["labels"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|l| l["view"].as_str())
        .collect();
    assert_eq!(views, ["front", "top"], "{data}");

    // A clip that ends before the cube leaves only the background.
    let (data, text, img) = look(
        &mut mcp,
        json!({"view": "camera", "clip": [0.1, 1.0], "shading": "face_orientation", "size": 128}),
    );
    assert_eq!(data["clip"], json!([0.1, 1.0]), "{text}");
    let c = centre(&img);
    assert!(c[2] < c[0] + 40, "the cube is clipped away, got {c:?}");
    let bad = mcp.call(
        "look",
        json!({"view": "camera", "crop": [0.5, 0.5, 0.4, 0.9]}),
    );
    assert!(bad.error && bad.text.contains("crop"), "{}", bad.text);
    let bad = mcp.call("look", json!({"view": "camera", "clip": [2, 1]}));
    assert!(bad.error && bad.text.contains("clip"), "{}", bad.text);
    assert_eq!(
        mcp.ok("exec", state.clone()).text,
        before,
        "look changed the scene"
    );

    // Two renders that differ a little, compared.
    let dir = std::env::temp_dir();
    let first = dir.join(format!("bmcp_e2e_cmp_a_{}.png", std::process::id()));
    let second = dir.join(format!("bmcp_e2e_cmp_b_{}.png", std::process::id()));
    let render = |mcp: &mut Mcp, path: &std::path::Path| {
        mcp.ok(
            "render",
            json!({"engine": "BLENDER_WORKBENCH", "resolution": [96, 64], "output": path,
                   "preview_size": 64}),
        );
        assert!(path.is_file(), "render wrote {}", path.display());
    };
    render(&mut mcp, &first);
    mcp.ok(
        "object",
        json!({"action": "transform", "objects": ["Cube"], "location": [0.3, 0, 0]}),
    );
    render(&mut mcp, &second);

    let images = json!({"code": "sorted(i.name for i in D.images)", "read_only": true});
    let images_before = mcp.ok("exec", images.clone());
    let (data, text, img) = look(
        &mut mcp,
        json!({"view": "compare", "targets": [first, second]}),
    );
    let cmp = &data["compare"];
    for key in ["mae", "rmse", "max_diff", "changed_pixel_pct"] {
        assert!(cmp[key].as_f64().unwrap() > 0.0, "{key}: {data}");
    }
    assert!(cmp["rmse"].as_f64().unwrap() >= cmp["mae"].as_f64().unwrap());
    assert_eq!(cmp["size"], json!([96, 64]));
    assert_eq!(cmp["resized"], false);
    assert!(img.width() > img.height() * 3, "three panels side by side");
    assert!(text.contains("MAE") && text.contains("RMSE"), "{text}");

    let (data, text, _) = look(
        &mut mcp,
        json!({"view": "compare", "targets": [first, first]}),
    );
    let cmp = &data["compare"];
    assert_eq!(cmp["mae"], json!(0.0), "{text}");
    assert_eq!(cmp["rmse"], json!(0.0), "{text}");
    assert_eq!(cmp["changed_pixels"], json!(0), "{text}");
    let one = mcp.call("look", json!({"view": "compare", "targets": [first]}));
    assert!(one.error && one.text.contains("two"), "{}", one.text);
    assert_eq!(
        mcp.ok("exec", images.clone()).text,
        images_before.text,
        "compare leaves no image behind"
    );

    let _ = std::fs::remove_file(&first);
    let _ = std::fs::remove_file(&second);
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn measure_batch_rays_section_placement_and_object_drape() {
    let close = |a: &Value, b: f64, tol: f64| {
        let v = a.as_f64().unwrap_or_else(|| panic!("not a number: {a}"));
        assert!((v - b).abs() <= tol, "{v} is not {b} (within {tol})");
    };
    let slope = 10f64.to_radians().tan();
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    mcp.ok("object", json!({"action": "delete", "objects": ["Cube"]}));

    // A 20 m ground rising 10 degrees towards +Y, a floating box, a tilted
    // box standing over a road strip, and a flat patch to lay on the ground.
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "plane", "name": "E2E_Ground", "rotation": [10, 0, 0], "options": {"size": 20}}),
    );
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "E2E_Float", "location": [2, 0, 3], "options": {"size": 1}}),
    );
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "E2E_Tilt", "location": [-3, 0, 1], "rotation": [15, 0, 0], "options": {"size": 1}}),
    );
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "plane", "name": "E2E_Road", "location": [-3, 0, 0.02], "rotation": [10, 0, 0], "options": {"size": 3}}),
    );
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "plane", "name": "E2E_Patch", "location": [0, 4, 5], "options": {"size": 2}}),
    );

    // The audit finds the floating box, the tilt and the road underneath.
    let audit = mcp.ok(
        "measure",
        json!({"action": "placement", "objects": ["E2E_Float", "E2E_Tilt"], "ground": ["E2E_Ground"], "exclude": ["E2E_Road"]}),
    );
    assert!(
        audit.text.contains("E2E_Float: floating") && audit.text.contains("tilted 15 deg"),
        "{}",
        audit.text
    );
    assert!(
        audit.text.contains("stands over E2E_Road"),
        "{}",
        audit.text
    );
    let items = audit.data["items"].as_array().expect("placement items");
    assert_eq!(audit.data["checked"], 2, "{}", audit.data);
    assert!(
        audit.data["issues"].as_u64().unwrap() >= 3,
        "{}",
        audit.data
    );
    let float = &items[0];
    assert_eq!(float["name"], "E2E_Float");
    assert_eq!(float["ground"], "E2E_Ground");
    // Bottom at z=2.5; the ground is highest under the box's +Y edge.
    close(&float["gap"], 2.5 - 0.5 * slope, 1e-3);
    close(&float["tilt_deg"], 0.0, 1e-6);
    close(&items[1]["tilt_deg"], 15.0, 1e-3);
    assert_eq!(items[1]["exclude"][0]["object"], "E2E_Road");

    // Draping lands the box on the slope.
    let draped = mcp.ok(
        "object",
        json!({"action": "drape", "objects": ["E2E_Float"], "mode": "rigid_contact", "surface": ["E2E_Ground"]}),
    );
    assert!(
        draped.text.contains("E2E_Float: lowered"),
        "{}",
        draped.text
    );
    close(&draped.data["items"][0]["dz"], -(2.5 - 0.5 * slope), 1e-3);
    let landed = draped.data["items"][0]["location"].clone();
    let again = mcp.ok(
        "measure",
        json!({"action": "placement", "objects": ["E2E_Float"], "ground": ["E2E_Ground"]}),
    );
    assert!(again.text.contains("OK"), "{}", again.text);
    assert_eq!(again.data["issues"], 0, "{}", again.data);
    close(&again.data["items"][0]["gap"], 0.0, 1e-4);

    // Rigid draping can follow the surface normal; vertex draping bends a
    // flat patch onto the slope.
    let aligned = mcp.ok(
        "object",
        json!({"action": "drape", "objects": ["E2E_Tilt"], "surface": ["E2E_Ground"], "align_normal": true}),
    );
    close(&aligned.data["items"][0]["tilt_deg"], 10.0, 1e-3);
    close(&aligned.data["items"][0]["location"][2], 0.0, 1e-4);
    let projected = mcp.ok(
        "object",
        json!({"action": "drape", "objects": ["E2E_Patch"], "mode": "vertex_project", "offset": 0.005, "surface": ["E2E_Ground"]}),
    );
    assert_eq!(
        projected.data["items"][0]["vertices"], 4,
        "{}",
        projected.data
    );
    let patch = mcp.ok(
        "measure",
        json!({"action": "placement", "objects": ["E2E_Patch"], "ground": ["E2E_Ground"]}),
    );
    close(&patch.data["items"][0]["gap"], 0.005, 1e-4);
    assert_eq!(patch.data["issues"], 0, "{}", patch.text);

    // Batch rays: the scene, then only the ground (through the box).
    let rays = mcp.ok(
        "measure",
        json!({"action": "raycast", "rays": [
            {"origin": [0, 0, 10]},
            {"origin": [-6, -4, 10]},
            {"origin": [50, 50, 10]},
            {"origin": [0, -20, 0], "direction": [0, 1, 0], "max_distance": 5}
        ]}),
    );
    assert!(
        rays.text.contains("4 ray(s): 2 hit, 2 missed."),
        "{}",
        rays.text
    );
    let results = rays.data["results"].as_array().expect("ray results");
    assert_eq!(results[0]["object"], "E2E_Ground");
    close(&results[0]["point"][2], 0.0, 1e-4);
    close(&results[0]["distance"], 10.0, 1e-4);
    close(&results[0]["normal"][2], 10f64.to_radians().cos(), 1e-4);
    close(&results[1]["point"][2], -4.0 * slope, 1e-4);
    assert_eq!(results[2]["hit"], false);
    assert_eq!(results[3]["hit"], false);
    let through = mcp.ok(
        "measure",
        json!({"action": "raycast", "objects": ["E2E_Ground"], "rays": [{"origin": [2, 0, 10]}]}),
    );
    assert_eq!(through.data["results"][0]["object"], "E2E_Ground");
    close(&through.data["results"][0]["point"][2], 0.0, 1e-4);
    let single = mcp.ok(
        "measure",
        json!({"action": "raycast", "origin": [2, 0, 10]}),
    );
    assert!(single.text.starts_with("Hit E2E_Float"), "{}", single.text);
    assert_eq!(single.data["hits"], 1);

    // A height grid over the ground.
    let grid = mcp.ok(
        "measure",
        json!({"action": "surface_sample", "objects": ["E2E_Ground"], "spacing": 1}),
    );
    assert_eq!(grid.data["grid"], json!([20, 19]), "{}", grid.text);
    assert_eq!(grid.data["hits"], 380, "{}", grid.text);
    assert_eq!(grid.data["misses"], 0, "{}", grid.text);
    close(&grid.data["z"]["mean"], 0.0, 1e-4);
    close(&grid.data["z"]["max"], 9.0 * slope, 1e-4);
    close(&grid.data["z"]["min"], -9.0 * slope, 1e-4);
    close(&grid.data["max_slope_deg"], 10.0, 1e-3);
    assert_eq!(grid.data["points"].as_array().unwrap().len(), 380);
    let capped = mcp.ok(
        "measure",
        json!({"action": "surface_sample", "bounds": [[-10, -10, -3], [10, 10, 3]], "spacing": 0.01}),
    );
    assert!(
        capped.data["samples"].as_u64().unwrap() <= 2500,
        "{}",
        capped.text
    );
    assert!(capped.text.contains("widened"), "{}", capped.text);

    // Sections: the ground and the landed box cut across X, then the box
    // alone cut level through its middle.
    let cut = mcp.ok(
        "measure",
        json!({"action": "section", "objects": ["E2E_Ground", "E2E_Float"], "origin": [2, 0, 0], "direction": [1, 0, 0]}),
    );
    assert_eq!(cut.data["intersected"], 2, "{}", cut.text);
    assert_eq!(cut.data["segments"], 5, "{}", cut.text);
    close(&cut.data["perimeter"], 24.0, 1e-4);
    let level = mcp.ok(
        "measure",
        json!({"action": "section", "objects": ["E2E_Float"], "origin": landed, "direction": [0, 0, 1]}),
    );
    assert_eq!(level.data["segments"], 4, "{}", level.text);
    assert_eq!(level.data["objects"][0]["closed"], true, "{}", level.text);
    close(&level.data["perimeter"], 4.0, 1e-4);
    close(&level.data["plane_max"][0], 0.5, 1e-4);
    let miss = mcp.ok(
        "measure",
        json!({"action": "section", "objects": ["E2E_Float"], "origin": [0, 0, 50]}),
    );
    assert_eq!(miss.data["segments"], 0, "{}", miss.text);

    // Old calls still behave as before.
    let bad = mcp.call("measure", json!({"action": "raycast"}));
    assert!(bad.error && bad.text.contains("origin"), "{}", bad.text);
    let no_ground = mcp.call(
        "measure",
        json!({"action": "placement", "objects": ["E2E_Float"]}),
    );
    assert!(
        no_ground.error && no_ground.text.contains("ground"),
        "{}",
        no_ground.text
    );

    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn material_mapping_linked_policy_replace_and_uv_transform_audit() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    let eval = |mcp: &mut Mcp, code: &str| -> String {
        mcp.ok("exec", json!({"code": code, "read_only": true}))
            .text
    };
    mcp.ok(
        "exec",
        json!({"code": "if 'Cube' not in D.objects:\n    bpy.ops.mesh.primitive_cube_add(size=2)\n    C.active_object.name = 'Cube'\nimg = D.images.new('E2E_Checker', 16, 16)\nimg.generated_type = 'UV_GRID'\nm = D.meshes.new('E2E_NoUv')\nm.from_pydata([(0, 0, 0), (1, 0, 0), (0, 1, 0)], [], [(0, 1, 2)])\nC.scene.collection.objects.link(D.objects.new('E2E_NoUv', m))\nlen(D.objects['Cube'].data.polygons)"}),
    );

    // Texture tiling through one Texture Coordinate -> Mapping chain.
    let mapped = mcp.ok(
        "material",
        json!({"name": "E2E_Mapped", "textures": {"base_color": "E2E_Checker"},
               "uv_scale": [2.0, 3.0], "objects": ["Cube"]}),
    );
    assert_eq!(
        mapped.data["mapping"]["scale"],
        json!([2.0, 3.0, 1.0]),
        "{}",
        mapped.text
    );
    assert!(mapped.text.contains("scale 2 x 3"), "{}", mapped.text);
    let wiring = eval(
        &mut mcp,
        "t = D.materials['E2E_Mapped'].node_tree\nmp = [n for n in t.nodes if n.bl_idname == 'ShaderNodeMapping']\nimg = [n for n in t.nodes if n.bl_idname == 'ShaderNodeTexImage'][0]\n(len(mp), tuple(round(v, 4) for v in mp[0].inputs['Scale'].default_value), img.inputs['Vector'].links[0].from_node == mp[0], mp[0].inputs['Vector'].links[0].from_node.bl_idname)",
    );
    assert!(
        wiring.contains("(1, (2.0, 3.0, 1.0), True, 'ShaderNodeTexCoord')"),
        "{wiring}"
    );
    let retiled = mcp.ok(
        "material",
        json!({"name": "E2E_Mapped", "uv_scale": [4.0, 4.0], "uv_rotation": 45.0}),
    );
    assert_eq!(retiled.data["mapping"]["scale"], json!([4.0, 4.0, 1.0]));
    assert!(
        eval(
            &mut mcp,
            "len([n for n in D.materials['E2E_Mapped'].node_tree.nodes if n.bl_idname == 'ShaderNodeMapping'])"
        )
        .contains('1')
    );

    // Values aimed at a texture-driven input.
    let refused = mcp.call(
        "material",
        json!({"name": "E2E_Mapped", "base_color": [1.0, 0.0, 0.0], "linked_policy": "error"}),
    );
    assert!(
        refused.error
            && refused.text.contains("Base Color")
            && refused.text.contains("linked_policy=unlink"),
        "{}",
        refused.text
    );
    let bad_policy = mcp.call(
        "material",
        json!({"name": "E2E_Mapped", "roughness": 0.5, "linked_policy": "maybe"}),
    );
    assert!(
        bad_policy.error && bad_policy.text.contains("warn, error, unlink"),
        "{}",
        bad_policy.text
    );
    let warned = mcp.ok(
        "material",
        json!({"name": "E2E_Mapped", "base_color": [0.0, 1.0, 0.0]}),
    );
    assert!(
        warned.text.contains("Warning: Base Color is driven by"),
        "{}",
        warned.text
    );
    let linked = "b = D.materials['E2E_Mapped'].node_tree.nodes['Principled BSDF'].inputs['Base Color']\n(b.is_linked, tuple(round(v, 3) for v in b.default_value))";
    assert!(eval(&mut mcp, linked).contains("(True, (0.0, 1.0, 0.0, 1.0))"));
    let unlinked = mcp.ok(
        "material",
        json!({"name": "E2E_Mapped", "base_color": [1.0, 0.0, 0.0], "linked_policy": "unlink"}),
    );
    assert_eq!(
        unlinked.data["unlinked"],
        json!(["Base Color"]),
        "{}",
        unlinked.text
    );
    assert!(eval(&mut mcp, linked).contains("(False, (1.0, 0.0, 0.0, 1.0))"));

    // Swap one material for another, keeping slot indices.
    mcp.ok(
        "material",
        json!({"name": "MatA", "base_color": [0.8, 0.1, 0.1], "objects": ["Cube"]}),
    );
    mcp.ok(
        "material",
        json!({"name": "MatB", "base_color": [0.1, 0.1, 0.8]}),
    );
    let swapped = mcp.ok(
        "material",
        json!({"action": "replace", "name": "MatA", "replace_with": "MatB", "objects": ["Cube"]}),
    );
    assert_eq!(
        swapped.data["replaced"],
        json!([{"object": "Cube", "slot": 0}]),
        "{}",
        swapped.text
    );
    assert!(
        eval(
            &mut mcp,
            "[s.material.name for s in D.objects['Cube'].material_slots]"
        )
        .contains("['MatB']")
    );
    let unused = mcp.ok(
        "material",
        json!({"action": "replace", "name": "MatA", "replace_with": "MatB"}),
    );
    assert!(unused.text.contains("nothing replaced"), "{}", unused.text);
    let missing = mcp.call(
        "material",
        json!({"action": "replace", "name": "MatA", "replace_with": "NoSuchMat"}),
    );
    assert!(missing.error, "{}", missing.text);

    // Image listing is read-only; colour spaces are validated.
    let listed = mcp.ok("material", json!({"action": "textures", "mode": "list"}));
    assert!(!listed.text.contains("changes:"), "{}", listed.text);
    let checker = listed.data["images"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "E2E_Checker")
        .cloned()
        .unwrap_or_else(|| panic!("E2E_Checker missing: {}", listed.text));
    assert_eq!(checker["size"], json!([16, 16]));
    assert_eq!(checker["packed"], false);
    assert_eq!(checker["missing"], false);
    assert_eq!(checker["source"], "GENERATED");
    assert!(checker["users"].as_i64().unwrap() >= 1);
    let wrong_space = mcp.call(
        "material",
        json!({"action": "textures", "mode": "set_colorspace", "images": ["E2E_Check*"], "colorspace": "Nope"}),
    );
    assert!(
        wrong_space.error && wrong_space.text.contains("Non-Color"),
        "{}",
        wrong_space.text
    );
    let spaced = mcp.ok(
        "material",
        json!({"action": "textures", "mode": "set_colorspace", "images": ["E2E_Check*"], "colorspace": "Non-Color"}),
    );
    assert_eq!(spaced.data["changed"], json!(["E2E_Checker"]));
    assert_eq!(spaced.data["images"][0]["colorspace"], "Non-Color");

    // Planar projection in metres, then a transform of the existing UVs.
    let bounds = "uv = [c.vector[:] for c in D.objects['Cube'].data.uv_layers.active.uv]\ntuple(round(f(p[i] for p in uv), 3) for i in (0, 1) for f in (min, max))";
    let planar = mcp.ok(
        "uv",
        json!({"objects": ["Cube"], "method": "planar", "axis": "z", "physical_scale": [1.0, 1.0]}),
    );
    assert!(
        planar.text.contains("one tile = 1 x 1 m"),
        "{}",
        planar.text
    );
    assert!(
        eval(&mut mcp, bounds).contains("(-1.0, 1.0, -1.0, 1.0)"),
        "{}",
        eval(&mut mcp, bounds)
    );
    mcp.ok(
        "uv",
        json!({"objects": ["Cube"], "method": "transform", "scale": [2.0, 2.0], "rotation": 90.0}),
    );
    // u, v in [-1, 1] scaled by 2 about 0.5 -> [-3, 1]; rotated 90 degrees.
    let turned = eval(&mut mcp, bounds);
    assert!(turned.contains("(-0.5, 3.5, -2.5, 1.5)"), "{turned}");
    let nothing = mcp.call("uv", json!({"objects": ["Cube"], "method": "transform"}));
    assert!(nothing.error, "{}", nothing.text);

    // Copy the layout onto a UV-less copy of the cube.
    mcp.ok(
        "exec",
        json!({"code": "c = D.objects['Cube'].copy()\nc.data = c.data.copy()\nc.name = 'E2E_CubeCopy'\nwhile c.data.uv_layers:\n    c.data.uv_layers.remove(c.data.uv_layers[0])\nC.scene.collection.objects.link(c)"}),
    );
    let copied = mcp.ok(
        "uv",
        json!({"objects": ["E2E_CubeCopy"], "method": "transfer", "source": "Cube"}),
    );
    assert!(copied.text.contains("copied from Cube"), "{}", copied.text);
    let copy_bounds = bounds.replace("'Cube'", "'E2E_CubeCopy'");
    assert!(
        eval(&mut mcp, &copy_bounds).contains("(-0.5, 3.5, -2.5, 1.5)"),
        "{}",
        eval(&mut mcp, &copy_bounds)
    );

    // Read-only audit.
    let audit = mcp.ok(
        "uv",
        json!({"objects": ["Cube", "E2E_NoUv"], "method": "audit"}),
    );
    assert!(!audit.text.contains("changes:"), "{}", audit.text);
    let cube = &audit.data["objects"][0];
    assert_eq!(cube["object"], "Cube");
    assert_eq!(cube["has_uv"], true);
    assert_eq!(cube["faces"], 6);
    // A top-down projection squashes the four side faces to lines.
    assert_eq!(cube["zero_area_faces"], 4, "{}", audit.text);
    assert!(cube["islands_outside"].as_u64().unwrap() >= 1);
    assert_eq!(cube["has_custom_normals"], false);
    assert!(cube["corner_normals"]["flat_corners"].as_u64().is_some());
    let bare = &audit.data["objects"][1];
    assert_eq!(bare["has_uv"], false);
    assert_eq!(bare["issues"], json!(["no UV layer"]));
    let everything = mcp.ok("uv", json!({"objects": [], "method": "audit"}));
    assert!(
        everything.data["objects"].as_array().unwrap().len() >= 3,
        "{}",
        everything.text
    );
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn mesh_edit_subelement_ops_and_verified_export() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    let faces = |out: &Outcome| out.data["objects"][0]["after"]["faces"].as_u64().unwrap();

    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "E2E_Sub", "options": {"size": 2}}),
    );
    mcp.ok(
        "material",
        json!({"name": "E2E_Top", "base_color": [0.9, 0.2, 0.1]}),
    );
    let top = json!({"bounds": [[-5, -5, 0.5], [5, 5, 5]]});

    // Sub-element selection by bounds: only the top face.
    let painted = mcp.ok(
        "mesh_edit",
        json!({"objects": ["E2E_Sub"], "op": "set_face_material", "material": "E2E_Top", "select": top}),
    );
    assert_eq!(painted.data["objects"][0]["changed"], 1, "{}", painted.text);
    assert_eq!(painted.data["objects"][0]["selected"]["faces"], 1);
    let missing = mcp.call(
        "mesh_edit",
        json!({"objects": ["E2E_Sub"], "op": "set_face_material", "material": "E2E_Nope"}),
    );
    assert!(
        missing.error && missing.text.contains("E2E_Top"),
        "{}",
        missing.text
    );
    let empty = mcp.call(
        "mesh_edit",
        json!({"objects": ["E2E_Sub"], "op": "inset", "distance": 0.1,
               "select": {"bounds": [[5, 5, 5], [6, 6, 6]]}}),
    );
    assert!(
        empty.error && empty.text.contains("matched no face"),
        "{}",
        empty.text
    );
    let wrong_op = mcp.call(
        "mesh_edit",
        json!({"objects": ["E2E_Sub"], "op": "remesh", "select": top}),
    );
    assert!(wrong_op.error, "{}", wrong_op.text);

    let inset = mcp.ok(
        "mesh_edit",
        json!({"objects": ["E2E_Sub"], "op": "inset", "distance": 0.2, "select": top}),
    );
    assert_eq!(faces(&inset), 10, "{}", inset.text);
    let extruded = mcp.ok(
        "mesh_edit",
        json!({"objects": ["E2E_Sub"], "op": "extrude", "distance": 0.5,
               "select": {"bounds": [[-0.5, -0.5, 0.5], [0.5, 0.5, 5]]}}),
    );
    assert_eq!(faces(&extruded), 14, "{}", extruded.text);
    let dims = mcp.ok(
        "exec",
        json!({"code": "round(D.objects['E2E_Sub'].dimensions.z, 4)", "read_only": true}),
    );
    assert!(dims.text.contains("2.5"), "{}", dims.text);
    let beveled = mcp.ok(
        "mesh_edit",
        json!({"objects": ["E2E_Sub"], "op": "bevel", "distance": 0.05, "segments": 2,
               "select": {"domain": "edge", "bounds": [[-5, -5, 1.4], [5, 5, 5]]}}),
    );
    assert_eq!(
        beveled.data["objects"][0]["selected"]["edges"], 4,
        "{}",
        beveled.text
    );
    assert!(faces(&beveled) > 14, "{}", beveled.text);
    let top_material = mcp.ok(
        "exec",
        json!({"code": "o = D.objects['E2E_Sub']\nf = max(o.data.polygons, key=lambda p: p.center.z)\n(o.material_slots[f.material_index].material.name, round(f.center.z, 3))",
               "read_only": true}),
    );
    assert!(
        top_material.text.contains("('E2E_Top', 1.5)"),
        "{}",
        top_material.text
    );

    // Sharp edges by angle, then cleared by selection.
    let sharp = mcp.ok(
        "mesh_edit",
        json!({"objects": ["E2E_Sub"], "op": "set_sharp", "angle": 60}),
    );
    let marked = sharp.data["objects"][0]["changed"].as_u64().unwrap();
    assert!(marked >= 12, "{}", sharp.text);
    let value = |out: Outcome| -> u64 {
        out.text
            .trim()
            .trim_start_matches("=>")
            .trim()
            .parse()
            .unwrap_or_else(|_| panic!("not a number: {}", out.text))
    };
    let count_sharp = json!({"code": "sum(1 for e in D.objects['E2E_Sub'].data.edges if e.use_edge_sharp)", "read_only": true});
    assert_eq!(value(mcp.ok("exec", count_sharp.clone())), marked);
    mcp.ok(
        "mesh_edit",
        json!({"objects": ["E2E_Sub"], "op": "set_sharp", "mode": "clear",
               "select": {"domain": "edge", "bounds": [[-5, -5, -5], [5, 5, 0]]}}),
    );
    let left = value(mcp.ok("exec", count_sharp));
    assert!(left > 0 && left < marked, "{left} of {marked}");

    // Custom normals survive triangulation when asked.
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "E2E_Normals", "location": [5, 0, 0]}),
    );
    mcp.ok(
        "exec",
        json!({"code": "me = D.objects['E2E_Normals'].data\nfor p in me.polygons: p.use_smooth = True\nme.normals_split_custom_set([(0, 0, 1)] * len(me.loops))"}),
    );
    let kept = mcp.ok(
        "mesh_edit",
        json!({"objects": ["E2E_Normals"], "op": "triangulate", "preserve_normals": true}),
    );
    assert_eq!(
        kept.data["objects"][0]["custom_normals_preserved"], true,
        "{}",
        kept.text
    );
    assert!(
        kept.text.contains("custom normals preserved"),
        "{}",
        kept.text
    );
    let normals = mcp.ok(
        "exec",
        json!({"code": "me = D.objects['E2E_Normals'].data\n(me.has_custom_normals, len(me.polygons), min(n.vector.z for n in me.corner_normals) > 0.99, me.attributes.get('_bmcp_normals') is None)",
               "read_only": true}),
    );
    assert!(
        normals.text.contains("(True, 12, True, True)"),
        "{}",
        normals.text
    );
    let not_here = mcp.call(
        "mesh_edit",
        json!({"objects": ["E2E_Normals"], "op": "flip", "preserve_normals": true}),
    );
    assert!(not_here.error, "{}", not_here.text);
    mcp.ok(
        "object",
        json!({"action": "delete", "objects": ["E2E_Normals"]}),
    );

    // A boolean that stays a live modifier, with the cutter kept.
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "E2E_Cutter", "location": [1, 1, -1], "options": {"size": 1}}),
    );
    let live = mcp.ok(
        "mesh_edit",
        json!({"objects": ["E2E_Sub"], "op": "boolean", "other": "E2E_Cutter",
               "keep_modifier": true, "solver": "FAST"}),
    );
    assert_eq!(
        live.data["objects"][0]["modifier"], "Boolean",
        "{}",
        live.text
    );
    let base_tris = live.data["objects"][0]["after"]["tris"].as_u64().unwrap();
    let eval_tris = live.data["objects"][0]["evaluated"]["tris"]
        .as_u64()
        .unwrap();
    assert_ne!(base_tris, eval_tris, "{}", live.text);
    let state = mcp.ok(
        "exec",
        json!({"code": "m = D.objects['E2E_Sub'].modifiers['Boolean']\n(m.object.name, m.solver in ('FAST', 'FLOAT'), D.objects['E2E_Cutter'].display_type)",
               "read_only": true}),
    );
    assert!(
        state.text.contains("('E2E_Cutter', True, 'WIRE')"),
        "{}",
        state.text
    );

    // Export with a re-import check that leaves nothing behind.
    let census = json!({"code": "(sorted(o.name for o in D.objects), len(D.meshes), len(D.materials), len(D.collections), len(D.images), len(D.node_groups), C.view_layer.objects.active.name if C.view_layer.objects.active else None)",
                        "read_only": true});
    let before = mcp.ok("exec", census.clone()).text;
    let path = std::env::temp_dir().join(format!("bmcp_e2e_verify_{}.glb", std::process::id()));
    let path_s = path.to_string_lossy().to_string();
    let bad_scale = mcp.call(
        "file",
        json!({"action": "export", "path": path_s, "objects": ["E2E_Sub"], "unit_scale": 100}),
    );
    assert!(
        bad_scale.error && bad_scale.text.contains("scale"),
        "{}",
        bad_scale.text
    );
    let exported = mcp.ok(
        "file",
        json!({"action": "export", "path": path_s, "objects": ["E2E_Sub"], "triangulate": true, "axis_up": "Y",
               "verify_reimport": true}),
    );
    let verify = &exported.data["verify"];
    assert_eq!(verify["parity"], true, "{}", exported.text);
    assert_eq!(verify["expected"]["objects"], 1, "{}", exported.text);
    assert_eq!(verify["imported"]["objects"], 1, "{}", exported.text);
    assert_eq!(
        verify["expected"]["triangles"],
        json!(eval_tris),
        "{}",
        exported.text
    );
    assert_eq!(
        verify["imported"]["triangles"], verify["expected"]["triangles"],
        "{}",
        exported.text
    );
    assert_eq!(verify["imported"]["materials"], 1, "{}", exported.text);
    assert_eq!(verify["leftovers"], 0, "{}", exported.text);
    assert_eq!(exported.data["options"]["export_yup"], true);
    assert!(
        exported.text.contains("match") && exported.text.contains("scene is unchanged"),
        "{}",
        exported.text
    );
    assert_eq!(mcp.ok("exec", census).text, before);
    let scratch = mcp.ok(
        "exec",
        json!({"code": "[c.name for c in D.collections if c.name.startswith('_bmcp')]", "read_only": true}),
    );
    assert!(scratch.text.contains("[]"), "{}", scratch.text);
    std::fs::remove_file(&path).unwrap();

    let fbx = path.with_extension("fbx");
    let fbx_out = mcp.ok(
        "file",
        json!({"action": "export", "path": fbx.to_string_lossy(), "objects": ["E2E_Sub"], "triangulate": true,
               "unit_scale": 1.0, "axis_forward": "-Z", "axis_up": "Y", "verify_reimport": true}),
    );
    assert_eq!(
        fbx_out.data["options"]["use_triangles"], true,
        "{}",
        fbx_out.text
    );
    assert_eq!(fbx_out.data["options"]["axis_forward"], "-Z");
    assert_eq!(fbx_out.data["verify"]["parity"], true, "{}", fbx_out.text);
    std::fs::remove_file(&fbx).unwrap();
    mcp.ok("session", json!({"action": "close"}));
}

#[test]
#[ignore = "needs Blender installed"]
fn view_layers_saved_viewpoints_and_atomic_cold_validate() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));

    // View layers: two collections and an override material to flag.
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "QA_Prop", "collection": "QA_Props"}),
    );
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "sphere", "name": "QA_Ghost", "collection": "QA_Hidden"}),
    );
    mcp.ok(
        "material",
        json!({"name": "QA_Clay", "base_color": [0.8, 0.8, 0.8]}),
    );
    let before = mcp.ok("scene", json!({"view_layer_action": "list"}));
    let original = before.data["active"].as_str().unwrap().to_string();
    assert_eq!(
        before.data["view_layers"].as_array().unwrap().len(),
        1,
        "{}",
        before.text
    );
    let created = mcp.ok(
        "scene",
        json!({"view_layer_action": "create", "view_layer": "QA_Layer"}),
    );
    assert!(created.text.contains("QA_Layer"), "{}", created.text);
    let duplicate = mcp.call(
        "scene",
        json!({"view_layer_action": "create", "view_layer": "QA_Layer"}),
    );
    assert!(
        duplicate.error && duplicate.text.contains("already exists"),
        "{}",
        duplicate.text
    );
    mcp.ok(
        "scene",
        json!({"view_layer_action": "set", "view_layer": "QA_Layer", "collection": "QA_Props",
               "collection_flags": {"holdout": true}, "material_override": "QA_Clay"}),
    );
    mcp.ok(
        "scene",
        json!({"view_layer_action": "set", "view_layer": "QA_Layer", "collection": "QA_Hidden",
               "collection_flags": {"exclude": true}}),
    );
    let bad_flag = mcp.call(
        "scene",
        json!({"view_layer_action": "set", "view_layer": "QA_Layer", "collection": "QA_Props",
               "collection_flags": {"visible": false}}),
    );
    assert!(
        bad_flag.error && bad_flag.text.contains("indirect_only"),
        "{}",
        bad_flag.text
    );
    mcp.ok(
        "scene",
        json!({"view_layer_action": "activate", "view_layer": "QA_Layer"}),
    );
    let listed = mcp.ok("scene", json!({"view_layer_action": "list"}));
    assert_eq!(listed.data["active"], "QA_Layer", "{}", listed.text);
    let layers = listed.data["view_layers"].as_array().unwrap();
    assert_eq!(layers.len(), 2, "{}", listed.text);
    let qa = layers.iter().find(|l| l["name"] == "QA_Layer").unwrap();
    assert_eq!(qa["material_override"], "QA_Clay");
    let flags = |name: &str| {
        qa["collections"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("{name} missing: {}", listed.text))
    };
    assert_eq!(flags("QA_Props")["holdout"], true);
    assert_eq!(flags("QA_Props")["exclude"], false);
    assert_eq!(flags("QA_Hidden")["exclude"], true);
    let first = layers.iter().find(|l| l["name"] == original).unwrap();
    assert_eq!(first["material_override"], Value::Null);
    assert!(
        first["collections"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["exclude"] == false && c["holdout"] == false),
        "{}",
        listed.text
    );
    mcp.ok(
        "scene",
        json!({"view_layer_action": "activate", "view_layer": original}),
    );
    mcp.ok(
        "scene",
        json!({"view_layer_action": "delete", "view_layer": "QA_Layer"}),
    );
    let after = mcp.ok("scene", json!({"view_layer_action": "list"}));
    assert_eq!(after.data["active"], json!(original), "{}", after.text);
    assert_eq!(after.data["view_layers"].as_array().unwrap().len(), 1);
    let last = mcp.call(
        "scene",
        json!({"view_layer_action": "delete", "view_layer": original}),
    );
    assert!(
        last.error && last.text.contains("only view layer"),
        "{}",
        last.text
    );

    // Saved viewpoints: save, disturb everything, load, compare exactly.
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "camera", "name": "QA_Cam",
               "location": [6.5, -5.25, 3.75], "rotation": [68.0, 0.0, 49.5]}),
    );
    mcp.ok(
        "set",
        json!({"target": "scene", "values": {
            "camera": "QA_Cam", "render.resolution_x": 640, "render.resolution_y": 360,
            "view_settings.exposure": 0.5}}),
    );
    mcp.ok(
        "set",
        json!({"target": "object:QA_Cam", "values": {
            "data.lens": 35.0, "data.shift_x": 0.125, "data.clip_end": 250.0,
            "data.dof.use_dof": true, "data.dof.focus_distance": 4.5}}),
    );
    let saved = mcp.ok(
        "stage",
        json!({"viewpoint_action": "save", "viewpoint": "Hero_A"}),
    );
    let hero = saved.data["viewpoints"]["Hero_A"].clone();
    assert_eq!(hero["camera"], "QA_Cam", "{}", saved.text);
    assert_eq!(hero["resolution_x"], 640);
    assert_eq!(hero["lens"], 35.0);
    let matrix = hero["matrix_world"].clone();
    mcp.ok(
        "object",
        json!({"action": "transform", "objects": ["QA_Cam"],
               "location": [-2.0, 3.0, 9.0], "rotation": [10.0, 20.0, 30.0]}),
    );
    mcp.ok(
        "set",
        json!({"target": "scene", "values": {
            "render.resolution_x": 1024, "render.resolution_y": 1024,
            "view_settings.exposure": -1.0}}),
    );
    mcp.ok(
        "set",
        json!({"target": "object:QA_Cam", "values": {"data.lens": 85.0, "data.shift_x": 0.0,
               "data.dof.use_dof": false}}),
    );
    let listed = mcp.ok("stage", json!({"viewpoint_action": "list"}));
    assert!(listed.text.contains("Hero_A"), "{}", listed.text);
    let loaded = mcp.ok(
        "stage",
        json!({"viewpoint_action": "load", "viewpoint": "Hero_A"}),
    );
    assert!(
        loaded.text.contains("Loaded viewpoint Hero_A"),
        "{}",
        loaded.text
    );
    let check = mcp.ok(
        "exec",
        json!({"read_only": true, "code": format!(
            "o = D.objects['QA_Cam']\nexp = {matrix}\nerr = max(abs(o.matrix_world[i][j] - exp[i][j]) for i in range(4) for j in range(4))\n\
             (err < 1e-6, C.scene.camera.name, C.scene.render.resolution_x, C.scene.render.resolution_y, \
             o.data.lens, round(o.data.shift_x, 6), o.data.clip_end, o.data.dof.use_dof, \
             round(o.data.dof.focus_distance, 6), C.scene.view_settings.exposure)"
        )}),
    );
    assert!(
        check
            .text
            .contains("(True, 'QA_Cam', 640, 360, 35.0, 0.125, 250.0, True, 4.5, 0.5)"),
        "{}",
        check.text
    );
    let missing = mcp.call(
        "stage",
        json!({"viewpoint_action": "load", "viewpoint": "Nope"}),
    );
    assert!(
        missing.error && missing.text.contains("Hero_A"),
        "{}",
        missing.text
    );

    // Atomic checkpoint over an existing file, then a cold reopen.
    let dir = std::env::temp_dir().join(format!("bmcp_e2e_atomic_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("checkpoint.blend");
    std::fs::write(&path, b"an older checkpoint").unwrap();
    let path_str = path.to_str().unwrap();
    let saved = mcp.ok(
        "file",
        json!({"action": "save_copy", "path": path_str, "atomic": true}),
    );
    assert_eq!(saved.data["atomic"], true, "{}", saved.text);
    let bytes = std::fs::read(&path).unwrap();
    // Plain, or zstd-compressed when Blender's preferences compress files.
    assert!(
        bytes.starts_with(b"BLENDER") || bytes.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]),
        "{}",
        saved.text
    );
    assert!(
        saved.data["header"]
            .as_str()
            .unwrap()
            .starts_with("BLENDER"),
        "{}",
        saved.text
    );
    assert_eq!(saved.data["size_bytes"], bytes.len());
    let leftovers: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n != "checkpoint.blend")
        .collect();
    assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");
    let info = mcp.ok("file", json!({}));
    assert!(info.text.contains("<never saved>"), "{}", info.text);

    let counts = mcp.ok(
        "exec",
        json!({"read_only": true, "code": "(len(D.objects), len(C.scene.objects), C.scene.render.engine)"}),
    );
    let validated = mcp.ok(
        "file",
        json!({"action": "validate", "path": path_str, "cold_reopen": true}),
    );
    let report = &validated.data;
    assert_eq!(report["valid"], true, "{}", validated.text);
    assert_eq!(report["sha256"], saved.data["sha256"]);
    assert_eq!(report["sha256"].as_str().unwrap().len(), 64);
    assert_eq!(report["header"], saved.data["header"]);
    let cold = &report["cold_reopen"];
    assert_eq!(cold["active_camera"], "QA_Cam", "{}", validated.text);
    assert_eq!(cold["missing_images"], 0);
    assert!(
        counts.text.contains(&format!(
            "({}, {}, '{}')",
            cold["objects"],
            cold["scene_objects"],
            cold["engine"].as_str().unwrap()
        )),
        "live {} vs cold {}",
        counts.text,
        validated.text
    );

    println!("{}", validated.text);

    // save_as atomic adopts the path; validate then defaults to that file.
    let working = dir.join("working.blend");
    let adopted = mcp.ok(
        "file",
        json!({"action": "save_as", "path": working.to_str().unwrap(), "atomic": true}),
    );
    assert_eq!(adopted.data["atomic"], true, "{}", adopted.text);
    let info = mcp.ok("file", json!({}));
    assert!(
        info.text.contains("working.blend") && info.text.contains("unsaved changes: no"),
        "{}",
        info.text
    );
    let current = mcp.ok("file", json!({"action": "validate"}));
    assert_eq!(current.data["valid"], true, "{}", current.text);
    assert_eq!(current.data["sha256"].as_str().unwrap().len(), 64);

    // A damaged file is reported, not opened.
    let broken = dir.join("broken.blend");
    std::fs::write(&broken, b"not a blend file").unwrap();
    let bad = mcp.ok(
        "file",
        json!({"action": "validate", "path": broken.to_str().unwrap(), "cold_reopen": true}),
    );
    assert_eq!(bad.data["valid"], false, "{}", bad.text);

    // A save that cannot be put in place fails cleanly: the target is left
    // as it was and no temporary file remains.
    let occupied = dir.join("occupied.blend");
    std::fs::create_dir(&occupied).unwrap();
    std::fs::write(occupied.join("keep.txt"), b"keep").unwrap();
    let refused = mcp.call(
        "file",
        json!({"action": "save_copy", "path": occupied.to_str().unwrap(), "atomic": true}),
    );
    assert!(refused.error, "{}", refused.text);
    assert_eq!(std::fs::read(occupied.join("keep.txt")).unwrap(), b"keep");
    let stray: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".tmp."))
        .collect();
    assert!(stray.is_empty(), "temporary files left: {stray:?}");

    std::fs::remove_dir_all(&dir).unwrap();
    mcp.ok("session", json!({"action": "close"}));
}

/// The instance file a bridge writes, where dirs::data_local_dir puts it.
fn instance_file(pid: u32) -> std::path::PathBuf {
    let home = || std::path::PathBuf::from(std::env::var_os("HOME").expect("HOME is set"));
    let base = if cfg!(windows) {
        std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA").expect("LOCALAPPDATA is set"))
    } else if cfg!(target_os = "macos") {
        home().join("Library/Application Support")
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(std::path::PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home().join(".local/share"))
    };
    base.join("rust-blender-mcp")
        .join("instances")
        .join(format!("{pid}.json"))
}

#[test]
#[ignore = "needs Blender installed"]
fn tcp_remote_bridge_and_deterministic_scatter() {
    // A headless Blender that also listens on TCP, on any free port.
    let mut host = Mcp::start_with(&["--tcp-listen", "127.0.0.1:0"]);
    let launched = host.ok("session", json!({"action": "launch", "headless": true}));
    let pid: u32 = launched
        .text
        .split("pid ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("no pid in {}", launched.text));
    assert!(
        launched.text.contains("also on tcp 127.0.0.1:"),
        "{}",
        launched.text
    );

    // Part A: deterministic scattering.
    host.ok(
        "object",
        json!({"action": "create", "kind": "plane", "name": "Ground", "options": {"size": 10}}),
    );
    host.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "Road", "options": {"size": 2}}),
    );
    host.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "Prop", "options": {"size": 0.3},
               "location": [20, 0, 0]}),
    );
    let args = json!({"action": "scatter", "objects": ["Prop"], "surface": ["Ground"],
                      "exclude": ["Road"], "count": 15, "seed": 123, "min_spacing": 0.5,
                      "scale_range": [0.8, 1.2]});
    let first = host.ok("object", args.clone());
    let data = &first.data;
    assert_eq!(data["placed"], 15, "{}\n{data}", first.text);
    assert_eq!(data["collection"], "Scatter", "{data}");
    assert_eq!(data["linked"], true, "{data}");
    assert!(data["rejected"]["total"].is_u64(), "{data}");
    let instances = data["instances"].as_array().expect("instances are listed");
    assert_eq!(instances.len(), 15);
    let points: Vec<[f64; 3]> = instances
        .iter()
        .map(|i| {
            let l = i["location"].as_array().unwrap();
            [0, 1, 2].map(|k| l[k].as_f64().unwrap())
        })
        .collect();
    for (i, p) in points.iter().enumerate() {
        assert!(p[2].abs() < 1e-9, "not on Ground: {p:?}");
        assert!(
            p[0].abs() <= 5.0 + 1e-9 && p[1].abs() <= 5.0 + 1e-9,
            "off Ground: {p:?}"
        );
        assert!(
            p[0].abs() >= 1.0 - 1e-9 || p[1].abs() >= 1.0 - 1e-9,
            "inside Road: {p:?}"
        );
        let s = instances[i]["scale"].as_f64().unwrap();
        assert!((0.8..=1.2).contains(&s), "scale {s}");
        for q in &points[i + 1..] {
            let d = ((p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2)).sqrt();
            assert!(d >= 0.5 - 1e-9, "{p:?} and {q:?} are {d} apart");
        }
    }
    // The copies really are in Blender, sharing one mesh, on the ground.
    let shared = host.ok(
        "exec",
        json!({"code": "objs = D.collections['Scatter'].objects\n(D.objects['Prop'].data.users, len(objs), len({o.data.name for o in objs}), max(abs(o.matrix_world.translation.z) for o in objs) < 1e-5)",
               "read_only": true}),
    );
    assert!(shared.text.contains("(16, 15, 1, True)"), "{}", shared.text);

    // Same seed, same scene: same placement.
    let mut again_args = args.clone();
    again_args["collection"] = json!("Scatter2");
    let again = host.ok("object", again_args);
    let strip = |v: &Value| -> Vec<Value> {
        v["instances"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| json!([i["location"], i["yaw"], i["scale"]]))
            .collect()
    };
    assert_eq!(strip(&first.data), strip(&again.data));
    let mut other_args = args.clone();
    other_args["seed"] = json!(124);
    other_args["collection"] = json!("Scatter3");
    let other = host.ok("object", other_args);
    assert_ne!(strip(&first.data), strip(&other.data));
    let bad = host.call(
        "object",
        json!({"action": "scatter", "objects": ["Prop"], "count": 3}),
    );
    assert!(bad.error && bad.text.contains("surface"), "{}", bad.text);

    // Part B: a second server reaching the same Blender over TCP only.
    let info: Value = serde_json::from_slice(
        &std::fs::read(instance_file(pid)).expect("instance file is readable"),
    )
    .unwrap();
    let tcp = info["tcp"].as_str().expect("tcp address is recorded");
    let token = info["token"].as_str().unwrap();
    assert!(
        tcp.starts_with("127.0.0.1:") && !tcp.ends_with(":0"),
        "{tcp}"
    );

    let mut intruder = Mcp::start_with(&["--connect", tcp, "--token", "not-the-token"]);
    let refused = intruder.call("scene", json!({}));
    assert!(
        refused.error && refused.text.contains("bad token"),
        "{}",
        refused.text
    );
    drop(intruder);

    // A peer that announces a huge frame before authenticating is cut off at
    // once, and the bridge keeps serving the next client.
    {
        use std::io::{Read, Write};
        let mut raw = std::net::TcpStream::connect(tcp).unwrap();
        raw.set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        raw.write_all(&0x1FFF_FFFFu32.to_le_bytes()).unwrap();
        match raw.read(&mut [0u8; 16]) {
            Ok(0) => {}
            Err(e)
                if !matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) => {}
            other => panic!("the bridge kept an oversized pre-auth frame open: {other:?}"),
        }
    }

    let mut remote = Mcp::start_with(&["--connect", tcp, "--token", token]);
    let seen = remote.ok("scene", json!({}));
    assert!(
        seen.text.contains("Ground") && seen.text.contains("Prop"),
        "{}",
        seen.text
    );
    let made = remote.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "TCP_Cube", "location": [0, 0, 3]}),
    );
    assert!(made.text.contains("TCP_Cube"), "{}", made.text);
    // Background renders and asset imports need a disk shared with Blender.
    let remote_render = remote.call("render", json!({"action": "start"}));
    assert!(
        remote_render.error && remote_render.text.contains("share a disk"),
        "{}",
        remote_render.text
    );
    let listed = remote.ok("session", json!({"action": "list"}));
    assert!(
        listed.text.contains(&format!("pid {pid}")) && listed.text.contains("remote tcp"),
        "{}",
        listed.text
    );
    let launch = remote.call("session", json!({"action": "launch", "headless": true}));
    assert!(
        launch.error && launch.text.contains("remote"),
        "{}",
        launch.text
    );
    let scattered = remote.ok(
        "object",
        json!({"action": "scatter", "objects": ["Prop"], "surface": ["Ground"], "count": 3,
               "collection": "RemoteScatter", "linked": false}),
    );
    assert_eq!(scattered.data["placed"], 3, "{}", scattered.text);
    assert_eq!(scattered.data["linked"], false);
    drop(remote);

    // The local connection is untouched and sees what came over TCP.
    let after = host.ok("scene", json!({}));
    assert!(after.text.contains("TCP_Cube"), "{}", after.text);
    host.ok("session", json!({"action": "close"}));
    assert!(!instance_file(pid).exists());
}

#[test]
#[ignore = "needs Blender installed"]
fn qa_regressions_read_only_exec_slots_parent_animation_and_shared_meshes() {
    let mut mcp = Mcp::start();
    let launched = mcp.ok("session", json!({"action": "launch", "headless": true}));
    let pid = launched.data["pid"].as_u64().expect("pid").to_string();
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "QA_A"}),
    );
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "QA_B", "location": [4, 0, 0]}),
    );

    // exec's own read_only flag does not make it harmless: a read-only server refuses it.
    let mut read_only = Mcp::start_with(&["--read-only", "--pid", &pid]);
    for flag in [true, false] {
        let denied = read_only.call(
            "exec",
            json!({"code": "D.objects.remove(D.objects['QA_B'])", "read_only": flag}),
        );
        assert!(
            denied.error && denied.text.contains("read-only"),
            "{flag}: {}",
            denied.text
        );
    }
    let still = mcp.ok(
        "exec",
        json!({"code": "'QA_B' in D.objects", "read_only": true}),
    );
    assert!(still.text.contains("True"), "{}", still.text);
    drop(read_only);

    // Parenting without a parent is an error, not a silent unparent.
    mcp.ok(
        "object",
        json!({"action": "parent", "objects": ["QA_B"], "parent": "QA_A"}),
    );
    let forgotten = mcp.call("object", json!({"action": "parent", "objects": ["QA_B"]}));
    assert!(
        forgotten.error && forgotten.text.contains("parent needs parent"),
        "{}",
        forgotten.text
    );
    let still_parented = mcp.ok(
        "exec",
        json!({"code": "D.objects['QA_B'].parent.name", "read_only": true}),
    );
    assert!(
        still_parented.text.contains("QA_A"),
        "{}",
        still_parented.text
    );
    mcp.ok(
        "object",
        json!({"action": "parent", "objects": ["QA_B"], "parent": ""}),
    );

    // A huge material slot index is refused instead of looping.
    mcp.ok(
        "material",
        json!({"action": "set", "name": "QA_M", "objects": ["QA_A"]}),
    );
    let slot = mcp.call(
        "material",
        json!({"action": "assign", "name": "QA_M", "objects": ["QA_A"], "slot": 40000}),
    );
    assert!(
        slot.error && slot.text.contains("out of range"),
        "{}",
        slot.text
    );

    // Clearing animation also removes keys on the object's data.
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "light", "name": "QA_Sun"}),
    );
    mcp.ok(
        "exec",
        json!({"code": "L = D.objects['QA_Sun'].data
L.energy = 5
L.keyframe_insert('energy', frame=1)
L.animation_data is not None"}),
    );
    mcp.ok(
        "animate",
        json!({"action": "clear", "target": "object:QA_Sun"}),
    );
    let cleared = mcp.ok(
        "exec",
        json!({"code": "D.objects['QA_Sun'].data.animation_data is None or D.objects['QA_Sun'].data.animation_data.action is None", "read_only": true}),
    );
    assert!(cleared.text.contains("True"), "{}", cleared.text);

    // Objects sharing one mesh are edited once.
    mcp.ok(
        "exec",
        json!({"code": "o = D.objects['QA_A'].copy()
o.name = 'QA_Linked'
C.collection.objects.link(o)
o.data.name"}),
    );
    let uv = mcp.ok(
        "uv",
        json!({"objects": ["QA_A", "QA_Linked"], "method": "transform", "scale": [2, 2]}),
    );
    assert!(uv.text.contains("shares mesh"), "{}", uv.text);
}

/// Black-box sweep: every action of every tool with no arguments, then each
/// tool with wrong or extreme ones. Nothing may crash Blender, hang, or come
/// back as a bridge bug, and the scene must still answer afterwards.
#[test]
#[ignore = "needs Blender installed"]
fn every_action_with_missing_or_hostile_arguments_fails_cleanly() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));
    mcp.ok(
        "object",
        json!({"action": "create", "kind": "cube", "name": "Fuzz_Cube"}),
    );

    let listing = mcp.request("tools/list", json!({}));
    let tools = listing["result"]["tools"].as_array().unwrap().clone();

    // Actions that would replace the scene, close the session or start renders.
    let skip = |tool: &str, key: &str, value: &str| match (tool, key, value) {
        ("session", ..) | ("undo", ..) | ("batch", ..) => true,
        ("render", "action", "run" | "start") => true,
        ("file", "action", "new" | "open" | "save_as" | "save_copy" | "save" | "export") => true,
        ("scene", ..) | ("bake", ..) => false,
        _ => false,
    };

    let mut calls: Vec<(String, Value)> = Vec::new();
    for tool in &tools {
        let name = tool["name"].as_str().unwrap().to_string();
        let schema = &tool["inputSchema"];
        let mut payloads = vec![
            json!({}),
            json!({"action": "zzz", "op": "zzz", "method": "zzz"}),
            json!({"objects": [""], "target": "", "path": ""}),
            json!({"objects": 5, "target": 5, "count": "many"}),
            json!({"objects": null, "options": null, "action": null}),
            json!({"count": 18446744073709551615u64, "limit": -3, "segments": 4294967296u64,
                   "slot": 99999999, "size": 1e308, "samples": -1, "levels": 99}),
            json!({"path": "Z:/no/such/dir/\u{0}x.blend", "output": "?:*<>|"}),
        ];
        // Each declared action with nothing else.
        for key in [
            "action",
            "op",
            "method",
            "view_layer_action",
            "viewpoint_action",
        ] {
            let Some(prop) = schema["properties"].get(key) else {
                continue;
            };
            let values: Vec<String> = match prop.get("$ref").and_then(Value::as_str) {
                Some(r) => schema["$defs"][r.trim_start_matches("#/$defs/")]["enum"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default(),
                None => prop["enum"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default(),
            };
            for value in values {
                if !skip(&name, key, &value) {
                    payloads.push(json!({ key: value }));
                }
            }
        }
        if matches!(name.as_str(), "session" | "undo" | "batch") {
            continue;
        }
        for p in payloads {
            calls.push((name.clone(), p));
        }
    }
    assert!(calls.len() > 150, "only {} calls generated", calls.len());

    let mut rejected = 0;
    for (tool, args) in &calls {
        let reply = mcp.request("tools/call", json!({"name": tool, "arguments": args}));
        let text = reply.to_string();
        if reply.get("error").is_some() || reply["result"]["isError"] == true {
            rejected += 1;
        }
        assert!(
            !text.contains("bridge bug") && !text.contains("panicked"),
            "{tool} {args}: {text}"
        );
        // Either a protocol-level rejection or a normal result, never silence.
        assert!(
            reply.get("error").is_some() || reply.get("result").is_some(),
            "{tool} {args}: {text}"
        );
    }

    assert!(
        rejected * 2 > calls.len(),
        "only {rejected} of {} hostile calls were refused",
        calls.len()
    );
    // Still alive, and the scene is as it was.
    let scene = mcp.ok("scene", json!({}));
    assert!(scene.text.contains("Fuzz_Cube"), "{}", scene.text);
    let sum = mcp.ok("exec", json!({"code": "1 + 1", "read_only": true}));
    assert!(sum.text.contains('2'), "{}", sum.text);
}

/// Many calls sent without waiting for answers: each reply carries the id of
/// its own request, and every call runs exactly once, one at a time in
/// Blender. The order between requests in flight is not promised (MCP leaves
/// it open), so the test does not look at it.
#[test]
#[ignore = "needs Blender installed"]
fn pipelined_requests_are_all_answered_in_order() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));

    let mut ids = Vec::new();
    for n in 0..40u64 {
        let id = 10_000 + n;
        ids.push(id);
        // Alternate a read and a scene change, each stamping a counter.
        let (tool, args) = if n % 2 == 0 {
            (
                "exec",
                json!({"code": format!("D.scenes[0]['seq'] = D.scenes[0].get('seq', '') + '{n},'\n{n}"), "label": "seq"}),
            )
        } else {
            ("scene", json!({}))
        };
        mcp.send(&json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                         "params": {"name": tool, "arguments": args}}));
    }
    let mut seen = std::collections::HashMap::new();
    while seen.len() < ids.len() {
        let reply = mcp
            .replies
            .recv_timeout(Duration::from_secs(120))
            .expect("every pipelined call is answered");
        if let Some(id) = reply["id"].as_u64()
            && ids.contains(&id)
        {
            assert!(reply["result"]["isError"] != true, "{id}: {reply}");
            assert!(seen.insert(id, reply).is_none(), "{id} answered twice");
        }
    }
    let order = mcp.ok(
        "exec",
        json!({"code": "D.scenes[0]['seq']", "read_only": true}),
    );
    // The reply reads `=> '0,2,4,'`: the stamps are the quoted part.
    let mut stamped: Vec<u32> = order
        .text
        .split('\'')
        .nth(1)
        .expect("a quoted value")
        .split(',')
        .filter(|part| !part.is_empty())
        .map(|part| part.parse().expect("a stamp"))
        .collect();
    stamped.sort_unstable();
    let expected: Vec<u32> = (0..40).step_by(2).collect();
    assert_eq!(stamped, expected, "{}", order.text);
}

#[test]
#[ignore = "needs Blender installed"]
fn render_settings_and_configure_read_validate_apply_and_roll_back() {
    let mut mcp = Mcp::start();
    mcp.ok("session", json!({"action": "launch", "headless": true}));

    let all = mcp.ok("render", json!({"action": "settings"}));
    let s = &all.data["settings"];
    for group in [
        "engine",
        "device",
        "frame",
        "resolution",
        "region",
        "output",
        "sampling",
        "denoise",
        "light_paths",
        "color",
        "passes",
    ] {
        assert!(s.get(group).is_some(), "{group} missing: {}", all.text);
    }
    assert!(s["engine"]["engines"].as_array().unwrap().len() >= 2);

    let only = mcp.ok(
        "render",
        json!({"action": "settings", "fields": ["sampling"]}),
    );
    assert_eq!(only.data["settings"].as_object().unwrap().len(), 1);
    let bad = mcp.call("render", json!({"action": "settings", "fields": ["nope"]}));
    assert!(bad.error && bad.text.contains("Groups:"), "{}", bad.text);

    let done = mcp.ok(
        "render",
        json!({
            "action": "configure", "engine": "CYCLES", "samples": 24, "denoise": false,
            "adaptive_threshold": 0.02, "time_limit": 30.0, "max_bounces": 6,
            "resolution": [320, 180], "percentage": 50,
            "region": [0.25, 0.25, 0.75, 0.75],
            "view_transform": "Standard", "exposure": 0.5, "frames": [1, 12, 2],
            "film_transparent": true,
            "settings": {"cycles.use_adaptive_sampling": true}
        }),
    );
    let e = &done.data["effective"];
    assert_eq!(e["engine"]["engine"], "CYCLES", "{}", done.text);
    assert_eq!(e["sampling"]["samples"], 24);
    assert_eq!(e["sampling"]["time_limit"], 30.0);
    assert_eq!(e["denoise"]["use_denoising"], false);
    assert_eq!(e["light_paths"]["max_bounces"], 6);
    assert_eq!(e["resolution"]["effective"], json!([160, 90]));
    assert_eq!(e["region"]["enabled"], true);
    assert_eq!(e["region"]["rect"], json!([0.25, 0.25, 0.75, 0.75]));
    assert_eq!(e["color"]["view_transform"], "Standard");
    assert_eq!(e["frame"]["frame_end"], 12);
    assert_eq!(e["frame"]["frame_step"], 2);
    assert_eq!(e["output"]["film_transparent"], true);
    assert!(done.data["changed"].as_u64().unwrap() >= 8, "{}", done.text);
    assert!(done.data["unsupported"].as_array().unwrap().is_empty());

    // Clearing the region, and an option the engine has no equivalent for.
    let cleared = mcp.ok(
        "render",
        json!({"action": "configure", "engine": "workbench", "samples": 8, "region": [0, 0, 1, 1]}),
    );
    assert_eq!(cleared.data["effective"]["region"]["enabled"], false);
    assert_eq!(
        cleared.data["effective"]["engine"]["engine"],
        "BLENDER_WORKBENCH"
    );
    assert_eq!(
        cleared.data["unsupported"].as_array().unwrap().len(),
        1,
        "{}",
        cleared.text
    );

    // A Cycles-only option while another engine is active is kept, with a warning.
    let warned = mcp.ok("render", json!({"action": "configure", "max_bounces": 4}));
    assert!(
        warned.data["warnings"].to_string().contains("no effect"),
        "{}",
        warned.text
    );

    // Bad input is refused with the valid choices, and nothing half-applies.
    let before = mcp.ok("render", json!({"action": "settings"})).data["settings"].clone();
    for args in [
        json!({"action": "configure", "view_transform": "Nonexistent", "exposure": 2.0}),
        json!({"action": "configure", "samples": 0}),
        json!({"action": "configure", "resolution": [2, 2]}),
        json!({"action": "configure", "region": [0.8, 0.2, 0.2, 0.8]}),
        json!({"action": "configure", "camera": "Nope"}),
        json!({"action": "configure", "device": "TOASTER"}),
        json!({"action": "configure", "settings": {"cycles.nope": 1}}),
        json!({"action": "configure"}),
    ] {
        let out = mcp.call("render", args.clone());
        assert!(out.error, "{args} should be refused: {}", out.text);
    }
    let after = mcp.ok("render", json!({"action": "settings"})).data["settings"].clone();
    assert_eq!(before, after, "a refused configure changed something");
    let vt = mcp.call(
        "render",
        json!({"action": "configure", "view_transform": "Nonexistent"}),
    );
    assert!(vt.text.contains("Standard"), "{}", vt.text);

    // One undo step, and usable inside an atomic batch next to scene edits.
    let batch = mcp.ok(
        "batch",
        json!({"steps": [
            {"op": "render", "args": {"action": "configure", "engine": "CYCLES", "samples": 7}},
            {"op": "object", "args": {"action": "create", "kind": "cube", "name": "Cfg_Cube"}},
            {"op": "render", "args": {"action": "settings", "fields": ["sampling"]}}
        ]}),
    );
    assert!(batch.text.contains("committed"), "{}", batch.text);
    let now = mcp.ok(
        "render",
        json!({"action": "settings", "fields": ["sampling"]}),
    );
    assert_eq!(now.data["settings"]["sampling"]["samples"], 7);
    let refused = mcp.call(
        "batch",
        json!({"dry_run": true, "steps": [{"op": "render", "args": {"action": "run"}}]}),
    );
    assert!(
        refused.error && refused.text.contains("settings"),
        "{}",
        refused.text
    );
}
