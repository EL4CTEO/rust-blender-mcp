//! One-call scene setup for good-looking renders: a camera that frames the
//! subject, lights sized to it, a world colour and a ground.

use crate::error::{OpErr, OpResult, invalid};
use crate::ops::look::{V3, angle_dir, bounds, cross, dot, eevee_id, norm, pick_targets};
use crate::ops::nodes;
use crate::ops::util::{assign_material, ensure_collection, remove_orphans, update};
use crate::px::{Obj, Px, bpy, num};
use crate::{kwargs, lookup};
use bmcp_proto::{MaterialArgs, NodeSpec, Reply, StageArgs};
use pyo3::prelude::*;
use serde_json::{Map, Value, json};

const LIGHTS: &[&str] = &["Stage_Key", "Stage_Fill", "Stage_Rim", "Stage_Sun"];

fn add(a: V3, b: V3, k: f64) -> V3 {
    [a[0] + b[0] * k, a[1] + b[1] * k, a[2] + b[2] * k]
}

fn mix(parts: &[(V3, f64)]) -> V3 {
    let mut v = [0.0; 3];
    for (p, k) in parts {
        v = add(v, *p, *k);
    }
    norm(v)
}

/// World matrix of something at pos whose local -Z points at target.
fn look_at<'py>(py: Python<'py>, pos: V3, target: V3) -> PyResult<Obj<'py>> {
    let dir = norm([pos[0] - target[0], pos[1] - target[1], pos[2] - target[2]]);
    let hint = if dir[2].abs() > 0.99 {
        [0.0, 1.0, 0.0]
    } else {
        [0.0, 0.0, 1.0]
    };
    let right = norm(cross(hint, dir));
    let up = cross(dir, right);
    let rows = vec![
        vec![right[0], up[0], dir[0], pos[0]],
        vec![right[1], up[1], dir[1], pos[1]],
        vec![right[2], up[2], dir[2], pos[2]],
        vec![0.0, 0.0, 0.0, 1.0],
    ];
    py.import("mathutils")?.getattr("Matrix")?.call1((rows,))
}

fn remove(py: Python<'_>, names: &[&str]) -> PyResult<()> {
    let objects = bpy(py)?.path("data.objects")?;
    let mut datas = Vec::new();
    for name in names {
        let o = objects.call_method1("get", (*name,))?;
        if o.is_none() {
            continue;
        }
        if let Some(d) = o.opt("data")? {
            datas.push(d);
        }
        objects.call_method("remove", (&o,), Some(&kwargs!(py, "do_unlink" => true)))?;
    }
    remove_orphans(py, datas);
    Ok(())
}

fn place<'py>(py: Python<'py>, name: &str, data: &Obj<'py>) -> PyResult<Obj<'py>> {
    let o = bpy(py)?
        .path("data.objects")?
        .call_method1("new", (name, data))?;
    ensure_collection(py, "Stage")?
        .g("objects")?
        .call_method1("link", (&o,))?;
    Ok(o)
}

fn light<'py>(
    py: Python<'py>,
    name: &str,
    kind: &str,
    pos: V3,
    target: V3,
    energy: f64,
) -> PyResult<Obj<'py>> {
    let data = bpy(py)?
        .path("data.lights")?
        .call_method1("new", (name, kind))?;
    data.setattr("energy", energy)?;
    let o = place(py, name, &data)?;
    o.setattr("matrix_world", look_at(py, pos, target)?)?;
    Ok(data)
}

fn color3(v: &[f64], what: &str) -> Result<[f64; 3], OpErr> {
    if v.len() < 3 {
        return Err(invalid(format!("{what} needs [r, g, b]")));
    }
    Ok([v[0], v[1], v[2]])
}

fn set_world(
    py: Python<'_>,
    color: Option<[f64; 3]>,
    strength: Option<f64>,
) -> Result<String, OpErr> {
    let bpy = bpy(py)?;
    let scene = bpy.path("context.scene")?;
    let world = match scene.opt("world")? {
        Some(w) => w,
        None => {
            let w = bpy.path("data.worlds")?.call_method1("new", ("World",))?;
            scene.setattr("world", &w)?;
            w
        }
    };
    let (tree, label) = nodes::resolve(
        py,
        &format!("world:{}", world.string("name")?),
        true,
        "ShaderNodeTree",
    )?;
    let existing = crate::ops::material::find_node(&tree, "ShaderNodeBackground")?;
    let spec = match (color, existing) {
        (Some(c), _) => {
            // A plain colour replaces whatever lit the world before (an HDRI too).
            tree.g("nodes")?.call_method0("clear")?;
            json!({
                "nodes": [
                    {"id": "Background", "type": "ShaderNodeBackground",
                     "inputs": {"Color": [c[0], c[1], c[2], 1.0], "Strength": strength.unwrap_or(1.0)}},
                    {"id": "World Output", "type": "ShaderNodeOutputWorld"}],
                "links": [["Background", "Background", "World Output", "Surface"]]})
        }
        (None, Some(node)) => {
            json!({"nodes": [{"id": node.string("name")?, "inputs": {"Strength": strength.unwrap_or(1.0)}}]})
        }
        (None, None) => {
            return Err(invalid(
                "the world has no Background node to set the strength of; give a world colour too",
            ));
        }
    };
    let spec: NodeSpec = serde_json::from_value(spec).expect("world spec is valid");
    nodes::apply(py, &tree, &label, &spec, false)?;
    Ok(match color {
        Some(c) => format!(
            "world colour ({}, {}, {}) strength {}",
            num(c[0]),
            num(c[1]),
            num(c[2]),
            num(strength.unwrap_or(1.0))
        ),
        None => format!("world strength {}", num(strength.unwrap_or(1.0))),
    })
}

pub fn run(py: Python<'_>, a: &StageArgs) -> OpResult {
    let staging = a.camera.is_some()
        || a.lighting.is_some()
        || a.world.is_some()
        || a.world_strength.is_some()
        || a.ground.is_some()
        || a.engine.is_some()
        || a.samples.is_some()
        || a.resolution.is_some();
    let Some(action) = &a.viewpoint_action else {
        if !staging {
            return Err(invalid(
                "nothing to do: give camera, lighting, world, ground, engine, samples, resolution or viewpoint_action",
            ));
        }
        return stage(py, a);
    };
    let action = action.trim().to_lowercase();
    if !staging {
        return viewpoints(py, &action, a.viewpoint.as_deref());
    }
    if action == "list" {
        return Err(invalid(
            "viewpoint_action=list only reads: call it without camera, lighting, world, ground, engine, samples or resolution",
        ));
    }
    let staged = stage(py, a)?;
    let mut reply = viewpoints(py, &action, a.viewpoint.as_deref())?;
    reply.text = format!("{}\n{}", staged.text, reply.text);
    Ok(reply)
}

fn stage(py: Python<'_>, a: &StageArgs) -> OpResult {
    let bpy = bpy(py)?;
    let data = bpy.g("data")?;
    let scene = bpy.path("context.scene")?;
    let render = scene.g("render")?;
    let mut done: Vec<String> = Vec::new();

    if let Some(engine) = &a.engine {
        let id = match engine.trim().to_uppercase().as_str() {
            "CYCLES" => "CYCLES",
            "EEVEE" | "BLENDER_EEVEE" | "BLENDER_EEVEE_NEXT" => eevee_id(&render),
            "WORKBENCH" | "BLENDER_WORKBENCH" => "BLENDER_WORKBENCH",
            other => {
                return Err(invalid(format!(
                    "unknown engine '{other}' (CYCLES, BLENDER_EEVEE, BLENDER_WORKBENCH)"
                )));
            }
        };
        render
            .setattr("engine", id)
            .map_err(|_| invalid(format!("{id} is not available in this Blender")))?;
        done.push(format!("engine {id}"));
    }
    if let Some([w, h]) = a.resolution {
        render.setattr("resolution_x", w.max(4))?;
        render.setattr("resolution_y", h.max(4))?;
        render.setattr("resolution_percentage", 100)?;
        done.push(format!("resolution {w}x{h}"));
    }
    if let Some(samples) = a.samples {
        if render.string("engine")? == "CYCLES" {
            scene.g("cycles")?.setattr("samples", samples.max(1))?;
        } else if let Ok(eevee) = scene.g("eevee") {
            let _ = eevee.setattr("taa_render_samples", samples.max(1));
        }
        done.push(format!("{samples} samples"));
    }

    // The subject: named targets, or everything visible that is not stage gear.
    update(py);
    let targets: Vec<Obj<'_>> = if a.targets.is_empty() {
        pick_targets(py, &[])?
            .into_iter()
            .filter(|o| !o.string("name").is_ok_and(|n| n.starts_with("Stage_")))
            .collect()
    } else {
        lookup::objects(py, &a.targets)?
    };
    let needs_subject = a.camera.is_some() || a.lighting.is_some() || a.ground.is_some();
    let subject = bounds(py, &targets)?;
    if needs_subject && subject.is_none() {
        return Err(invalid(
            "nothing to stage: the scene has no visible objects to fit the camera and lights to",
        ));
    }

    if let Some(b) = &subject
        && needs_subject
    {
        let c = b.center();
        let s = b.size();
        let r = ((s[0] * s[0] + s[1] * s[1] + s[2] * s[2]).sqrt() / 2.0).max(1e-3);

        // Direction from the subject towards the viewer.
        let view: V3 = match &a.camera {
            Some(Value::String(name)) => angle_dir(&name.trim().to_lowercase()).ok_or_else(|| {
                invalid(format!(
                    "unknown camera angle '{name}' (iso, iso_back, front, back, left, right, top, or [x, y, z])"
                ))
            })?,
            Some(Value::Array(v)) => {
                let f: Vec<f64> = v.iter().filter_map(|x| x.as_f64()).collect();
                if f.len() != 3 || f.iter().all(|x| x.abs() < 1e-9) {
                    return Err(invalid("camera: a direction needs three numbers, not all zero"));
                }
                norm([f[0], f[1], f[2]])
            }
            Some(_) => return Err(invalid("camera: an angle name or [x, y, z]")),
            None => match scene.opt("camera")? {
                Some(cam) => {
                    let p = crate::ops::util::translation(&cam)?;
                    norm([p[0] - c[0], p[1] - c[1], p[2] - c[2]])
                }
                None => angle_dir("iso").unwrap(),
            },
        };

        if a.camera.is_some() {
            remove(py, &["Stage_Camera"])?;
            let cam = data.g("cameras")?.call_method1("new", ("Stage_Camera",))?;
            let lens = a.lens.unwrap_or(50.0).clamp(1.0, 5000.0);
            cam.setattr("lens", lens)?;
            let sensor = cam.f("sensor_width")?;
            let aspect = render.f("resolution_x")? / render.f("resolution_y")?.max(1.0);
            // Tangents of the half angles across and up the frame.
            let wide = sensor / (2.0 * lens);
            let (tan_x, tan_y) = if aspect >= 1.0 {
                (wide, wide / aspect)
            } else {
                (wide * aspect, wide)
            };
            // The closest distance from which every corner of the bounds is in frame.
            let hint = if view[2].abs() > 0.99 {
                [0.0, 1.0, 0.0]
            } else {
                [0.0, 0.0, 1.0]
            };
            let right = norm(cross(hint, view));
            let up = cross(view, right);
            let mut dist: f64 = 0.0;
            for corner in &b.corners {
                let rel = [corner[0] - c[0], corner[1] - c[1], corner[2] - c[2]];
                let depth = dot(rel, view);
                dist = dist
                    .max(depth + dot(rel, right).abs() / tan_x)
                    .max(depth + dot(rel, up).abs() / tan_y);
            }
            let dist = (dist * 1.1).max(r * 0.2 + 0.05);
            cam.setattr("clip_start", ((dist - r) * 0.05).clamp(0.001, 0.1))?;
            cam.setattr("clip_end", ((dist + r) * 4.0).max(100.0))?;
            let o = place(py, "Stage_Camera", &cam)?;
            o.setattr("matrix_world", look_at(py, add(c, view, dist), c)?)?;
            scene.setattr("camera", &o)?;
            done.push(format!(
                "camera Stage_Camera ({} mm) {} from the subject",
                num(lens),
                num(dist)
            ));
        }

        if let Some(lighting) = &a.lighting {
            remove(py, LIGHTS)?;
            let up = [0.0, 0.0, 1.0];
            let side = if view[2].abs() > 0.99 {
                [1.0, 0.0, 0.0]
            } else {
                norm(cross(up, view))
            };
            let d = (r * 3.0).max(1.0);
            let power = (d / 4.0).powi(2);
            let key_dir = mix(&[(view, 0.6), (side, 0.8), (up, 0.7)]);
            match lighting.trim().to_lowercase().as_str() {
                "studio" | "three_point" => {
                    let key = light(
                        py,
                        "Stage_Key",
                        "AREA",
                        add(c, key_dir, d),
                        c,
                        450.0 * power,
                    )?;
                    key.setattr("size", (r * 1.5).max(0.3))?;
                    let fill_dir = mix(&[(view, 0.7), (side, -0.9), (up, 0.15)]);
                    let fill = light(
                        py,
                        "Stage_Fill",
                        "AREA",
                        add(c, fill_dir, d),
                        c,
                        130.0 * power,
                    )?;
                    fill.setattr("size", (r * 3.0).max(0.6))?;
                    let rim_dir = mix(&[(view, -0.9), (side, -0.35), (up, 0.8)]);
                    let rim = light(
                        py,
                        "Stage_Rim",
                        "AREA",
                        add(c, rim_dir, d),
                        c,
                        350.0 * power,
                    )?;
                    rim.setattr("size", (r * 1.5).max(0.3))?;
                    done.push("studio lights (Stage_Key, Stage_Fill, Stage_Rim)".into());
                }
                "sun" | "outdoor" => {
                    let sun = light(py, "Stage_Sun", "SUN", add(c, key_dir, d), c, 3.5)?;
                    sun.setattr("angle", 3.0f64.to_radians())?;
                    done.push("sun light (Stage_Sun)".into());
                    if a.world.is_none() {
                        done.push(set_world(
                            py,
                            Some([0.55, 0.7, 1.0]),
                            Some(a.world_strength.unwrap_or(0.6)),
                        )?);
                    }
                }
                "none" => done.push("stage lights removed".into()),
                other => {
                    return Err(invalid(format!(
                        "unknown lighting '{other}' (studio, sun, none)"
                    )));
                }
            }
        }

        if let Some(ground) = &a.ground {
            remove(py, &["Stage_Ground"])?;
            let kind = ground.trim().to_lowercase();
            match kind.as_str() {
                "plane" | "shadow_catcher" => {
                    let half = (r * 20.0).max(10.0) / 2.0;
                    let mesh = data.g("meshes")?.call_method1("new", ("Stage_Ground",))?;
                    let verts = vec![
                        (-half, -half, 0.0),
                        (half, -half, 0.0),
                        (half, half, 0.0),
                        (-half, half, 0.0),
                    ];
                    mesh.call_method1(
                        "from_pydata",
                        (verts, Vec::<(i32, i32)>::new(), vec![(0, 1, 2, 3)]),
                    )?;
                    mesh.call_method0("update")?;
                    let o = place(py, "Stage_Ground", &mesh)?;
                    o.setattr("location", vec![c[0], c[1], b.min[2]])?;
                    if kind == "plane" {
                        crate::ops::material::run(
                            py,
                            &MaterialArgs {
                                name: Some("Stage_Ground".into()),
                                base_color: Some(vec![0.35, 0.35, 0.35]),
                                roughness: Some(0.7),
                                ..Default::default()
                            },
                        )?;
                        let m = lookup::by_name(&data.g("materials")?, "material", "Stage_Ground")?;
                        assign_material(&o, &m, None)?;
                        done.push(format!("ground plane at Z={}", num(b.min[2])));
                    } else {
                        o.setattr("is_shadow_catcher", true)?;
                        render.setattr("film_transparent", true)?;
                        done.push(format!(
                            "shadow catcher at Z={} with a transparent background (Cycles only)",
                            num(b.min[2])
                        ));
                    }
                }
                "none" => done.push("ground removed".into()),
                other => {
                    return Err(invalid(format!(
                        "unknown ground '{other}' (plane, shadow_catcher, none)"
                    )));
                }
            }
        }
    }

    let sun_set_world = a.world.is_none()
        && a.lighting
            .as_deref()
            .is_some_and(|l| matches!(l.trim().to_lowercase().as_str(), "sun" | "outdoor"));
    if a.world.is_some() || (a.world_strength.is_some() && !sun_set_world) {
        let color = match &a.world {
            Some(c) => Some(color3(c, "world")?),
            None => None,
        };
        done.push(set_world(py, color, a.world_strength)?);
    }
    update(py);
    Ok(Reply::text(format!("Staged: {}.", done.join("; "))))
}

/// Scene custom property holding the saved viewpoints as a JSON object
/// keyed by name.
const VIEWPOINTS: &str = "_bmcp_viewpoints";

fn read_viewpoints(scene: &Obj<'_>) -> Result<Map<String, Value>, OpErr> {
    let raw = scene.call_method1("get", (VIEWPOINTS,))?;
    if raw.is_none() {
        return Ok(Map::new());
    }
    let text: String = raw.extract().map_err(|_| {
        invalid(format!(
            "the scene property {VIEWPOINTS} is not a JSON string; remove or fix it"
        ))
    })?;
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(invalid(format!(
            "the scene property {VIEWPOINTS} is not a JSON object; remove or fix it"
        ))),
    }
}

fn write_viewpoints(scene: &Obj<'_>, map: &Map<String, Value>) -> PyResult<()> {
    if map.is_empty() {
        if scene.call_method1("get", (VIEWPOINTS,))?.is_none() {
            return Ok(());
        }
        return scene.del_item(VIEWPOINTS);
    }
    scene.set_item(
        VIEWPOINTS,
        serde_json::to_string(map).expect("viewpoints serialise"),
    )
}

fn names_of(map: &Map<String, Value>) -> String {
    if map.is_empty() {
        "none saved".into()
    } else {
        map.keys().cloned().collect::<Vec<_>>().join(", ")
    }
}

/// Everything a viewpoint restores, read from the scene camera and render
/// settings. Floats are kept at full precision so a load is exact.
fn capture(scene: &Obj<'_>) -> Result<Value, OpErr> {
    let cam = scene.opt("camera")?.ok_or_else(|| {
        invalid(
            "the scene has no camera to save; set one first (stage camera=... or set scene camera)",
        )
    })?;
    let render = scene.g("render")?;
    let view = scene.g("view_settings")?;
    let matrix: Vec<Vec<f64>> = cam.g("matrix_world")?.extract()?;
    let mut vp = json!({
        "camera": cam.string("name")?,
        "matrix_world": matrix,
        "resolution_x": render.i("resolution_x")?,
        "resolution_y": render.i("resolution_y")?,
        "resolution_percentage": render.i("resolution_percentage")?,
        "view_settings": {
            "view_transform": view.string("view_transform")?,
            "look": view.string("look")?,
            "exposure": view.f("exposure")?,
        },
    });
    if cam.string("type")? == "CAMERA" {
        let data = cam.g("data")?;
        let dof = data.g("dof")?;
        for key in ["type", "sensor_fit"] {
            vp[key] = json!(data.string(key)?);
        }
        for key in [
            "lens",
            "ortho_scale",
            "sensor_width",
            "sensor_height",
            "shift_x",
            "shift_y",
            "clip_start",
            "clip_end",
        ] {
            vp[key] = json!(data.f(key)?);
        }
        vp["dof"] = json!({
            "use_dof": dof.b("use_dof")?,
            "focus_distance": dof.f("focus_distance")?,
            "aperture_fstop": dof.f("aperture_fstop")?,
        });
    }
    Ok(vp)
}

/// Puts a captured viewpoint back. Returns what could not be restored.
fn restore(py: Python<'_>, scene: &Obj<'_>, vp: &Value) -> Result<Vec<String>, OpErr> {
    let mut skipped = Vec::new();
    let cam_name = vp["camera"]
        .as_str()
        .ok_or_else(|| invalid("the saved viewpoint has no camera"))?;
    let cam = lookup::object(py, cam_name).map_err(|_| {
        invalid(format!(
            "the viewpoint's camera '{cam_name}' no longer exists; save the viewpoint again"
        ))
    })?;
    scene.setattr("camera", &cam)?;
    let matrix: Vec<Vec<f64>> = serde_json::from_value(vp["matrix_world"].clone())
        .map_err(|_| invalid("the saved viewpoint has no valid matrix_world"))?;
    let matrix = py
        .import("mathutils")?
        .getattr("Matrix")?
        .call1((matrix,))?;
    cam.setattr("matrix_world", matrix)?;

    if cam.string("type")? == "CAMERA" {
        let data = cam.g("data")?;
        for key in ["type", "sensor_fit"] {
            if let Some(v) = vp[key].as_str() {
                data.setattr(key, v)?;
            }
        }
        for key in [
            "lens",
            "ortho_scale",
            "sensor_width",
            "sensor_height",
            "shift_x",
            "shift_y",
            "clip_start",
            "clip_end",
        ] {
            if let Some(v) = vp[key].as_f64() {
                data.setattr(key, v)?;
            }
        }
        let dof = data.g("dof")?;
        if let Some(v) = vp["dof"]["use_dof"].as_bool() {
            dof.setattr("use_dof", v)?;
        }
        for key in ["focus_distance", "aperture_fstop"] {
            if let Some(v) = vp["dof"][key].as_f64() {
                dof.setattr(key, v)?;
            }
        }
    }

    let render = scene.g("render")?;
    for key in ["resolution_x", "resolution_y", "resolution_percentage"] {
        if let Some(v) = vp[key].as_i64() {
            render.setattr(key, v)?;
        }
    }
    let view = scene.g("view_settings")?;
    // The look depends on the view transform, so set the transform first.
    for key in ["view_transform", "look"] {
        if let Some(v) = vp["view_settings"][key].as_str()
            && view.setattr(key, v).is_err()
        {
            skipped.push(format!(
                "{key} '{v}' (not available in this colour configuration)"
            ));
        }
    }
    if let Some(v) = vp["view_settings"]["exposure"].as_f64() {
        view.setattr("exposure", v)?;
    }
    update(py);
    Ok(skipped)
}

fn summary(name: &str, vp: &Value) -> String {
    let m = &vp["matrix_world"];
    let at = |r: usize| m[r][3].as_f64().map(num).unwrap_or_else(|| "?".into());
    let mut s = format!(
        "{name}: camera {} at ({}, {}, {})",
        vp["camera"].as_str().unwrap_or("?"),
        at(0),
        at(1),
        at(2)
    );
    if let Some(lens) = vp["lens"].as_f64() {
        s.push_str(&format!(" {} mm", num(lens)));
    }
    s.push_str(&format!(
        " {}x{} {} exposure {}",
        vp["resolution_x"],
        vp["resolution_y"],
        vp["view_settings"]["view_transform"]
            .as_str()
            .unwrap_or("?"),
        vp["view_settings"]["exposure"]
            .as_f64()
            .map(num)
            .unwrap_or_else(|| "?".into())
    ));
    s
}

/// stage with viewpoint_action: save, load, list or delete.
fn viewpoints(py: Python<'_>, action: &str, name: Option<&str>) -> OpResult {
    let scene = bpy(py)?.path("context.scene")?;
    let mut map = read_viewpoints(&scene)?;
    let need_name = || {
        name.map(str::trim)
            .filter(|n| !n.is_empty())
            .ok_or_else(|| {
                invalid(format!(
                    "viewpoint_action={action} needs viewpoint (a name)"
                ))
            })
    };
    let text = match action {
        "list" => {
            if map.is_empty() {
                "No saved viewpoints.".to_string()
            } else {
                let lines: Vec<String> = map.iter().map(|(n, vp)| summary(n, vp)).collect();
                format!("{} saved viewpoint(s):\n{}", map.len(), lines.join("\n"))
            }
        }
        "save" => {
            let name = need_name()?;
            let vp = capture(&scene)?;
            let replaced = map.insert(name.to_string(), vp.clone()).is_some();
            write_viewpoints(&scene, &map)?;
            format!(
                "{} viewpoint {}.",
                if replaced { "Replaced" } else { "Saved" },
                summary(name, &vp)
            )
        }
        "load" => {
            let name = need_name()?;
            let vp = map
                .get(name)
                .cloned()
                .ok_or_else(|| invalid(format!("no viewpoint '{name}' ({})", names_of(&map))))?;
            let skipped = restore(py, &scene, &vp)?;
            let mut text = format!("Loaded viewpoint {}.", summary(name, &vp));
            if !skipped.is_empty() {
                text.push_str(&format!(" Not restored: {}.", skipped.join("; ")));
            }
            let data = json!({"viewpoint": name, "saved": vp, "skipped": skipped});
            return Ok(Reply {
                text,
                data: Some(data),
                ..Default::default()
            });
        }
        "delete" => {
            let name = need_name()?;
            if map.remove(name).is_none() {
                return Err(invalid(format!(
                    "no viewpoint '{name}' ({})",
                    names_of(&map)
                )));
            }
            write_viewpoints(&scene, &map)?;
            format!("Deleted viewpoint {name}. Left: {}.", names_of(&map))
        }
        other => {
            return Err(invalid(format!(
                "unknown viewpoint_action '{other}' (save, load, list, delete)"
            )));
        }
    };
    Ok(Reply {
        text,
        data: Some(json!({"viewpoints": Value::Object(map)})),
        ..Default::default()
    })
}
