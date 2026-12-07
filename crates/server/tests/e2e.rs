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
        "docs",
        "look",
        "render",
        "mesh_get",
        "mesh_set",
        "check",
        "nodes",
        "export",
        "import",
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
        "mesh_set",
        json!({"object": "E2E_Pyramid", "verts": [[0,0,0],[1,0,0],[1,1,0],[0,1,0],[0.5,0.5,1]], "faces": [[0,3,2,1],[0,1,4],[1,2,4],[2,3,4],[3,0,4]]}),
    );
    assert!(
        made.text.contains("Created mesh E2E_Pyramid") && made.text.contains("+ E2E_Pyramid"),
        "{}",
        made.text
    );

    // The analysis sees a closed, correctly wound solid.
    let checked = mcp.ok(
        "check",
        json!({"objects": ["E2E_Pyramid"], "profile": "print"}),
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
    let doc = mcp.ok("docs", json!({"query": "mesh.bevel"}));
    assert!(doc.text.contains("offset"), "{}", doc.text);

    // Out to disk and back.
    let path = std::env::temp_dir().join(format!("bmcp_e2e_{}.glb", std::process::id()));
    let path_s = path.to_string_lossy().replace('\\', "/");
    mcp.ok("exec", json!({"code": "D.objects.new('E2E_Unlinked', None)\nC.view_layer.objects.active = D.objects['Cube']\nD.objects['Cube'].select_set(True)"}));
    let selection = json!({"code": "(C.view_layer.objects.active.name, sorted(o.name for o in C.selected_objects))", "read_only": true});
    let before = mcp.ok("exec", selection.clone());
    let failed_export = mcp.call(
        "export",
        json!({"path": path_s, "objects": ["E2E_Pyramid", "E2E_Unlinked"]}),
    );
    assert!(
        failed_export.error && failed_export.text.contains("view layer"),
        "{}",
        failed_export.text
    );
    assert_eq!(mcp.ok("exec", selection).text, before.text);

    let exported = mcp.ok(
        "export",
        json!({"path": path_s, "objects": ["E2E_Pyr*", "E2E_Pyramid"], "preset": "godot"}),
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
    let imported = mcp.ok("import", json!({"path": path_s}));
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
        &mcp.ok("check", json!({"objects": ["E2E_Box"], "profile": "print"})),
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
