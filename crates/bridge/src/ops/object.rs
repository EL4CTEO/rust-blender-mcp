//! Object-level operations: create, place, organise and remove objects
//! without writing a script.

use crate::error::{OpErr, OpResult, invalid};
use crate::ops::io::{call_op, op_kwargs};
use crate::ops::look::bounds;
use crate::ops::util::{
    assign_material, ensure_collection, matrix, move_to_collection, object_mode, rad,
    remove_orphans, select_only, set_parent, update,
};
use crate::px::{Obj, Px, bpy, json_to_py, num, py_to_json};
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
    if a.rotation.is_some() || a.yaw_only {
        if !matches!(
            o.string("rotation_mode")?.as_str(),
            "XYZ" | "XZY" | "YXZ" | "YZX" | "ZXY" | "ZYX"
        ) {
            o.setattr("rotation_mode", "XYZ")?;
        }
        let cur = floats(&o.g("rotation_euler")?).unwrap_or_else(|| vec![0.0; 3]);
        let v: Vec<f64> = (0..3)
            .map(|i| match a.rotation {
                // Upright: no tilt about X or Y, whatever was there before.
                _ if a.yaw_only && i < 2 => 0.0,
                Some(r) if relative => cur[i] + rad(r[i]),
                Some(r) => rad(r[i]),
                None => cur[i],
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

/// The parent and material named for a new object, looked up before
/// anything is created so that a typo fails cleanly.
type Refs<'py> = (Option<Obj<'py>>, Option<Obj<'py>>);

fn refs<'py>(py: Python<'py>, a: &ObjectArgs) -> Result<Refs<'py>, OpErr> {
    let parent = match a.parent.as_deref().filter(|p| !p.is_empty()) {
        Some(p) => Some(lookup::object(py, p)?),
        None => None,
    };
    let material = match &a.material {
        Some(m) => Some(lookup::by_name(
            &bpy(py)?.path("data.materials")?,
            "material",
            m,
        )?),
        None => None,
    };
    Ok((parent, material))
}

/// Files the new object, parents it, gives it its material and reports it.
fn finish(py: Python<'_>, o: &Obj<'_>, a: &ObjectArgs, refs: Refs<'_>, detail: &str) -> OpResult {
    let (parent, material) = refs;
    if let Some(c) = &a.collection {
        move_to_collection(o, &ensure_collection(py, c)?)?;
    }
    if let Some(p) = &parent {
        update(py);
        set_parent(o, Some(p))?;
    }
    if let Some(m) = &material {
        assign_material(o, m, None)?;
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
        "Created {} '{}' at {}{size}{detail}.",
        o.string("type")?.to_lowercase(),
        o.string("name")?,
        v3(&floats(&o.g("location")?).unwrap_or_default())
    )))
}

/// Links an object made from data into the active collection (or the scene
/// collection when that one is excluded), at the 3D cursor unless a
/// location is given, and makes it the selection like the add operators do.
fn link_new<'py>(
    py: Python<'py>,
    o: &Obj<'py>,
    a: &ObjectArgs,
    avoid: Option<&Obj<'py>>,
) -> Result<(), OpErr> {
    let bpy = bpy(py)?;
    let scene_coll = bpy.path("context.scene.collection")?;
    let coll = bpy
        .path("context.view_layer.active_layer_collection.collection")
        .ok()
        .filter(|c| avoid.is_none_or(|x| !contains_collection(x, c)))
        .unwrap_or(scene_coll);
    coll.g("objects")?.call_method1("link", (o,))?;
    if a.location.is_none() {
        let cursor = bpy.path("context.scene.cursor.location")?;
        o.setattr("location", cursor.call_method0("copy")?)?;
    }
    place(o, a, false)?;
    let _ = select_only(py, std::slice::from_ref(o))?;
    Ok(())
}

/// True when `inner` is `outer` or nested anywhere inside it.
fn contains_collection(outer: &Obj<'_>, inner: &Obj<'_>) -> bool {
    if outer.eq(inner).unwrap_or(false) {
        return true;
    }
    outer
        .g("children_recursive")
        .and_then(|c| c.each())
        .is_ok_and(|all| all.iter().any(|c| c.eq(inner).unwrap_or(false)))
}

/// An empty that instances a collection.
fn create_instance(py: Python<'_>, a: &ObjectArgs) -> OpResult {
    let bpy = bpy(py)?;
    let colls = bpy.path("data.collections")?;
    let source = match a.options.get("collection") {
        Some(Value::String(n)) => lookup::by_name(&colls, "collection", n)?,
        _ => {
            let known: Vec<String> = colls
                .each()?
                .iter()
                .filter_map(|c| c.string("name").ok())
                .collect();
            return Err(invalid(format!(
                "a collection instance needs options.collection, the collection to show. Collections: {}",
                if known.is_empty() {
                    "none".into()
                } else {
                    known.join(", ")
                }
            )));
        }
    };
    if let Some(dest) = &a.collection {
        let dest = colls.call_method1("get", (dest.as_str(),))?;
        if !dest.is_none() && contains_collection(&source, &dest) {
            return Err(invalid(format!(
                "an instance of '{}' cannot live inside it: pick a collection outside '{}'",
                source.string("name")?,
                source.string("name")?
            )));
        }
    }
    object_mode(py)?;
    let refs = refs(py, a)?;
    let name = a
        .name
        .clone()
        .unwrap_or_else(|| source.string("name").unwrap_or_default());
    let o = bpy
        .path("data.objects")?
        .call_method1("new", (name.as_str(), py.None()))?;
    o.setattr("instance_type", "COLLECTION")?;
    o.setattr("instance_collection", &source)?;
    for (k, v) in a.options.iter().filter(|(k, _)| *k != "collection") {
        assign(py, &o, k, v)?;
    }
    link_new(py, &o, a, Some(&source))?;
    let detail = format!(", instancing collection '{}'", source.string("name")?);
    finish(py, &o, a, refs, &detail)
}

/// A curve object built from points in one spline.
fn create_curve(py: Python<'_>, a: &ObjectArgs) -> OpResult {
    let mut opts = a.options.clone();
    let points: Vec<[f64; 3]> = match opts.remove("points") {
        Some(Value::Array(items)) => items
            .iter()
            .map(|p| {
                let f: Vec<f64> = p
                    .as_array()
                    .map(|v| v.iter().filter_map(|x| x.as_f64()).collect())
                    .unwrap_or_default();
                match f.as_slice() {
                    [x, y] => Ok([*x, *y, 0.0]),
                    [x, y, z] => Ok([*x, *y, *z]),
                    _ => Err(invalid(format!(
                        "options.points: each point is [x, y, z], got {p}"
                    ))),
                }
            })
            .collect::<Result<_, _>>()?,
        _ => return Err(invalid("options.points: a list of [x, y, z] points")),
    };
    if points.len() < 2 {
        return Err(invalid("options.points: a curve needs at least two points"));
    }
    let spline_type = match opts.remove("spline_type") {
        None => "POLY".to_string(),
        Some(Value::String(t)) => t.trim().to_uppercase(),
        Some(other) => {
            return Err(invalid(format!(
                "options.spline_type: POLY, BEZIER or NURBS, got {other}"
            )));
        }
    };
    if !matches!(spline_type.as_str(), "POLY" | "BEZIER" | "NURBS") {
        return Err(invalid(format!(
            "unknown spline_type '{spline_type}' (POLY, BEZIER or NURBS)"
        )));
    }
    let closed = match opts.remove("closed") {
        None => false,
        Some(Value::Bool(b)) => b,
        Some(other) => {
            return Err(invalid(format!(
                "options.closed: true or false, got {other}"
            )));
        }
    };
    object_mode(py)?;
    let refs = refs(py, a)?;
    let bpy = bpy(py)?;
    let name = a.name.clone().unwrap_or_else(|| "Curve".into());
    let curve = bpy
        .path("data.curves")?
        .call_method1("new", (name.as_str(), "CURVE"))?;
    curve.setattr("dimensions", "3D")?;
    // bevel_depth, resolution_u and any other curve setting; set before the
    // spline exists so that it inherits the resolution.
    for (k, v) in &opts {
        assign(py, &curve, k, v)?;
    }
    let spline = curve
        .g("splines")?
        .call_method1("new", (spline_type.as_str(),))?;
    if spline_type == "BEZIER" {
        let pts = spline.g("bezier_points")?;
        pts.call_method1("add", (points.len() - 1,))?;
        for (bp, p) in pts.each()?.iter().zip(&points) {
            bp.setattr("co", p.to_vec())?;
            bp.setattr("handle_left_type", "AUTO")?;
            bp.setattr("handle_right_type", "AUTO")?;
        }
    } else {
        let pts = spline.g("points")?;
        pts.call_method1("add", (points.len() - 1,))?;
        for (sp, p) in pts.each()?.iter().zip(&points) {
            sp.setattr("co", vec![p[0], p[1], p[2], 1.0])?;
        }
        if spline_type == "NURBS" {
            spline.setattr("order_u", points.len().min(4))?;
            spline.setattr("use_endpoint_u", !closed)?;
        }
    }
    spline.setattr("use_cyclic_u", closed)?;
    let o = bpy
        .path("data.objects")?
        .call_method1("new", (name.as_str(), &curve))?;
    link_new(py, &o, a, None)?;
    let detail = format!(
        ", {} {spline_type} point(s){}",
        points.len(),
        if closed { ", closed" } else { "" }
    );
    finish(py, &o, a, refs, &detail)
}

fn create(py: Python<'_>, a: &ObjectArgs) -> OpResult {
    let kind = a
        .kind
        .as_deref()
        .map(|k| k.trim().to_lowercase().replace([' ', '-'], "_"));
    if a.collection_instance
        || matches!(kind.as_deref(), Some("instance" | "collection_instance"))
        || (kind.as_deref() == Some("empty") && a.options.contains_key("collection"))
    {
        return create_instance(py, a);
    }
    let kind =
        kind.ok_or_else(|| invalid("create needs a kind (cube, sphere, camera, sun, ...)"))?;
    if kind == "curve" && a.options.contains_key("points") {
        return create_curve(py, a);
    }
    let Some((_, op_path, fixed)) = KINDS.iter().find(|(k, _, _)| *k == kind) else {
        let known: Vec<&str> = KINDS.iter().map(|(k, _, _)| *k).collect();
        return Err(invalid(format!(
            "unknown kind '{kind}'. Kinds: {}, instance",
            known.join(", ")
        )));
    };
    object_mode(py)?;
    let bpy = bpy(py)?;
    // Fail on bad references before anything is created.
    let refs = refs(py, a)?;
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
        let (x, y) = if a.yaw_only {
            (0.0, 0.0)
        } else {
            (rad(r[0]), rad(r[1]))
        };
        base.insert("rotation".into(), json!([x, y, rad(r[2])]));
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
    finish(py, &o, a, refs, "")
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

/// What to do when an action would edit data other objects also use.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shared {
    Edit,
    Copy,
    Reject,
}

fn shared_policy(a: &ObjectArgs) -> Result<Shared, OpErr> {
    let Some(p) = a.shared_policy.as_deref() else {
        return Ok(Shared::Edit);
    };
    match p.trim().to_lowercase().replace([' ', '-'], "_").as_str() {
        "" | "edit_shared" => Ok(Shared::Edit),
        "make_single_user" => Ok(Shared::Copy),
        "reject" => Ok(Shared::Reject),
        other => Err(invalid(format!(
            "unknown shared_policy '{other}' (edit_shared, make_single_user or reject)"
        ))),
    }
}

/// Applies the shared-data policy to objects whose data an action is about
/// to edit. Returns a note per object that received its own copy.
fn guard_shared(
    py: Python<'_>,
    objs: &[Obj<'_>],
    policy: Shared,
    action: &str,
) -> Result<Vec<String>, OpErr> {
    if policy == Shared::Edit {
        return Ok(Vec::new());
    }
    let mut notes = Vec::new();
    let mut originals = Vec::new();
    for o in objs {
        let Some(d) = o.opt("data")? else { continue };
        let users = d.i("users")?;
        if users <= 1 {
            continue;
        }
        let oname = o.string("name")?;
        let kind = d.path("bl_rna.name")?.extract::<String>()?.to_lowercase();
        if policy == Shared::Reject {
            let mut others = Vec::new();
            for other in bpy(py)?.path("data.objects")?.each()? {
                if other.string("name")? != oname
                    && other
                        .opt("data")?
                        .is_some_and(|od| od.eq(&d).unwrap_or(false))
                {
                    others.push(other.string("name")?);
                }
            }
            let shown = if others.len() > 8 {
                format!("{}, ...", others[..8].join(", "))
            } else {
                others.join(", ")
            };
            return Err(invalid(format!(
                "{action}: '{oname}' shares {kind} '{}' with other objects ({users} users{}). shared_policy=reject leaves shared data alone: use make_single_user to give '{oname}' its own copy first, or edit_shared to change it for every user",
                d.string("name")?,
                if shown.is_empty() {
                    String::new()
                } else {
                    format!(": {shown}")
                }
            )));
        }
        let copy = d.call_method0("copy")?;
        o.setattr("data", &copy)?;
        notes.push(format!(
            "{oname} now has its own {kind} '{}' (was shared by {users})",
            copy.string("name")?
        ));
        originals.push(d);
    }
    remove_orphans(py, originals);
    Ok(notes)
}

/// Prefixes the notes of guard_shared to a reply.
fn with_notes(notes: Vec<String>, reply: OpResult) -> OpResult {
    let mut reply = reply?;
    if !notes.is_empty() {
        reply.text = format!("{}\n{}", notes.join("\n"), reply.text);
    }
    Ok(reply)
}

fn custom_props(a: &ObjectArgs, objs: &[Obj<'_>]) -> OpResult {
    if a.props.is_empty() && a.unset.is_empty() {
        return Err(invalid(
            "custom_props needs props to set (e.g. {\"price\": 120}) or unset to remove",
        ));
    }
    let py = objs[0].py();
    let mut lines = Vec::new();
    for o in objs {
        let oname = o.string("name")?;
        let mut parts = Vec::new();
        for (k, v) in &a.props {
            if k.is_empty() {
                return Err(invalid("custom property names cannot be empty"));
            }
            o.set_item(k, json_to_py(py, v)?).map_err(|e| {
                invalid(format!(
                    "cannot set custom property '{k}' of '{oname}' to {v}: {}",
                    crate::error::describe(py, &e)
                ))
            })?;
            parts.push(format!("{k} = {}", py_to_json(&o.get_item(k)?)));
        }
        let mut missing = Vec::new();
        for k in &a.unset {
            if o.call_method1("get", (k.as_str(),))?.is_none() {
                missing.push(k.clone());
            } else {
                o.del_item(k)?;
                parts.push(format!("removed {k}"));
            }
        }
        if !missing.is_empty() {
            parts.push(format!("not set: {}", missing.join(", ")));
        }
        lines.push(format!("{oname}: {}", parts.join(", ")));
    }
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
    let policy = shared_policy(a)?;
    let objs = lookup::objects(py, &a.objects)?;
    match a.action {
        ObjectAction::Create => unreachable!(),
        ObjectAction::Transform => {
            if a.location.is_none() && a.rotation.is_none() && a.scale.is_none() && !a.yaw_only {
                return Err(invalid(
                    "transform needs location, rotation or scale (or yaw_only=true to stand objects upright)",
                ));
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
            // Only the first object's data is edited; the others are consumed.
            let notes = guard_shared(py, &objs[..1], policy, "join")?;
            let sel = select_only(py, &objs)?;
            let res = call_op(py, "object.join", &kwargs!(py));
            sel.restore();
            res?;
            with_notes(
                notes,
                Ok(Reply::text(format!(
                    "Joined {} objects into {}.",
                    objs.len(),
                    objs[0].string("name")?
                ))),
            )
        }
        ObjectAction::Apply => {
            object_mode(py)?;
            let notes = guard_shared(py, &objs, policy, "apply")?;
            let op = bpy(py)?.path("ops.object.transform_apply")?;
            let base = json!({"location": false, "rotation": true, "scale": true});
            let kw = op_kwargs(py, &op, base.as_object().unwrap(), &a.options)?;
            let sel = select_only(py, &objs)?;
            let res = call_op(py, "object.transform_apply", &kw);
            sel.restore();
            res?;
            with_notes(
                notes,
                Ok(Reply::text(format!(
                    "Applied transforms on {}.",
                    names(&objs)
                ))),
            )
        }
        ObjectAction::Origin => {
            let notes = guard_shared(py, &objs, policy, "origin")?;
            with_notes(notes, origin(py, a, &objs))
        }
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
            let notes = guard_shared(py, &objs, policy, "convert")?;
            let op = bpy(py)?.path("ops.object.convert")?;
            let base = json!({"target": "MESH"});
            let kw = op_kwargs(py, &op, base.as_object().unwrap(), &a.options)?;
            let sel = select_only(py, &objs)?;
            let res = call_op(py, "object.convert", &kw);
            sel.restore();
            res?;
            with_notes(
                notes,
                Ok(Reply::text(format!("Converted {}.", names(&objs)))),
            )
        }
        ObjectAction::Drop => drop_down(py, &objs),
        ObjectAction::CustomProps => custom_props(a, &objs),
    }
}
