//! Object-level operations: create, place, organise and remove objects
//! without writing a script.

use crate::error::{OpErr, OpResult, invalid};
use crate::ops::io::{call_op, op_kwargs};
use crate::ops::look::bounds;
use crate::ops::util::{
    assign_material, ensure_collection, matrix, move_to_collection, object_mode, rad,
    remove_orphans, select_only, set_parent, update,
};
use crate::px::{Obj, Px, bpy, num};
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

pub fn run(py: Python<'_>, a: &ObjectArgs) -> OpResult {
    if a.action == ObjectAction::Create {
        return create(py, a);
    }
    if a.action == ObjectAction::Select && a.objects.is_empty() {
        select_only(py, &[])?;
        return Ok(Reply::text("Selection cleared."));
    }
    let objs = if a.action == ObjectAction::Collection
        && a.objects.is_empty()
        && a.options
            .get("mode")
            .and_then(|v| v.as_str())
            .is_some_and(|m| m.eq_ignore_ascii_case("exclude"))
    {
        Vec::new()
    } else {
        lookup::objects(py, &a.objects)?
    };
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
            let mode = a
                .options
                .get("mode")
                .and_then(|v| v.as_str())
                .unwrap_or("move")
                .to_lowercase();
            let coll = ensure_collection(py, name)?;
            let cname = coll.string("name")?;
            match mode.as_str() {
                "move" => {
                    for o in &objs {
                        move_to_collection(o, &coll)?;
                    }
                    Ok(Reply::text(format!(
                        "Moved {} object(s) into collection {cname}.",
                        objs.len()
                    )))
                }
                "link" => {
                    let c_objs = coll.g("objects")?;
                    let mut linked = 0usize;
                    for o in &objs {
                        if !c_objs.contains(o.string("name")?)? {
                            c_objs.call_method1("link", (o,))?;
                            linked += 1;
                        }
                    }
                    Ok(Reply::text(format!(
                        "Linked {linked} object(s) into collection {cname}."
                    )))
                }
                "unlink" => {
                    let c_objs = coll.g("objects")?;
                    let mut unlinked = 0usize;
                    for o in &objs {
                        if c_objs.contains(o.string("name")?)? {
                            c_objs.call_method1("unlink", (o,))?;
                            unlinked += 1;
                        }
                    }
                    Ok(Reply::text(format!(
                        "Unlinked {unlinked} object(s) from collection {cname}."
                    )))
                }
                "exclude" => {
                    let exclude = a
                        .options
                        .get("exclude")
                        .and_then(|v| v.as_bool())
                        .ok_or_else(|| {
                            invalid("collection mode='exclude' needs options.exclude (true/false)")
                        })?;
                    let locals = pyo3::types::PyDict::new(py);
                    locals.set_item("vl", bpy(py)?.path("context.view_layer.layer_collection")?)?;
                    locals.set_item("target", &cname)?;
                    locals.set_item("val", exclude)?;
                    let found: bool = py
                        .eval(
                            c"(lambda find: (lambda lc: (setattr(lc, 'exclude', val), True)[1] if lc else False)(find(vl)))((lambda f: (lambda n: n if n.collection.name == target else next((r for c in n.children if (r := f(f)(c))), None)))(lambda f: (lambda n: n if n.collection.name == target else next((r for c in n.children if (r := f(f)(c))), None))))",
                            Some(&locals),
                            None,
                        )?
                        .extract()?;
                    if !found {
                        return Err(invalid(format!(
                            "collection '{cname}' is not in the active view layer"
                        )));
                    }
                    Ok(Reply::text(format!(
                        "{} collection {cname} in the active view layer.",
                        if exclude { "Excluded" } else { "Included" }
                    )))
                }
                other => Err(invalid(format!(
                    "unknown collection mode '{other}' (move, link, unlink, exclude)"
                ))),
            }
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
            let vp = a
                .options
                .get("viewport")
                .and_then(|v| v.as_bool())
                .or(a.visible);
            let ren = a
                .options
                .get("render")
                .and_then(|v| v.as_bool())
                .or(a.visible);
            let ray_keys = [
                ("camera", "visible_camera"),
                ("shadow", "visible_shadow"),
                ("diffuse", "visible_diffuse"),
                ("glossy", "visible_glossy"),
                ("transmission", "visible_transmission"),
                ("volume_scatter", "visible_volume_scatter"),
            ];
            let ray_ops: Vec<(&str, bool)> = ray_keys
                .iter()
                .filter_map(|(k, attr)| {
                    a.options
                        .get(*k)
                        .and_then(|v| v.as_bool())
                        .map(|b| (*attr, b))
                })
                .collect();
            if vp.is_none() && ren.is_none() && ray_ops.is_empty() {
                return Err(invalid(
                    "visibility needs visible=true/false or options (viewport, render, camera, shadow, diffuse, glossy, transmission, volume_scatter)",
                ));
            }
            for o in &objs {
                if let Some(v) = vp {
                    o.setattr("hide_viewport", !v)?;
                    let _ = o.call_method1("hide_set", (!v,));
                }
                if let Some(r) = ren {
                    o.setattr("hide_render", !r)?;
                }
                for &(attr, val) in &ray_ops {
                    if o.hasattr(attr)? {
                        o.setattr(attr, val)?;
                    }
                }
            }
            let mut changed = Vec::new();
            if let Some(v) = vp {
                changed.push(format!("viewport={}", if v { "on" } else { "off" }));
            }
            if let Some(r) = ren {
                changed.push(format!("render={}", if r { "on" } else { "off" }));
            }
            for (k, attr) in ray_keys {
                if let Some((_, val)) = ray_ops.iter().find(|(a_name, _)| a_name == &attr) {
                    changed.push(format!("{k}={}", if *val { "on" } else { "off" }));
                }
            }
            Ok(Reply::text(format!(
                "Updated visibility on {} object(s): {}.",
                objs.len(),
                changed.join(", ")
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
    }
}
