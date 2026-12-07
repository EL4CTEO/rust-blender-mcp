//! UV unwrapping, packing, projection, transforms, transfer and audits.

use crate::error::{OpErr, OpResult, invalid};
use crate::ops::io::{call_op, op_kwargs};
use crate::ops::mesh::read;
use crate::ops::util::{matrix, mode_set, object_mode, rad, select_only};
use crate::px::{Obj, Px, bpy, foreach_get_f32, foreach_set_f32, num};
use crate::{kwargs, lookup};
use bmcp_geom::{analyze, normal_sums, planar_basis, planar_uvs, transform_uvs, uv_audit};
use bmcp_proto::{Reply, UvArgs, UvMethod};
use pyo3::prelude::*;
use serde_json::{Map, Value, json};

fn unwrap(py: Python<'_>, a: &UvArgs, o: &Obj<'_>) -> Result<(), OpErr> {
    let margin = a.margin.unwrap_or(0.01).clamp(0.0, 0.5);
    let (path, base) = match a.method {
        UvMethod::Smart => (
            "uv.smart_project",
            json!({"angle_limit": rad(a.angle_limit.unwrap_or(66.0)), "island_margin": margin}),
        ),
        UvMethod::Unwrap => (
            "uv.unwrap",
            json!({"method": "ANGLE_BASED", "margin": margin}),
        ),
        UvMethod::Cube => ("uv.cube_project", json!({"scale_to_bounds": true})),
        UvMethod::Cylinder => ("uv.cylinder_project", json!({"scale_to_bounds": true})),
        UvMethod::Sphere => ("uv.sphere_project", json!({"scale_to_bounds": true})),
        UvMethod::Lightmap => (
            "uv.lightmap_pack",
            json!({"PREF_CONTEXT": "ALL_FACES", "PREF_MARGIN_DIV": (margin * 10.0).clamp(0.001, 1.0)}),
        ),
        UvMethod::Pack => ("uv.pack_islands", json!({"margin": margin})),
        UvMethod::Planar | UvMethod::Transform | UvMethod::Transfer | UvMethod::Audit => {
            unreachable!("handled without operators")
        }
    };
    let ops = bpy(py)?.g("ops")?;
    let kw = op_kwargs(py, &ops.path(path)?, base.as_object().unwrap(), &Map::new())?;
    let sel = select_only(py, std::slice::from_ref(o))?;
    let run = || -> Result<(), OpErr> {
        mode_set(py, "EDIT")?;
        let res = call_op(py, "mesh.select_all", &kwargs!(py, "action" => "SELECT"))
            .and_then(|_| call_op(py, path, &kw));
        let back = mode_set(py, "OBJECT");
        res.and(back)
    };
    let res = run();
    sel.restore();
    res
}

/// Vertex positions of a mesh object in world space.
fn world_points(o: &Obj<'_>, co: &[f32]) -> PyResult<Vec<[f64; 3]>> {
    let m = matrix(o)?;
    Ok(co
        .as_chunks::<3>()
        .0
        .iter()
        .map(|p| {
            let (x, y, z) = (p[0] as f64, p[1] as f64, p[2] as f64);
            let row = |r: &Vec<f64>| r[0] * x + r[1] * y + r[2] * z + r[3];
            [row(&m[0]), row(&m[1]), row(&m[2])]
        })
        .collect())
}

fn write_uvs(mesh: &Obj<'_>, uv: &[f32]) -> PyResult<()> {
    let layer = mesh.path("uv_layers.active")?;
    foreach_set_f32(&layer.g("uv")?, "vector", uv)?;
    mesh.call_method0("update")?;
    Ok(())
}

/// Flat projection along an axis, in world space so neighbouring objects
/// with the same physical scale line up.
fn planar(a: &UvArgs, o: &Obj<'_>) -> Result<String, OpErr> {
    if let Some([u, v]) = a.physical_scale
        && !(u > 0.0 && v > 0.0)
    {
        return Err(invalid(
            "physical_scale must be two positive sizes in metres, e.g. [1, 1]",
        ));
    }
    let mesh = o.g("data")?;
    let m = read(&mesh, false)?;
    let co = world_points(o, &m.co)?;
    let (sum, abs) = normal_sums(&m, &co);
    let dominant = |n: [f64; 3]| {
        let i = (0..3).max_by(|x, y| n[*x].total_cmp(&n[*y])).unwrap_or(2);
        let mut d = [0.0; 3];
        // Look from the side the faces point to (front is -Y).
        d[i] = if sum[i] < 0.0 { -1.0 } else { 1.0 };
        (d, ["X", "Y", "Z"][i])
    };
    let axis = a.axis.as_deref().unwrap_or("auto").to_ascii_lowercase();
    let (normal, said) = match axis.as_str() {
        "x" => ([1.0, 0.0, 0.0], "X".to_string()),
        "y" => ([0.0, -1.0, 0.0], "Y".to_string()),
        "z" => ([0.0, 0.0, 1.0], "Z".to_string()),
        "auto" => {
            let (d, name) = dominant(abs);
            (d, format!("{name} (auto)"))
        }
        "normal" => {
            let l = (sum[0] * sum[0] + sum[1] * sum[1] + sum[2] * sum[2]).sqrt();
            let total = abs[0] + abs[1] + abs[2];
            if l > 1e-6 * total.max(1e-12) {
                (
                    sum,
                    format!(
                        "the average normal ({}, {}, {})",
                        num(sum[0] / l),
                        num(sum[1] / l),
                        num(sum[2] / l)
                    ),
                )
            } else {
                let (d, name) = dominant(abs);
                (
                    d,
                    format!("{name} (the normals cancel out, so the main axis)"),
                )
            }
        }
        other => {
            return Err(invalid(format!(
                "unknown axis '{other}' (x, y, z, auto, normal)"
            )));
        }
    };
    let (u, v) = planar_basis(normal);
    let uv = planar_uvs(&co, &m.loop_verts, u, v, a.physical_scale).ok_or_else(|| {
        invalid(format!(
            "'{}' is flat along {said}: the projection has no extent; pick another axis",
            o.string("name").unwrap_or_default()
        ))
    })?;
    write_uvs(&mesh, &uv)?;
    Ok(match a.physical_scale {
        Some([su, sv]) => format!(
            "planar along {said}, one tile = {} x {} m",
            num(su),
            num(sv)
        ),
        None => format!("planar along {said}, fitted to 0-1"),
    })
}

fn transform(a: &UvArgs, o: &Obj<'_>) -> Result<String, OpErr> {
    let scale = a.scale.unwrap_or([1.0, 1.0]);
    if scale.iter().any(|s| *s == 0.0 || !s.is_finite()) {
        return Err(invalid("scale must be two non-zero numbers [u, v]"));
    }
    let offset = a.offset.unwrap_or([0.0, 0.0]);
    let pivot = a.pivot.unwrap_or([0.5, 0.5]);
    let rotation = a.rotation.unwrap_or(0.0);
    let mesh = o.g("data")?;
    let layer = mesh.path("uv_layers.active")?;
    let n = mesh.g("loops")?.len()?;
    let mut uv = foreach_get_f32(&layer.g("uv")?, "vector", n * 2)?;
    transform_uvs(&mut uv, scale, rad(rotation), offset, pivot);
    write_uvs(&mesh, &uv)?;
    let mut said = Vec::new();
    if a.scale.is_some() {
        said.push(format!("scaled {} x {}", num(scale[0]), num(scale[1])));
    }
    if a.rotation.is_some() {
        said.push(format!("rotated {} deg", num(rotation)));
    }
    if a.offset.is_some() {
        said.push(format!("offset ({}, {})", num(offset[0]), num(offset[1])));
    }
    Ok(format!(
        "{} about ({}, {})",
        said.join(", "),
        num(pivot[0]),
        num(pivot[1])
    ))
}

fn transfer(py: Python<'_>, source: &Obj<'_>, o: &Obj<'_>) -> Result<String, OpErr> {
    let ops = bpy(py)?.g("ops")?;
    let kw = op_kwargs(
        py,
        &ops.path("object.data_transfer")?,
        json!({
            "data_type": "UV",
            "use_object_transform": true,
            "loop_mapping": "POLYINTERP_NEAREST",
            "layers_select_src": "ACTIVE",
            "layers_select_dst": "ACTIVE",
        })
        .as_object()
        .unwrap(),
        &Map::new(),
    )?;
    let sel = select_only(py, &[source.clone(), o.clone()])?;
    let res = call_op(py, "object.data_transfer", &kw);
    sel.restore();
    res?;
    Ok(format!(
        "UVs copied from {} (nearest face, interpolated)",
        source.string("name")?
    ))
}

/// Picks the layer to work on: the named one (created when the method writes
/// a fresh layout) or the active one.
fn prepare_layer(py: Python<'_>, a: &UvArgs, o: &Obj<'_>) -> Result<(), OpErr> {
    let name = o.string("name")?;
    let mesh = o.g("data")?;
    if mesh.g("polygons")?.len()? == 0 {
        return Err(invalid(format!("'{name}' has no faces to unwrap")));
    }
    let keeps = matches!(a.method, UvMethod::Pack | UvMethod::Transform);
    let layers = mesh.g("uv_layers")?;
    if let Some(layer) = &a.layer {
        let found = layers.call_method1("get", (layer.as_str(),))?;
        let found = if !found.is_none() {
            found
        } else if keeps {
            return Err(invalid(format!(
                "'{name}' has no UV layer '{layer}' to {}",
                if a.method == UvMethod::Pack {
                    "pack"
                } else {
                    "transform"
                }
            )));
        } else {
            layers.call_method("new", (), Some(&kwargs!(py, "name" => layer.as_str())))?
        };
        if found.is_none() {
            return Err(invalid(format!(
                "'{name}' cannot take another UV layer (the limit is 8)"
            )));
        }
        layers.setattr("active", &found)?;
    } else if layers.len()? == 0 {
        if keeps {
            return Err(invalid(format!(
                "'{name}' has no UVs to {}; unwrap it first",
                if a.method == UvMethod::Pack {
                    "pack"
                } else {
                    "transform"
                }
            )));
        }
        layers.call_method("new", (), Some(&kwargs!(py, "name" => "UVMap")))?;
    }
    Ok(())
}

pub fn run(py: Python<'_>, a: &UvArgs) -> OpResult {
    if a.method == UvMethod::Audit {
        return audit(py, a);
    }
    if a.method == UvMethod::Transform
        && a.scale.is_none()
        && a.offset.is_none()
        && a.rotation.is_none()
    {
        return Err(invalid(
            "transform needs scale [u, v], offset [u, v] or rotation (degrees)",
        ));
    }
    object_mode(py)?;
    let mut objs = lookup::meshes(py, &a.objects)?;
    let source = match (&a.method, &a.source) {
        (UvMethod::Transfer, None) => {
            return Err(invalid("transfer needs the source object to copy UVs from"));
        }
        (UvMethod::Transfer, Some(s)) => {
            let src = lookup::meshes(py, std::slice::from_ref(s))?
                .into_iter()
                .next()
                .ok_or_else(|| invalid(format!("no mesh object '{s}'")))?;
            let src_name = src.string("name")?;
            if src.path("data.uv_layers")?.len()? == 0 {
                return Err(invalid(format!(
                    "source '{src_name}' has no UVs to transfer; unwrap it first"
                )));
            }
            objs.retain(|o| o.string("name").is_ok_and(|n| n != src_name));
            if objs.is_empty() {
                return Err(invalid("transfer needs target objects besides the source"));
            }
            Some(src)
        }
        _ => None,
    };
    let mut lines = Vec::new();
    for o in &objs {
        let name = o.string("name")?;
        prepare_layer(py, a, o)?;
        let how = match a.method {
            UvMethod::Planar => Some(planar(a, o)?),
            UvMethod::Transform => Some(transform(a, o)?),
            UvMethod::Transfer => Some(transfer(py, source.as_ref().unwrap(), o)?),
            _ => {
                unwrap(py, a, o)?;
                None
            }
        };
        let mesh = o.g("data")?;
        let layer = mesh
            .path("uv_layers.active")
            .and_then(|l| l.string("name"))
            .unwrap_or_default();
        let stats = analyze(&read(&mesh, true)?);
        let mut line = format!("{name}: layer {layer}, {} faces", stats.faces);
        if let Some(how) = how {
            line.push_str(&format!(", {how}"));
        }
        if let Some(uv) = &stats.uv {
            if uv.collapsed_faces > 0 {
                line.push_str(&format!(", {} faces without UV area", uv.collapsed_faces));
            }
            if uv.outside > 0 {
                line.push_str(&format!(", {} corners outside 0-1", uv.outside));
            }
            if uv.collapsed_faces == 0 && uv.outside == 0 {
                line.push_str(", all inside 0-1");
            }
        }
        lines.push(line);
    }
    Ok(Reply::text(format!(
        "{:?} UVs:\n{}",
        a.method,
        lines.join("\n")
    )))
}

/// Corners whose shading normal leaves the face normal: smooth shading or
/// custom normals.
fn corner_normal_stats(mesh: &Obj<'_>) -> Option<(usize, usize)> {
    let nl = mesh.g("loops").ok()?.len().ok()?;
    let np = mesh.g("polygons").ok()?.len().ok()?;
    let corners = foreach_get_f32(&mesh.g("corner_normals").ok()?, "vector", nl * 3).ok()?;
    let faces = foreach_get_f32(&mesh.g("polygon_normals").ok()?, "vector", np * 3).ok()?;
    let starts = crate::px::foreach_get_i32(&mesh.g("polygons").ok()?, "loop_start", np).ok()?;
    let (mut smooth, mut flat) = (0, 0);
    for f in 0..np {
        let start = starts[f] as usize;
        let end = starts.get(f + 1).map(|s| *s as usize).unwrap_or(nl);
        let n = &faces[f * 3..f * 3 + 3];
        for c in start..end {
            let k = &corners[c * 3..c * 3 + 3];
            let d = n[0] * k[0] + n[1] * k[1] + n[2] * k[2];
            if d < 0.99985 {
                smooth += 1;
            } else {
                flat += 1;
            }
        }
    }
    Some((smooth, flat))
}

fn audit(py: Python<'_>, a: &UvArgs) -> OpResult {
    let objs = if a.objects.is_empty() {
        bpy(py)?
            .path("context.scene.objects")?
            .each()?
            .into_iter()
            .filter(|o| o.string("type").is_ok_and(|t| t == "MESH"))
            .collect()
    } else {
        lookup::meshes(py, &a.objects)?
    };
    if objs.is_empty() {
        return Ok(Reply::text("No mesh objects to audit."));
    }
    let mut lines = Vec::new();
    let mut report = Vec::new();
    let mut problems = 0usize;
    for o in objs.iter().take(500) {
        let name = o.string("name")?;
        if o.string("mode").unwrap_or_default() == "EDIT" {
            let _ = o.call_method0("update_from_editmode");
        }
        let mesh = o.g("data")?;
        let layers = mesh.g("uv_layers")?;
        let names: Vec<String> = layers
            .each()?
            .iter()
            .map(|l| l.string("name"))
            .collect::<PyResult<_>>()?;
        let layer = match &a.layer {
            Some(l) => {
                let found = layers.call_method1("get", (l.as_str(),))?;
                (!found.is_none()).then_some(found)
            }
            None => layers.opt("active")?,
        };
        let mut data = read(&mesh, false)?;
        if let Some(l) = &layer {
            data.uv = Some(foreach_get_f32(
                &l.g("uv")?,
                "vector",
                data.loop_verts.len() * 2,
            )?);
        }
        let faces = data.faces();
        let has_custom = mesh.b("has_custom_normals").unwrap_or(false);
        let corners = corner_normal_stats(&mesh);
        let mut issues = Vec::new();
        let mut entry = Map::new();
        entry.insert("object".into(), json!(name));
        entry.insert("faces".into(), json!(faces));
        entry.insert("layers".into(), json!(names));
        entry.insert(
            "layer".into(),
            match &layer {
                Some(l) => json!(l.string("name")?),
                None => Value::Null,
            },
        );
        entry.insert("has_uv".into(), json!(layer.is_some()));
        match uv_audit(&data) {
            Some(u) => {
                entry.insert("coverage".into(), json!((u.coverage * 1e4).round() / 1e4));
                entry.insert("zero_area_faces".into(), json!(u.zero_area_faces));
                entry.insert("flipped_faces".into(), json!(u.flipped_faces));
                entry.insert("outside_corners".into(), json!(u.outside_corners));
                entry.insert("islands".into(), json!(u.islands));
                entry.insert("islands_outside".into(), json!(u.islands_outside));
                if u.zero_area_faces > 0 {
                    issues.push(format!("{} zero-area UV faces", u.zero_area_faces));
                }
                if u.islands_outside > 0 {
                    issues.push(format!(
                        "{} of {} islands outside 0-1",
                        u.islands_outside, u.islands
                    ));
                }
                if u.flipped_faces > 0 {
                    issues.push(format!("{} mirrored UV faces", u.flipped_faces));
                }
                if u.coverage > 1.0001 {
                    issues.push("UV area above 1: tiling or overlaps".into());
                }
                lines.push(format!(
                    "{name}: layer {}{}, {faces} faces, {} islands, coverage {}%",
                    entry["layer"].as_str().unwrap_or_default(),
                    if names.len() > 1 {
                        format!(" of {}", names.len())
                    } else {
                        String::new()
                    },
                    u.islands,
                    num(u.coverage * 100.0)
                ));
            }
            None => {
                issues.push(match &a.layer {
                    Some(l) => format!("no UV layer '{l}'"),
                    None => "no UV layer".into(),
                });
                lines.push(format!("{name}: {faces} faces"));
            }
        }
        entry.insert("has_custom_normals".into(), json!(has_custom));
        if let Some((smooth, flat)) = corners {
            entry.insert(
                "corner_normals".into(),
                json!({"smooth_corners": smooth, "flat_corners": flat}),
            );
        }
        if has_custom {
            issues.push("custom split normals".into());
        }
        if !issues.is_empty() {
            problems += 1;
            let last = lines.last_mut().unwrap();
            last.push_str(&format!(" | {}", issues.join(", ")));
        }
        entry.insert("issues".into(), json!(issues));
        report.push(Value::Object(entry));
    }
    let mut text = format!(
        "UV audit of {} mesh(es), {problems} with findings:\n{}",
        report.len(),
        lines.join("\n")
    );
    if objs.len() > 500 {
        text.push_str(&format!("\n... {} more not audited", objs.len() - 500));
    }
    Ok(Reply {
        text,
        data: Some(json!({"objects": report})),
        blobs: Vec::new(),
    })
}
