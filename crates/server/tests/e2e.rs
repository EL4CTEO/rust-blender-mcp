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
