//! Compact scene summary: a header and one line per object.

use crate::error::OpResult;
use crate::lookup::{by_name, glob};
use crate::px::{Obj, Px, bpy, num};
use crate::rna::floats;
use bmcp_proto::{Reply, SceneArgs};
use pyo3::prelude::*;

const DEFAULT_FIELDS: &[&str] = &["loc", "dims", "geo", "mats", "mods", "parent"];

fn v3(v: &Obj<'_>) -> String {
    match floats(v) {
        Some(f) => format!(
            "({})",
            f.iter().map(|x| num(*x)).collect::<Vec<_>>().join(", ")
        ),
        None => "?".into(),
    }
}

fn names(coll: &Obj<'_>) -> PyResult<Vec<String>> {
    coll.each()?.iter().map(|o| o.string("name")).collect()
}

/// Vertex, face and triangle counts of a mesh datablock.
pub fn mesh_counts(mesh: &Obj<'_>) -> PyResult<(usize, usize, usize)> {
    // A face with n corners makes n - 2 triangles, so tris = corners - 2 * faces.
    let faces = mesh.g("polygons")?.len()?;
    let tris = mesh.g("loops")?.len()?.saturating_sub(2 * faces);
    Ok((mesh.g("vertices")?.len()?, faces, tris))
}

fn collection_tree(coll: &Obj<'_>, depth: usize, out: &mut Vec<String>) -> PyResult<()> {
    if out.len() >= 30 {
        return Ok(());
    }
    out.push(format!(
        "{}{} ({})",
        "  ".repeat(depth),
        coll.string("name")?,
        coll.g("objects")?.len()?
    ));
    for child in coll.g("children")?.each()? {
        collection_tree(&child, depth + 1, out)?;
    }
    Ok(())
}

fn object_line(o: &Obj<'_>, fields: &[String]) -> PyResult<String> {
    let kind = o.string("type")?;
    let mut parts = vec![o.string("name")?, kind.clone()];
    for f in fields {
        match f.as_str() {
            "loc" => parts.push(format!("loc {}", v3(&o.g("location")?))),
            "rot" => {
                let deg: Vec<String> = floats(&o.g("rotation_euler")?)
                    .unwrap_or_default()
                    .iter()
                    .map(|r| num(r.to_degrees()))
                    .collect();
                parts.push(format!("rot ({}) deg", deg.join(", ")));
            }
            "scale" => parts.push(format!("scale {}", v3(&o.g("scale")?))),
            "dims" => parts.push(format!("dims {}", v3(&o.g("dimensions")?))),
            "geo" => {
                if kind == "MESH"
                    && let Some(mesh) = o.opt("data")?
                {
                    let (v, f, t) = mesh_counts(&mesh)?;
                    parts.push(format!("{v}v {f}f {t}t"));
                }
            }
            "mats" => {
                let slots = o.g("material_slots")?;
                if slots.len()? > 0 {
                    let n: Vec<String> = names(&slots)?
                        .into_iter()
                        .map(|n| if n.is_empty() { "<empty>".into() } else { n })
                        .collect();
                    parts.push(format!("mats [{}]", n.join(", ")));
                }
            }
            "mods" => {
                let mods = o.g("modifiers")?;
                if mods.len()? > 0 {
                    let list: Vec<String> = mods
                        .each()?
                        .iter()
                        .map(|m| Ok(format!("{}:{}", m.string("name")?, m.string("type")?)))
                        .collect::<PyResult<_>>()?;
                    parts.push(format!("mods [{}]", list.join(", ")));
                }
            }
            "parent" => {
                if let Some(p) = o.opt("parent")? {
                    parts.push(format!("parent {}", p.string("name")?));
                }
            }
            "coll" => parts.push(format!(
                "in [{}]",
                names(&o.g("users_collection")?)?.join(", ")
            )),
            "vis" => {
                let mut flags = Vec::new();
                if o.b("hide_viewport")? {
                    flags.push("viewport-off");
                }
                if o.b("hide_render")? {
                    flags.push("render-off");
                }
                if o.call_method0("hide_get")
                    .and_then(|h| h.is_truthy())
                    .unwrap_or(false)
                {
                    flags.push("hidden");
                }
                if !flags.is_empty() {
                    parts.push(flags.join(","));
                }
            }
            "data" => {
                if let Some(d) = o.opt("data")? {
                    parts.push(format!(
                        "data {} ({} users)",
                        d.string("name")?,
                        d.i("users")?
                    ));
                }
            }
            "anim" => {
                if let Some(ad) = o.opt("animation_data")? {
                    if let Some(action) = ad.opt("action")? {
                        parts.push(format!("action {}", action.string("name")?));
                    }
                    let drivers = ad.g("drivers")?.len()?;
                    if drivers > 0 {
                        parts.push(format!("{drivers} drivers"));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(parts.join("  "))
}

pub fn run(py: Python<'_>, a: &SceneArgs) -> OpResult {
    let bpy = bpy(py)?;
    let data = bpy.g("data")?;
    let context = bpy.g("context")?;
    let scene = context.g("scene")?;
    let mut out = String::new();

    let render = scene.g("render")?;
    let fps = render.f("fps")? / render.f("fps_base")?;
    let file = data.string("filepath")?;
    out.push_str(&format!(
        "scene \"{}\" | frame {} [{}-{}] {} fps | engine {} | {}x{} | units {} x{}\n",
        scene.string("name")?,
        scene.i("frame_current")?,
        scene.i("frame_start")?,
        scene.i("frame_end")?,
        num(fps),
        render.string("engine")?,
        render.i("resolution_x")?,
        render.i("resolution_y")?,
        scene.path("unit_settings.system")?.extract::<String>()?,
        num(scene.path("unit_settings.scale_length")?.extract::<f64>()?),
    ));
    out.push_str(&format!(
        "file {}{}\n",
        if file.is_empty() {
            "<unsaved>".to_string()
        } else {
            file
        },
        if crate::runtime::is_dirty(py) {
            " (unsaved changes)"
        } else {
            ""
        }
    ));
    let view_layer = context.g("view_layer")?;
    let active = view_layer.path("objects.active")?;
    let selected: Vec<String> = match context.getattr("selected_objects") {
        Ok(sel) => names(&sel)?,
        Err(_) => scene
            .g("objects")?
            .each()?
            .iter()
            .filter(|o| {
                o.call_method0("select_get")
                    .and_then(|s| s.is_truthy())
                    .unwrap_or(false)
            })
            .map(|o| o.string("name"))
            .collect::<PyResult<_>>()?,
    };
    out.push_str(&format!(
        "active {} | mode {} | selected {}{}\n",
        if active.is_none() {
            "none".to_string()
        } else {
            active.string("name")?
        },
        context.string("mode").unwrap_or_else(|_| "OBJECT".into()),
        selected.len(),
        if selected.is_empty() {
            String::new()
        } else {
            format!(
                ": {}",
                selected
                    .iter()
                    .take(12)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    ));
    let cam = scene
        .opt("camera")?
        .map(|c| c.string("name"))
        .transpose()?
        .unwrap_or_else(|| "none".into());
    let world = scene
        .opt("world")?
        .map(|w| w.string("name"))
        .transpose()?
        .unwrap_or_else(|| "none".into());
    out.push_str(&format!("camera {cam} | world {world}\n"));

    let mut tree = Vec::new();
    collection_tree(&scene.g("collection")?, 0, &mut tree)?;
    out.push_str("collections (objects):\n");
    for line in tree {
        out.push_str(&format!("  {line}\n"));
    }
    let counts: Vec<String> = [
        "meshes",
        "materials",
        "images",
        "node_groups",
        "actions",
        "armatures",
        "cameras",
        "lights",
        "scenes",
    ]
    .iter()
    .filter_map(|k| {
        data.g(k)
            .and_then(|c| c.len())
            .ok()
            .filter(|n| *n > 0)
            .map(|n| format!("{n} {k}"))
    })
    .collect();
    out.push_str(&format!("data: {}\n", counts.join(", ")));

    // Objects.
    let source = match &a.collection {
        Some(c) => by_name(&data.g("collections")?, "collection", c)?.g("all_objects")?,
        None => scene.g("objects")?,
    };
    let types: Vec<String> = a.types.iter().map(|t| t.to_uppercase()).collect();
    let mut rows: Vec<(String, Obj<'_>)> = Vec::new();
    for o in source.each()? {
        let name = o.string("name")?;
        if a.name.as_ref().is_some_and(|p| !glob(p, &name)) {
            continue;
        }
        if !types.is_empty() && !types.contains(&o.string("type")?) {
            continue;
        }
        if a.selected && !selected.contains(&name) {
            continue;
        }
        if let Some(pat) = &a.material {
            let has_mat = o
                .g("material_slots")
                .and_then(|s| s.each())
                .map(|slots| {
                    slots.iter().any(|s| {
                        s.opt("material")
                            .ok()
                            .flatten()
                            .and_then(|m| m.string("name").ok())
                            .is_some_and(|mn| glob(pat, &mn))
                    })
                })
                .unwrap_or(false);
            if !has_mat {
                continue;
            }
        }
        rows.push((name, o));
    }
    rows.sort_by(|x, y| x.0.cmp(&y.0));
    let total = rows.len();
    let limit = a.limit.unwrap_or(100).max(1);
    let fields: Vec<String> = if a.fields.is_empty() {
        DEFAULT_FIELDS.iter().map(|s| s.to_string()).collect()
    } else {
        a.fields.clone()
    };
    let shown: Vec<&(String, Obj<'_>)> = rows.iter().skip(a.offset).take(limit).collect();
    if total == 0 {
        out.push_str("objects: none match\n");
    } else {
        out.push_str(&format!(
            "objects {}-{} of {}:\n",
            a.offset + 1,
            a.offset + shown.len(),
            total
        ));
        for (_, o) in &shown {
            out.push_str(&object_line(o, &fields)?);
            out.push('\n');
        }
        if a.offset + shown.len() < total {
            out.push_str(&format!(
                "... {} more (use offset={})\n",
                total - a.offset - shown.len(),
                a.offset + shown.len()
            ));
        }
    }
    Ok(Reply::text(out))
}
