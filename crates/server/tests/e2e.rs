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
