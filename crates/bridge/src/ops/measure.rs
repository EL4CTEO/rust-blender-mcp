//! Spatial questions answered with numbers: bounds, distances, ray casts
//! and intersections, all in world space with modifiers applied.

use crate::error::{OpErr, OpResult, describe, invalid};
use crate::lookup;
use crate::ops::look::{Bounds, bounds, pick_targets};
use crate::ops::util::{translation, update};
use crate::px::{Obj, Px, bpy, num};
use bmcp_proto::{MeasureAction, MeasureArgs, Reply};
use pyo3::prelude::*;
use pyo3::types::PyDict;

fn p3(v: &[f64]) -> String {
    format!("({}, {}, {})", num(v[0]), num(v[1]), num(v[2]))
}

fn depsgraph(py: Python<'_>) -> PyResult<Obj<'_>> {
    bpy(py)?
        .path("context")?
        .call_method0("evaluated_depsgraph_get")
}

fn one_bounds(py: Python<'_>, o: &Obj<'_>) -> Result<Bounds, OpErr> {
    bounds(py, std::slice::from_ref(o))?.ok_or_else(|| {
        invalid(format!(
            "'{}' has no bounds",
            o.string("name").unwrap_or_default()
        ))
    })
}

/// A BVH tree of the evaluated surface in world space, plus its vertices.
fn world_tree<'py>(
    py: Python<'py>,
    o: &Obj<'py>,
    dg: &Obj<'py>,
) -> Result<(Obj<'py>, Vec<f64>), OpErr> {
    let name = o.string("name")?;
    let bm = py.import("bmesh")?.getattr("new")?.call0()?;
    let built = (|| -> Result<(Obj<'py>, Vec<f64>), OpErr> {
        bm.call_method1("from_object", (o, dg)).map_err(|e| {
            invalid(format!(
                "'{name}' ({}) has no surface to measure: {}",
                o.string("type").unwrap_or_default(),
                describe(py, &e)
            ))
        })?;
        bm.call_method1("transform", (o.g("matrix_world")?,))?;
        let locals = PyDict::new(py);
        locals.set_item("bm", &bm)?;
        let coords: Vec<f64> = py
            .eval(c"[c for v in bm.verts for c in v.co]", Some(&locals), None)?
            .extract()?;
        if bm.g("faces")?.len()? == 0 {
            return Err(invalid(format!("'{name}' has no faces to measure")));
        }
        let tree = py
            .import("mathutils.bvhtree")?
            .getattr("BVHTree")?
            .call_method1("FromBMesh", (&bm,))?;
        Ok((tree, coords))
    })();
    let _ = bm.call_method0("free");
    built
}

/// Distance, the point it was measured from, the point on the surface.
type Closest = (f64, [f64; 3], [f64; 3]);

/// Closest approach from sampled points onto a surface.
fn nearest(tree: &Obj<'_>, coords: &[f64]) -> PyResult<Option<Closest>> {
    let n = coords.len() / 3;
    let step = (n / 20_000).max(1);
    let mut best: Option<Closest> = None;
    for i in (0..n).step_by(step) {
        let p = [coords[i * 3], coords[i * 3 + 1], coords[i * 3 + 2]];
        let hit = tree.call_method1("find_nearest", (p.to_vec(),))?;
        let loc = hit.get_item(0)?;
        if loc.is_none() {
            continue;
        }
        let d: f64 = hit.get_item(3)?.extract()?;
        if best.as_ref().is_none_or(|(bd, _, _)| d < *bd) {
            let q: Vec<f64> = loc.extract()?;
            best = Some((d, p, [q[0], q[1], q[2]]));
        }
    }
    Ok(best)
}

fn distance(py: Python<'_>, a: &MeasureArgs) -> OpResult {
    let objs = lookup::objects(py, &a.objects)?;
    if objs.len() != 2 {
        return Err(invalid(format!(
            "distance takes exactly two objects, got {}",
            objs.len()
        )));
    }
    let dg = depsgraph(py)?;
    let (na, nb) = (objs[0].string("name")?, objs[1].string("name")?);
    let (oa, ob) = (translation(&objs[0])?, translation(&objs[1])?);
    let origin_d =
        ((oa[0] - ob[0]).powi(2) + (oa[1] - ob[1]).powi(2) + (oa[2] - ob[2]).powi(2)).sqrt();
    let (ba, bb) = (one_bounds(py, &objs[0])?, one_bounds(py, &objs[1])?);
    let gap: Vec<f64> = (0..3)
        .map(|i| (ba.min[i] - bb.max[i]).max(bb.min[i] - ba.max[i]).max(0.0))
        .collect();
    let mut lines = vec![
        format!("{na} to {nb}"),
        format!(
            "origins: {} apart, offset {}",
            num(origin_d),
            p3(&[ob[0] - oa[0], ob[1] - oa[1], ob[2] - oa[2]])
        ),
        format!(
            "bounding boxes: gap {} (0 on an axis means they overlap there)",
            p3(&gap)
        ),
    ];
    match (world_tree(py, &objs[0], &dg), world_tree(py, &objs[1], &dg)) {
        (Ok((ta, ca)), Ok((tb, cb))) => {
            let touching = ta.call_method1("overlap", (&tb,))?.len()?;
            if touching > 0 {
                lines.push(format!(
                    "surfaces: intersecting ({touching} triangle pairs cross)"
                ));
            } else {
                let ab = nearest(&tb, &ca)?;
                let ba_ = nearest(&ta, &cb)?.map(|(d, from, to)| (d, to, from));
                let best = match (ab, ba_) {
                    (Some(x), Some(y)) => Some(if x.0 <= y.0 { x } else { y }),
                    (x, y) => x.or(y),
                };
                if let Some((d, on_a, on_b)) = best {
                    lines.push(format!(
                        "surfaces: {} apart at the closest point, {} on {na} and {} on {nb}",
                        num(d),
                        p3(&on_a),
                        p3(&on_b)
                    ));
                }
            }
        }
        (Err(e), _) | (_, Err(e)) => {
            let msg = match e {
                OpErr::Fail(f) => f.message,
                OpErr::Py(e) => describe(py, &e),
            };
            lines.push(format!("surfaces: not measured ({msg})"));
        }
    }
    Ok(Reply::text(lines.join("\n")))
}

fn hit_material(py: Python<'_>, dg: &Obj<'_>, obj: &Obj<'_>, face_index: i64) -> Option<String> {
    if face_index < 0 {
        return None;
    }
    let locals = PyDict::new(py);
    locals.set_item("obj", obj).ok()?;
    locals.set_item("dg", dg).ok()?;
    locals.set_item("idx", face_index).ok()?;
    py.eval(
        c"(lambda o: (lambda m: (o.material_slots[m.polygons[idx].material_index].material.name if (idx < len(m.polygons) and m.polygons[idx].material_index < len(o.material_slots) and o.material_slots[m.polygons[idx].material_index].material) else None))(o.data) if (o.type == 'MESH' and o.data) else None)(obj.evaluated_get(dg))",
        Some(&locals),
        None,
    )
    .ok()
    .and_then(|v| v.extract::<Option<String>>().ok())
    .flatten()
}

fn cast_one(
    py: Python<'_>,
    dg: &Obj<'_>,
    origin: [f64; 3],
    dir: [f64; 3],
    max_dist: Option<f64>,
) -> Result<String, OpErr> {
    let scene = bpy(py)?.path("context.scene")?;
    let hit = match max_dist {
        Some(d) => scene.call_method(
            "ray_cast",
            (dg, origin.to_vec(), dir.to_vec()),
            Some(&crate::kwargs!(py, "distance" => d)),
        )?,
        None => scene.call_method1("ray_cast", (dg, origin.to_vec(), dir.to_vec()))?,
    };
    if !hit.get_item(0)?.is_truthy()? {
        return Ok(format!("No hit from {} along {}.", p3(&origin), p3(&dir)));
    }
    let at: Vec<f64> = hit.get_item(1)?.extract()?;
    let normal: Vec<f64> = hit.get_item(2)?.extract()?;
    let face_idx: i64 = hit.get_item(3)?.extract()?;
    let obj = hit.get_item(4)?;
    let dist =
        ((at[0] - origin[0]).powi(2) + (at[1] - origin[1]).powi(2) + (at[2] - origin[2]).powi(2))
            .sqrt();
    let mat_suffix = match hit_material(py, dg, &obj, face_idx) {
        Some(m) => format!(", material {m}"),
        None => String::new(),
    };
    Ok(format!(
        "Hit {} at {}, {} from the origin, surface normal {}, face {face_idx}{mat_suffix}.",
        obj.string("name")?,
        p3(&at),
        num(dist),
        p3(&normal),
    ))
}

fn raycast(py: Python<'_>, a: &MeasureArgs) -> OpResult {
    let origin = a
        .origin
        .ok_or_else(|| invalid("raycast needs origin [x, y, z]"))?;
    let d = a.direction.unwrap_or([0.0, 0.0, -1.0]);
    let len = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
    if len < 1e-12 {
        return Err(invalid("direction must not be zero"));
    }
    let dir = [d[0] / len, d[1] / len, d[2] / len];
    let dg = depsgraph(py)?;
    Ok(Reply::text(cast_one(py, &dg, origin, dir, a.max_distance)?))
}

fn islands(py: Python<'_>, a: &MeasureArgs) -> OpResult {
    let objs = if a.objects.is_empty() {
        pick_targets(py, &[])?
            .into_iter()
            .filter(|o| o.string("type").is_ok_and(|t| t == "MESH"))
            .collect()
    } else {
        lookup::objects(py, &a.objects)?
    };
    if objs.is_empty() {
        return Ok(Reply::text("No mesh objects to inspect."));
    }
    let dg = depsgraph(py)?;
    let mut lines = Vec::new();
    for obj in &objs {
        let name = obj.string("name")?;
        if obj.string("type")? != "MESH" {
            continue;
        }
        let locals = PyDict::new(py);
        locals.set_item("obj", obj)?;
        locals.set_item("dg", &dg)?;
        let summary: Vec<(usize, Vec<f64>, Vec<f64>)> = py
            .eval(
                c"(lambda bm, mw: (
                    bm.from_object(obj, dg),
                    bm.transform(mw),
                    bm.faces.ensure_lookup_table(),
                    (lambda seen, out: (
                        [
                            (lambda stack, fcnt, mn, mx: (
                                [stack.extend([nf for e in f.edges for nf in e.link_faces if nf.index not in seen]) for f in iter(lambda: stack.pop() if stack else None, None) if not (f.index in seen or seen.add(f.index) or (fcnt.__setitem__(0, fcnt[0]+1), [mn.__setitem__(k, min(mn[k], v.co[k])) or mx.__setitem__(k, max(mx[k], v.co[k])) for v in f.verts for k in range(3)]))],
                                out.append((fcnt[0], mn, mx))
                            ))([f0], [0], [1e30,1e30,1e30], [-1e30,-1e30,-1e30])
                            for f0 in bm.faces if f0.index not in seen
                        ],
                        bm.free(),
                        sorted(out, key=lambda x: -x[0])
                    )[2])(set(), [])
                )[3])(__import__('bmesh').new(), obj.matrix_world)",
                Some(&locals),
                None,
            )?
            .extract()?;
        lines.push(format!("{name}: {} island(s)", summary.len()));
        for (idx, (faces, mn, mx)) in summary.iter().take(25).enumerate() {
            let sz = [mx[0] - mn[0], mx[1] - mn[1], mx[2] - mn[2]];
            lines.push(format!(
                "  #{}: {faces} face(s), min {} max {} size {}",
                idx + 1,
                p3(mn),
                p3(mx),
                p3(&sz)
            ));
        }
        if summary.len() > 25 {
            lines.push(format!("  ... ({} more island(s))", summary.len() - 25));
        }
    }
    Ok(Reply::text(lines.join("\n")))
}

fn nearest_points(py: Python<'_>, a: &MeasureArgs) -> OpResult {
    if a.points.is_empty() {
        return Err(invalid(
            "nearest needs at least one world-space point in points",
        ));
    }
    let objs = if a.objects.is_empty() {
        pick_targets(py, &[])?
            .into_iter()
            .filter(|o| o.string("type").is_ok_and(|t| t == "MESH"))
            .collect()
    } else {
        lookup::objects(py, &a.objects)?
    };
    if objs.is_empty() {
        return Err(invalid("no mesh objects available to measure against"));
    }
    let dg = depsgraph(py)?;
    let mut trees = Vec::new();
    for obj in &objs {
        if let Ok((tree, _)) = world_tree(py, obj, &dg) {
            trees.push((obj.string("name")?, tree));
        }
    }
    if trees.is_empty() {
        return Err(invalid("none of the target objects have measurable faces"));
    }
    struct NearestHit {
        dist: f64,
        name: String,
        point: Vec<f64>,
        normal: Vec<f64>,
        face: i64,
    }
    let mut lines = Vec::new();
    for pt in &a.points {
        let mut best: Option<NearestHit> = None;
        for (name, tree) in &trees {
            let hit = match a.max_distance {
                Some(d) => tree.call_method1("find_nearest", (pt.to_vec(), d))?,
                None => tree.call_method1("find_nearest", (pt.to_vec(),))?,
            };
            let loc = hit.get_item(0)?;
            if loc.is_none() {
                continue;
            }
            let dist: f64 = hit.get_item(3)?.extract()?;
            if best.as_ref().is_none_or(|b| dist < b.dist) {
                best = Some(NearestHit {
                    dist,
                    name: name.clone(),
                    point: loc.extract()?,
                    normal: hit.get_item(1)?.extract()?,
                    face: hit.get_item(2)?.extract()?,
                });
            }
        }
        match best {
            Some(h) => lines.push(format!(
                "{} -> {} at {}, dist {}, normal {}, face {}",
                p3(pt),
                h.name,
                p3(&h.point),
                num(h.dist),
                p3(&h.normal),
                h.face
            )),
            None => lines.push(format!("{} -> no surface within range", p3(pt))),
        }
    }
    Ok(Reply::text(lines.join("\n")))
}

fn camera_pick(py: Python<'_>, a: &MeasureArgs) -> OpResult {
    if a.pixels.is_empty() {
        return Err(invalid(
            "camera_pick needs normalized [x, y] coordinates (0..1, top-left origin) in pixels",
        ));
    }
    let bpy = bpy(py)?;
    let scene = bpy.path("context.scene")?;
    let cam = match &a.camera {
        Some(name) => {
            let c = lookup::object(py, name)?;
            if c.string("type")? != "CAMERA" {
                return Err(invalid(format!("'{name}' is not a camera")));
            }
            c
        }
        None => {
            let c = scene.g("camera")?;
            if c.is_none() {
                return Err(invalid("the scene has no active camera"));
            }
            c
        }
    };
    let dg = depsgraph(py)?;
    let locals = PyDict::new(py);
    locals.set_item("scene", &scene)?;
    locals.set_item("cam", &cam)?;
    let cam_name = cam.string("name")?;
    let mut lines = vec![format!("Camera pick via {cam_name}:")];
    for &[px, py_coord] in &a.pixels {
        if !(0.0..=1.0).contains(&px) || !(0.0..=1.0).contains(&py_coord) {
            return Err(invalid(format!(
                "pixel [{px}, {py_coord}] must be normalized in 0..1"
            )));
        }
        locals.set_item("px", px)?;
        locals.set_item("py_c", py_coord)?;
        let (origin, dir): (Vec<f64>, Vec<f64>) = py
            .eval(
                c"(lambda frame, mw: (
                    (lambda tr, br, bl, tl: (
                        (lambda p: (
                            (list(mw.translation), list((p - mw.translation).normalized()))
                            if cam.data.type != 'ORTHO'
                            else (list(p), list((mw.to_3x3() @ __import__('mathutils').Vector((0.0, 0.0, -1.0))).normalized()))
                        ))(tl.lerp(tr, px).lerp(bl.lerp(br, px), py_c))
                    ))(mw @ frame[0], mw @ frame[1], mw @ frame[2], mw @ frame[3])
                ))(cam.data.view_frame(scene=scene), cam.matrix_world)",
                Some(&locals),
                None,
            )?
            .extract()?;
        let res = cast_one(
            py,
            &dg,
            [origin[0], origin[1], origin[2]],
            [dir[0], dir[1], dir[2]],
            a.max_distance,
        )?;
        lines.push(format!("  [{}, {}] -> {res}", num(px), num(py_coord)));
    }
    Ok(Reply::text(lines.join("\n")))
}

fn overlaps(py: Python<'_>, a: &MeasureArgs) -> OpResult {
    let objs: Vec<Obj<'_>> = if a.objects.is_empty() {
        pick_targets(py, &[])?
            .into_iter()
            .filter(|o| o.string("type").is_ok_and(|t| t == "MESH"))
            .collect()
    } else {
        lookup::objects(py, &a.objects)?
    };
    if objs.len() < 2 {
        return Ok(Reply::text("Fewer than two objects: nothing can overlap."));
    }
    if objs.len() > 120 {
        return Err(invalid(format!(
            "{} objects is too many to compare pairwise; name the ones that matter",
            objs.len()
        )));
    }
    let dg = depsgraph(py)?;
    let names: Vec<String> = objs
        .iter()
        .map(|o| o.string("name"))
        .collect::<PyResult<_>>()?;
    let boxes: Vec<Bounds> = objs
        .iter()
        .map(|o| one_bounds(py, o))
        .collect::<Result<_, _>>()?;
    let mut trees: Vec<Option<Option<Obj<'_>>>> = vec![None; objs.len()];
    let mut found = Vec::new();
    let mut skipped = Vec::new();
    for i in 0..objs.len() {
        for j in i + 1..objs.len() {
            let apart = (0..3).any(|k| {
                boxes[i].min[k] > boxes[j].max[k] + 1e-6 || boxes[j].min[k] > boxes[i].max[k] + 1e-6
            });
            if apart {
                continue;
            }
            for k in [i, j] {
                if trees[k].is_none() {
                    let t = world_tree(py, &objs[k], &dg).ok().map(|(t, _)| t);
                    if t.is_none() && !skipped.contains(&names[k]) {
                        skipped.push(names[k].clone());
                    }
                    trees[k] = Some(t);
                }
            }
            if let (Some(Some(ta)), Some(Some(tb))) = (&trees[i], &trees[j]) {
                let n = ta.call_method1("overlap", (tb,))?.len()?;
                if n > 0 {
                    found.push(format!(
                        "{} x {}: {n} triangle pairs cross",
                        names[i], names[j]
                    ));
                }
            }
        }
    }
    let mut text = if found.is_empty() {
        format!("No intersecting surfaces among {} objects.", objs.len())
    } else {
        format!(
            "{} intersecting pair(s) among {} objects:\n{}",
            found.len(),
            objs.len(),
            found.join("\n")
        )
    };
    text.push_str("\nAn object entirely inside another does not count: only crossing surfaces do.");
    if !skipped.is_empty() {
        text.push_str(&format!(
            "\nNot checked (no surface): {}.",
            skipped.join(", ")
        ));
    }
    Ok(Reply::text(text))
}

pub fn run(py: Python<'_>, a: &MeasureArgs) -> OpResult {
    update(py);
    match a.action {
        MeasureAction::Bounds => {
            let objs = if a.objects.is_empty() {
                pick_targets(py, &[])?
            } else {
                lookup::objects(py, &a.objects)?
            };
            if objs.is_empty() {
                return Ok(Reply::text("No visible objects."));
            }
            let mut lines = Vec::new();
            for o in objs.iter().take(200) {
                let b = one_bounds(py, o)?;
                lines.push(format!(
                    "{}: min {} max {} size {}",
                    o.string("name")?,
                    p3(&b.min),
                    p3(&b.max),
                    p3(&b.size())
                ));
            }
            if objs.len() > 1 {
                let all = bounds(py, &objs)?.unwrap();
                lines.push(format!(
                    "all {}: min {} max {} size {} centre {}",
                    objs.len(),
                    p3(&all.min),
                    p3(&all.max),
                    p3(&all.size()),
                    p3(&all.center())
                ));
            }
            Ok(Reply::text(lines.join("\n")))
        }
        MeasureAction::Distance => distance(py, a),
        MeasureAction::Raycast => raycast(py, a),
        MeasureAction::Overlaps => overlaps(py, a),
        MeasureAction::Islands => islands(py, a),
        MeasureAction::Nearest => nearest_points(py, a),
        MeasureAction::CameraPick => camera_pick(py, a),
    }
}
