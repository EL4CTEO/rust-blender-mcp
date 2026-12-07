//! Object-level operations: create, place, organise and remove objects
//! without writing a script.

use crate::error::{OpErr, OpResult, invalid};
use crate::ops::io::{call_op, op_kwargs};
use crate::ops::look::bounds;
use crate::ops::measure::{Surfaces, clearance, depsgraph, j3, r6, tilt_deg, unit, world_points};
use crate::ops::util::{
    assign_material, ensure_collection, matrix, move_to_collection, object_mode, rad,
    remove_orphans, select_only, set_parent, update,
};
use crate::px::{Obj, Px, bpy, foreach_get_f32, foreach_set_f32, num};
use crate::rna::{assign, floats};
use crate::{kwargs, lookup};
use bmcp_proto::{ObjectAction, ObjectArgs, Reply};
use pyo3::prelude::*;
use serde_json::{Map, Value, json};

/// kind, add operator, fixed operator argument.
type Kind = (
    &'static str,
    &'static str,
    Option<(&'static str, &'static str)>,
);

const KINDS: &[Kind] = &[
    ("cube", "mesh.primitive_cube_add", None),
    ("plane", "mesh.primitive_plane_add", None),
    ("circle", "mesh.primitive_circle_add", None),
    ("sphere", "mesh.primitive_uv_sphere_add", None),
    ("uv_sphere", "mesh.primitive_uv_sphere_add", None),
    ("ico_sphere", "mesh.primitive_ico_sphere_add", None),
    ("cylinder", "mesh.primitive_cylinder_add", None),
    ("cone", "mesh.primitive_cone_add", None),
    ("torus", "mesh.primitive_torus_add", None),
    ("grid", "mesh.primitive_grid_add", None),
    ("monkey", "mesh.primitive_monkey_add", None),
    ("empty", "object.empty_add", None),
    ("camera", "object.camera_add", None),
    ("light", "object.light_add", Some(("type", "POINT"))),
    ("point", "object.light_add", Some(("type", "POINT"))),
    ("sun", "object.light_add", Some(("type", "SUN"))),
    ("spot", "object.light_add", Some(("type", "SPOT"))),
    ("area", "object.light_add", Some(("type", "AREA"))),
    ("text", "object.text_add", None),
    ("curve", "curve.primitive_bezier_curve_add", None),
    ("armature", "object.armature_add", None),
];

fn v3(v: &[f64]) -> String {
    format!(
        "({})",
        v.iter().map(|x| num(*x)).collect::<Vec<_>>().join(", ")
    )
}

fn names(objs: &[Obj<'_>]) -> String {
    objs.iter()
        .filter_map(|o| o.string("name").ok())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Applies the location, rotation and scale arguments to one object.
fn place(o: &Obj<'_>, a: &ObjectArgs, relative: bool) -> PyResult<()> {
    if let Some(l) = a.location {
        let cur = floats(&o.g("location")?).unwrap_or_else(|| vec![0.0; 3]);
        let v: Vec<f64> = (0..3)
            .map(|i| if relative { cur[i] + l[i] } else { l[i] })
            .collect();
        o.setattr("location", v)?;
    }
    if let Some(r) = a.rotation {
        if !matches!(
            o.string("rotation_mode")?.as_str(),
            "XYZ" | "XZY" | "YXZ" | "YZX" | "ZXY" | "ZYX"
        ) {
            o.setattr("rotation_mode", "XYZ")?;
        }
        let cur = floats(&o.g("rotation_euler")?).unwrap_or_else(|| vec![0.0; 3]);
        let v: Vec<f64> = (0..3)
            .map(|i| {
                if relative {
                    cur[i] + rad(r[i])
                } else {
                    rad(r[i])
                }
            })
            .collect();
        o.setattr("rotation_euler", v)?;
    }
    if let Some(s) = a.scale {
        let cur = floats(&o.g("scale")?).unwrap_or_else(|| vec![1.0; 3]);
        let v: Vec<f64> = (0..3)
            .map(|i| if relative { cur[i] * s[i] } else { s[i] })
            .collect();
        o.setattr("scale", v)?;
    }
    Ok(())
}

fn describe(o: &Obj<'_>) -> PyResult<String> {
    let loc = floats(&o.g("location")?).unwrap_or_default();
    let rot: Vec<f64> = floats(&o.g("rotation_euler")?)
        .unwrap_or_default()
        .iter()
        .map(|r| r.to_degrees())
        .collect();
    let scale = floats(&o.g("scale")?).unwrap_or_default();
    let mut s = format!("{}: loc {}", o.string("name")?, v3(&loc));
    if rot.iter().any(|r| r.abs() > 1e-4) {
        s.push_str(&format!(" rot {} deg", v3(&rot)));
    }
    if scale.iter().any(|v| (v - 1.0).abs() > 1e-5) {
        s.push_str(&format!(" scale {}", v3(&scale)));
    }
    Ok(s)
}

fn create(py: Python<'_>, a: &ObjectArgs) -> OpResult {
    let kind = a
        .kind
        .as_deref()
        .map(|k| k.trim().to_lowercase().replace([' ', '-'], "_"))
        .ok_or_else(|| invalid("create needs a kind (cube, sphere, camera, sun, ...)"))?;
    let Some((_, op_path, fixed)) = KINDS.iter().find(|(k, _, _)| *k == kind) else {
        let known: Vec<&str> = KINDS.iter().map(|(k, _, _)| *k).collect();
        return Err(invalid(format!(
            "unknown kind '{kind}'. Kinds: {}",
            known.join(", ")
        )));
    };
    object_mode(py)?;
    let bpy = bpy(py)?;
    let data = bpy.g("data")?;
    // Fail on bad references before anything is created.
    let parent = match a.parent.as_deref().filter(|p| !p.is_empty()) {
        Some(p) => Some(lookup::object(py, p)?),
        None => None,
    };
    let material = match &a.material {
        Some(m) => Some(lookup::by_name(&data.g("materials")?, "material", m)?),
        None => None,
    };
    let op = bpy.g("ops")?.path(op_path)?;
    let op_props = op.call_method0("get_rna_type")?.g("properties")?;
    let has = |k: &str| -> PyResult<bool> { Ok(!op_props.call_method1("get", (k,))?.is_none()) };

    let mut for_op = Map::new();
    let mut for_data = Map::new();
    for (k, v) in &a.options {
        if has(k)? {
            for_op.insert(k.clone(), v.clone());
        } else {
            for_data.insert(k.clone(), v.clone());
        }
    }
    let mut base = Map::new();
    if let Some((k, v)) = fixed {
        base.insert((*k).into(), json!(v));
    }
    if let Some(l) = a.location {
        base.insert("location".into(), json!(l));
    }
    if let Some(r) = a.rotation {
        base.insert("rotation".into(), json!([rad(r[0]), rad(r[1]), rad(r[2])]));
    }
    if let Some(s) = a.scale {
        base.insert("scale".into(), json!(s));
    }
    let objects = bpy.path("context.view_layer.objects")?;
    let before = bpy.path("data.objects")?.len()?;
    let kw = op_kwargs(py, &op, &base, &for_op)?;
    call_op(py, op_path, &kw)?;
    let o = objects.g("active")?;
    if o.is_none() || bpy.path("data.objects")?.len()? <= before {
        return Err(invalid(format!("bpy.ops.{op_path} created no object")));
    }
    if let Some(s) = a.scale
        && !has("scale")?
    {
        o.setattr("scale", s.to_vec())?;
    }
    if let Some(name) = &a.name {
        o.setattr("name", name)?;
        if let Some(d) = o.opt("data")? {
            d.setattr("name", name)?;
        }
    }
    for (k, v) in &for_data {
        let target = match o.opt("data")? {
            Some(d)
                if !d
                    .path("bl_rna.properties")?
                    .call_method1("get", (k.as_str(),))?
                    .is_none() =>
            {
                d
            }
            _ if !o
                .path("bl_rna.properties")?
                .call_method1("get", (k.as_str(),))?
                .is_none() =>
            {
                o.clone()
            }
            _ => {
                let known: Vec<String> = op_props
                    .each()?
                    .iter()
                    .filter_map(|p| p.string("identifier").ok())
                    .filter(|i| i != "rna_type")
                    .collect();
                return Err(invalid(format!(
                    "'{k}' is neither an option of bpy.ops.{op_path} ({}) nor a property of the new {}",
                    known.join(", "),
                    o.string("type")?.to_lowercase()
                )));
            }
        };
        assign(py, &target, k, v)?;
    }
    if let Some(c) = &a.collection {
        move_to_collection(&o, &ensure_collection(py, c)?)?;
    }
    if let Some(p) = &parent {
        update(py);
        set_parent(&o, Some(p))?;
    }
    if let Some(m) = &material {
        assign_material(&o, m, None)?;
    }
    update(py);
    let dims = floats(&o.g("dimensions")?).unwrap_or_default();
    let size = if dims.iter().any(|d| *d > 0.0) {
        format!(
            ", size {}",
            dims.iter().map(|d| num(*d)).collect::<Vec<_>>().join(" x ")
        )
    } else {
        String::new()
    };
    Ok(Reply::text(format!(
        "Created {} '{}' at {}{size}.",
        o.string("type")?.to_lowercase(),
        o.string("name")?,
        v3(&floats(&o.g("location")?).unwrap_or_default())
    )))
}

fn duplicate(py: Python<'_>, a: &ObjectArgs, objs: &[Obj<'_>]) -> OpResult {
    let scene_coll = bpy(py)?.path("context.scene.collection")?;
    let target = match &a.collection {
        Some(c) => Some(ensure_collection(py, c)?),
        None => None,
    };
    let mut made = Vec::new();
    for o in objs {
        let copy = o.call_method0("copy")?;
        if !a.linked
            && let Some(d) = o.opt("data")?
        {
            copy.setattr("data", d.call_method0("copy")?)?;
        }
        match &target {
            Some(c) => c.g("objects")?.call_method1("link", (&copy,))?,
            None => {
                let colls = o.g("users_collection")?.each()?;
                if colls.is_empty() {
                    scene_coll.g("objects")?.call_method1("link", (&copy,))?;
                }
                for c in colls {
                    c.g("objects")?.call_method1("link", (&copy,))?;
                }
                copy.clone()
            }
        };
        if let Some(name) = &a.name {
            copy.setattr("name", name)?;
        }
        place(&copy, a, a.relative)?;
        made.push(copy);
    }
    update(py);
    let lines: Vec<String> = made.iter().map(describe).collect::<PyResult<_>>()?;
    Ok(Reply::text(format!(
        "Duplicated {} object(s){}:\n{}",
        made.len(),
        if a.linked { " sharing their data" } else { "" },
        lines.join("\n")
    )))
}

fn delete(py: Python<'_>, objs: &[Obj<'_>]) -> OpResult {
    update(py);
    let bpy = bpy(py)?;
    let doomed: Vec<String> = objs
        .iter()
        .map(|o| o.string("name"))
        .collect::<PyResult<_>>()?;
    // Children that survive keep their place in the world.
    let mut orphans = Vec::new();
    for o in objs {
        for child in o.g("children")?.each()? {
            if !doomed.contains(&child.string("name")?) {
                let world = child.g("matrix_world")?.call_method0("copy")?;
                orphans.push((child, world));
            }
        }
    }
    let mut datas = Vec::new();
    let coll = bpy.path("data.objects")?;
    for o in objs {
        if let Some(d) = o.opt("data")? {
            datas.push(d);
        }
        coll.call_method("remove", (o,), Some(&kwargs!(py, "do_unlink" => true)))?;
    }
    for (child, world) in &orphans {
        child.setattr("matrix_world", world)?;
    }
    remove_orphans(py, datas);
    let mut text = format!("Deleted {} object(s): {}.", doomed.len(), doomed.join(", "));
    if !orphans.is_empty() {
        text.push_str(&format!(
            " {} child object(s) were unparented and kept in place.",
            orphans.len()
        ));
    }
    Ok(Reply::text(text))
}

fn origin(py: Python<'_>, a: &ObjectArgs, objs: &[Obj<'_>]) -> OpResult {
    let how = a.origin.clone().unwrap_or_else(|| json!("geometry"));
    object_mode(py)?;
    update(py);
    let cursor = bpy(py)?.path("context.scene.cursor")?;
    let saved = cursor.g("location")?.call_method0("copy")?;
    let mut lines = Vec::new();
    let run = |lines: &mut Vec<String>| -> Result<(), OpErr> {
        for o in objs {
            let mut op_type = "ORIGIN_CURSOR";
            let point: Option<[f64; 3]> = match &how {
                Value::Array(v) if v.len() == 3 => {
                    let f: Vec<f64> = v.iter().filter_map(|x| x.as_f64()).collect();
                    if f.len() != 3 {
                        return Err(invalid("origin: expected three numbers"));
                    }
                    Some([f[0], f[1], f[2]])
                }
                Value::String(s) => match s.to_lowercase().as_str() {
                    "cursor" => None,
                    "center_of_mass" | "mass" => {
                        op_type = "ORIGIN_CENTER_OF_MASS";
                        None
                    }
                    which @ ("geometry" | "center" | "bottom") => {
                        let b = bounds(py, std::slice::from_ref(o))?.ok_or_else(|| {
                            invalid(format!(
                                "'{}' has no bounds",
                                o.string("name").unwrap_or_default()
                            ))
                        })?;
                        let c = b.center();
                        Some(if which == "bottom" {
                            [c[0], c[1], b.min[2]]
                        } else {
                            c
                        })
                    }
                    other => {
                        return Err(invalid(format!(
                            "unknown origin '{other}' (geometry, bottom, center_of_mass, cursor or [x, y, z])"
                        )));
                    }
                },
                _ => return Err(invalid("origin: a name or [x, y, z]")),
            };
            if let Some(p) = point {
                cursor.setattr("location", p.to_vec())?;
            }
            let sel = select_only(py, std::slice::from_ref(o))?;
            let res = call_op(py, "object.origin_set", &kwargs!(py, "type" => op_type));
            sel.restore();
            res?;
            update(py);
            lines.push(format!(
                "{}: origin at {}",
                o.string("name")?,
                v3(&crate::ops::util::translation(o)?)
            ));
        }
        Ok(())
    };
    let result = run(&mut lines);
    let _ = cursor.setattr("location", saved);
    result?;
    Ok(Reply::text(lines.join("\n")))
}

fn drop_down(py: Python<'_>, objs: &[Obj<'_>]) -> OpResult {
    let bpy = bpy(py)?;
    let scene = bpy.path("context.scene")?;
    let matrix_type = py.import("mathutils")?.getattr("Matrix")?;
    let mut lines = Vec::new();
    for o in objs {
        update(py);
        let name = o.string("name")?;
        let Some(b) = bounds(py, std::slice::from_ref(o))? else {
            lines.push(format!("{name}: no bounds, left alone"));
            continue;
        };
        let depsgraph = bpy
            .path("context")?
            .call_method0("evaluated_depsgraph_get")?;
        let (c, z) = (b.center(), b.min[2] - 1e-4);
        let (hx, hy) = ((b.max[0] - b.min[0]) * 0.4, (b.max[1] - b.min[1]) * 0.4);
        let mut best: Option<(f64, String)> = None;
        for (dx, dy) in [(0.0, 0.0), (hx, hy), (-hx, hy), (hx, -hy), (-hx, -hy)] {
            let hit = scene.call_method1(
                "ray_cast",
                (
                    &depsgraph,
                    vec![c[0] + dx, c[1] + dy, z],
                    vec![0.0, 0.0, -1.0],
                ),
            )?;
            if !hit.get_item(0)?.is_truthy()? {
                continue;
            }
            let at: Vec<f64> = hit.get_item(1)?.extract()?;
            let on = hit.get_item(4)?.string("name").unwrap_or_default();
            let d = z - at[2];
            if best.as_ref().is_none_or(|(bd, _)| d < *bd) {
                best = Some((d, on));
            }
        }
        let (dist, onto) = match best {
            Some((d, on)) => (d + 1e-4, format!("onto {on}")),
            None if b.min[2] > 1e-6 => (b.min[2], "onto Z=0 (nothing below)".into()),
            None => {
                lines.push(format!(
                    "{name}: nothing below and already at or under Z=0, left alone"
                ));
                continue;
            }
        };
        let mut m = matrix(o)?;
        m[2][3] -= dist;
        o.setattr("matrix_world", matrix_type.call1((m,))?)?;
        lines.push(format!("{name}: lowered {} {onto}", num(dist)));
    }
    update(py);
    Ok(Reply::text(lines.join("\n")))
}

fn apply(m: &[Vec<f64>], p: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|r| m[r][0] * p[0] + m[r][1] * p[1] + m[r][2] * p[2] + m[r][3])
}

/// Moves an object vertically in world space.
fn lift(py: Python<'_>, o: &Obj<'_>, dz: f64) -> PyResult<()> {
    let mut m = matrix(o)?;
    m[2][3] += dz;
    let matrix_type = py.import("mathutils")?.getattr("Matrix")?;
    o.setattr("matrix_world", matrix_type.call1((m,))?)
}

/// Turns an object about its origin so its local +Z follows normal.
fn align_to(py: Python<'_>, o: &Obj<'_>, normal: [f64; 3]) -> Result<(), OpErr> {
    let up = if normal[2] < 0.0 {
        normal.map(|c| -c)
    } else {
        normal
    };
    let n = unit(up, "the surface normal")?;
    let mu = py.import("mathutils")?;
    let vector = mu.getattr("Vector")?;
    let locals = pyo3::types::PyDict::new(py);
    locals.set_item("Matrix", mu.getattr("Matrix")?)?;
    locals.set_item("Vector", &vector)?;
    locals.set_item("M", o.g("matrix_world")?)?;
    locals.set_item("n", vector.call1((n.to_vec(),))?)?;
    let m = py.eval(
        c"Matrix.Translation(M.translation) @ (M.to_3x3() @ Vector((0, 0, 1))).rotation_difference(n).to_matrix().to_4x4() @ Matrix.Translation(-M.translation) @ M",
        Some(&locals),
        None,
    )?;
    o.setattr("matrix_world", m)?;
    update(py);
    Ok(())
}

/// Every vertex follows the surface straight down, keeping its height above
/// the object's lowest vertex. Returns (moved, without surface below).
fn project_vertices(
    o: &Obj<'_>,
    surf: &Surfaces<'_>,
    offset: f64,
) -> Result<(usize, usize), OpErr> {
    let name = o.string("name")?;
    if o.string("type")? != "MESH" {
        return Err(invalid(format!(
            "'{name}' is a {}: vertex_project needs a mesh (object action=convert turns it into one)",
            o.string("type")?.to_lowercase()
        )));
    }
    let mut data = o.g("data")?;
    if data.opt("shape_keys")?.is_some() {
        return Err(invalid(format!(
            "'{name}' has shape keys: vertex_project would only move the basis; use a rigid mode"
        )));
    }
    if data.i("users")? > 1 {
        data = data.call_method0("copy")?;
        o.setattr("data", &data)?;
    }
    let verts = data.g("vertices")?;
    let n = verts.len()?;
    let co = foreach_get_f32(&verts, "co", n * 3)?;
    let m = matrix(o)?;
    let inv: Vec<Vec<f64>> = o
        .g("matrix_world")?
        .call_method0("inverted")
        .map_err(|_| invalid(format!("'{name}' has a zero scale and cannot be projected")))?
        .extract()?;
    let world: Vec<[f64; 3]> = co
        .as_chunks::<3>()
        .0
        .iter()
        .map(|c| apply(&m, c.map(f64::from)))
        .collect();
    let bottom = world.iter().map(|p| p[2]).fold(f64::MAX, f64::min);
    let mut out = co.clone();
    let (mut moved, mut missing) = (0, 0);
    for (i, p) in world.iter().enumerate() {
        let Some(h) = surf.below(p[0], p[1])? else {
            missing += 1;
            continue;
        };
        let local = apply(&inv, [p[0], p[1], h.point[2] + offset + (p[2] - bottom)]);
        for k in 0..3 {
            out[i * 3 + k] = local[k] as f32;
        }
        moved += 1;
    }
    foreach_set_f32(&verts, "co", &out)?;
    data.call_method0("update")?;
    Ok((moved, missing))
}

fn drape(py: Python<'_>, a: &ObjectArgs, objs: &[Obj<'_>]) -> OpResult {
    if a.surface.is_empty() {
        return Err(invalid(
            "drape needs surface: the objects to rest on, such as [\"Ground\"]",
        ));
    }
    let mode = a
        .mode
        .as_deref()
        .unwrap_or("rigid_origin")
        .trim()
        .to_lowercase();
    if !matches!(
        mode.as_str(),
        "rigid_origin" | "rigid_contact" | "vertex_project"
    ) {
        return Err(invalid(format!(
            "unknown mode '{mode}' (rigid_origin, rigid_contact, vertex_project)"
        )));
    }
    let offset = a.offset.unwrap_or(0.0);
    object_mode(py)?;
    update(py);
    let moving: Vec<String> = objs
        .iter()
        .map(|o| o.string("name"))
        .collect::<PyResult<_>>()?;
    let mut surface_objs = Vec::new();
    for s in lookup::objects(py, &a.surface)? {
        if !moving.contains(&s.string("name")?) {
            surface_objs.push(s);
        }
    }
    if surface_objs.is_empty() {
        return Err(invalid(
            "surface names only the objects being draped: give something else to rest on",
        ));
    }
    let dg = depsgraph(py)?;
    let surf = Surfaces::build(py, &surface_objs, &dg)?;
    if surf.trees.is_empty() {
        return Err(invalid(format!(
            "none of the surface objects ({}) has faces to rest on",
            surf.skipped.join(", ")
        )));
    }
    let mut lines = Vec::new();
    let mut items = Vec::new();
    for o in objs {
        let name = o.string("name")?;
        let mut item = json!({"name": name, "moved": false});
        if mode == "vertex_project" {
            let (moved, missing) = project_vertices(o, &surf, offset)?;
            let mut line = format!("{name}: {moved} vertices projected onto the surface");
            if missing > 0 {
                line.push_str(&format!(", {missing} with nothing below left in place"));
            }
            lines.push(line);
            item["moved"] = json!(moved > 0);
            item["vertices"] = json!(moved);
            item["unprojected"] = json!(missing);
            items.push(item);
            continue;
        }
        let (anchor, center) = match bounds(py, std::slice::from_ref(o))? {
            Some(b) => (crate::ops::util::translation(o)?, b.center()),
            None => {
                let t = crate::ops::util::translation(o)?;
                (t, t)
            }
        };
        let probe = if mode == "rigid_origin" {
            anchor
        } else {
            center
        };
        let under = surf.below(probe[0], probe[1])?;
        if let Some(h) = under.as_ref().filter(|_| a.align_normal) {
            align_to(py, o, h.normal)?;
        }
        let landed = if mode == "rigid_origin" {
            under.map(|h| (h.point[2] + offset - anchor[2], h.object))
        } else {
            let pts = world_points(py, o, &depsgraph(py)?, None)?;
            clearance(&surf, &pts)?
                .0
                .map(|(gap, on)| (offset - gap, on))
        };
        let Some((dz, onto)) = landed else {
            lines.push(format!("{name}: nothing of the surface below, left alone"));
            items.push(item);
            continue;
        };
        lift(py, o, dz)?;
        update(py);
        let mut line = format!(
            "{name}: {} {} onto {}",
            if dz >= 0.0 { "raised" } else { "lowered" },
            num(dz.abs()),
            onto
        );
        if a.align_normal {
            line.push_str(&format!(
                ", tilted {} deg to the surface",
                num(tilt_deg(o)?)
            ));
        }
        lines.push(line);
        item["moved"] = json!(true);
        item["dz"] = r6(dz);
        item["surface"] = json!(onto);
        item["location"] = j3(&crate::ops::util::translation(o)?);
        item["tilt_deg"] = r6(tilt_deg(o)?);
        items.push(item);
    }
    update(py);
    Ok(Reply {
        text: format!("Draped ({mode}):\n{}", lines.join("\n")),
        data: Some(json!({"mode": mode, "offset": r6(offset), "items": items})),
        ..Default::default()
    })
}

pub fn run(py: Python<'_>, a: &ObjectArgs) -> OpResult {
    if a.action == ObjectAction::Create {
        return create(py, a);
    }
    if a.action == ObjectAction::Select && a.objects.is_empty() {
        select_only(py, &[])?;
        return Ok(Reply::text("Selection cleared."));
    }
    let objs = lookup::objects(py, &a.objects)?;
    match a.action {
        ObjectAction::Create => unreachable!(),
        ObjectAction::Transform => {
            if a.location.is_none() && a.rotation.is_none() && a.scale.is_none() {
                return Err(invalid("transform needs location, rotation or scale"));
            }
            for o in &objs {
                place(o, a, a.relative)?;
            }
            update(py);
            let lines: Vec<String> = objs.iter().map(describe).collect::<PyResult<_>>()?;
            Ok(Reply::text(lines.join("\n")))
        }
        ObjectAction::Duplicate => duplicate(py, a, &objs),
        ObjectAction::Delete => delete(py, &objs),
        ObjectAction::Parent => {
            update(py);
            let parent = match a
                .parent
                .as_deref()
                .filter(|p| !p.is_empty() && *p != "none")
            {
                Some(p) => Some(lookup::object(py, p)?),
                None => None,
            };
            for o in &objs {
                set_parent(o, parent.as_ref())?;
            }
            Ok(Reply::text(match &parent {
                Some(p) => format!(
                    "Parented {} to {}, positions kept.",
                    names(&objs),
                    p.string("name")?
                ),
                None => format!("Cleared the parent of {}, positions kept.", names(&objs)),
            }))
        }
        ObjectAction::Join => {
            if objs.len() < 2 {
                return Err(invalid(
                    "join needs at least two objects; the first one receives the others",
                ));
            }
            object_mode(py)?;
            let sel = select_only(py, &objs)?;
            let res = call_op(py, "object.join", &kwargs!(py));
            sel.restore();
            res?;
            Ok(Reply::text(format!(
                "Joined {} objects into {}.",
                objs.len(),
                objs[0].string("name")?
            )))
        }
        ObjectAction::Apply => {
            object_mode(py)?;
            let op = bpy(py)?.path("ops.object.transform_apply")?;
            let base = json!({"location": false, "rotation": true, "scale": true});
            let kw = op_kwargs(py, &op, base.as_object().unwrap(), &a.options)?;
            let sel = select_only(py, &objs)?;
            let res = call_op(py, "object.transform_apply", &kw);
            sel.restore();
            res?;
            Ok(Reply::text(format!(
                "Applied transforms on {}.",
                names(&objs)
            )))
        }
        ObjectAction::Origin => origin(py, a, &objs),
        ObjectAction::Collection => {
            let name = a
                .collection
                .as_deref()
                .ok_or_else(|| invalid("collection: give the collection name"))?;
            let coll = ensure_collection(py, name)?;
            for o in &objs {
                move_to_collection(o, &coll)?;
            }
            Ok(Reply::text(format!(
                "Moved {} object(s) into collection {}.",
                objs.len(),
                coll.string("name")?
            )))
        }
        ObjectAction::Select => {
            select_only(py, &objs)?;
            Ok(Reply::text(format!(
                "Selected {} object(s); active: {}.",
                objs.len(),
                objs[0].string("name")?
            )))
        }
        ObjectAction::Visibility => {
            let visible = a
                .visible
                .ok_or_else(|| invalid("visibility needs visible=true or false"))?;
            for o in &objs {
                o.setattr("hide_viewport", !visible)?;
                o.setattr("hide_render", !visible)?;
                let _ = o.call_method1("hide_set", (!visible,));
            }
            Ok(Reply::text(format!(
                "{} {} object(s) in viewport and render.",
                if visible { "Showing" } else { "Hid" },
                objs.len()
            )))
        }
        ObjectAction::Rename => {
            let name = a
                .name
                .as_deref()
                .ok_or_else(|| invalid("rename needs name"))?;
            if objs.len() != 1 {
                return Err(invalid("rename takes exactly one object"));
            }
            let old = objs[0].string("name")?;
            objs[0].setattr("name", name)?;
            if let Some(d) = objs[0].opt("data")?
                && d.i("users")? == 1
            {
                d.setattr("name", name)?;
            }
            Ok(Reply::text(format!(
                "Renamed {old} to {}.",
                objs[0].string("name")?
            )))
        }
        ObjectAction::Convert => {
            object_mode(py)?;
            let op = bpy(py)?.path("ops.object.convert")?;
            let base = json!({"target": "MESH"});
            let kw = op_kwargs(py, &op, base.as_object().unwrap(), &a.options)?;
            let sel = select_only(py, &objs)?;
            let res = call_op(py, "object.convert", &kw);
            sel.restore();
            res?;
            Ok(Reply::text(format!("Converted {}.", names(&objs))))
        }
        ObjectAction::Drop => drop_down(py, &objs),
        ObjectAction::Drape => drape(py, a, &objs),
    }
}
