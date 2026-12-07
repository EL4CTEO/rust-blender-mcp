//! Principled materials from plain values and texture files, without
//! touching nodes by hand.

use crate::error::{OpResult, invalid};
use crate::lookup;
use crate::ops::nodes;
use crate::ops::util::{assign_material, rad};
use crate::px::{Obj, Px, bpy, num};
use crate::rna::floats;
use bmcp_proto::{MaterialAction, MaterialArgs, NodeSpec, Reply};
use pyo3::prelude::*;
use serde_json::{Map, Value, json};

/// channel, node id, Principled input, holds data rather than colour.
const CHANNELS: &[(&str, &str, &str, bool)] = &[
    ("base_color", "Base Color Texture", "Base Color", false),
    ("roughness", "Roughness Texture", "Roughness", true),
    ("metallic", "Metallic Texture", "Metallic", true),
    ("normal", "Normal Texture", "Normal", true),
    ("emission", "Emission Texture", "Emission Color", false),
    ("alpha", "Alpha Texture", "Alpha", true),
];

pub(crate) fn find_node<'py>(tree: &Obj<'py>, idname: &str) -> PyResult<Option<Obj<'py>>> {
    for n in tree.g("nodes")?.each()? {
        if n.string("bl_idname")? == idname {
            return Ok(Some(n));
        }
    }
    Ok(None)
}

fn color(v: &[f64], what: &str) -> Result<Vec<f64>, crate::error::OpErr> {
    match v.len() {
        3 => Ok(vec![v[0], v[1], v[2], 1.0]),
        4 => Ok(v.to_vec()),
        n => Err(invalid(format!(
            "{what} needs [r, g, b] or [r, g, b, a], got {n} numbers"
        ))),
    }
}

fn set(py: Python<'_>, a: &MaterialArgs) -> OpResult {
    let name = a
        .name
        .as_deref()
        .ok_or_else(|| invalid("set needs the material name"))?;
    let policy = a.linked_policy.as_deref().unwrap_or("warn");
    if !matches!(policy, "warn" | "error" | "unlink") {
        return Err(invalid(format!(
            "unknown linked_policy '{policy}' (warn, error, unlink)"
        )));
    }
    for (what, v) in [("uv_scale", a.uv_scale), ("uv_offset", a.uv_offset)] {
        if v.is_some_and(|v| v.iter().any(|x| !x.is_finite())) {
            return Err(invalid(format!("{what} needs two finite numbers [u, v]")));
        }
    }
    if a.uv_rotation.is_some_and(|r| !r.is_finite()) {
        return Err(invalid("uv_rotation needs a finite number of degrees"));
    }
    if a.uv_scale.is_some_and(|v| v.contains(&0.0)) {
        return Err(invalid(
            "uv_scale cannot be zero: the texture would collapse",
        ));
    }
    let data = bpy(py)?.g("data")?;
    // Resolve the objects first so a typo creates nothing.
    let objects = if a.objects.is_empty() {
        Vec::new()
    } else {
        lookup::objects(py, &a.objects)?
    };
    for (channel, value) in &a.textures {
        if !CHANNELS.iter().any(|(c, ..)| c == channel) {
            return Err(invalid(format!(
                "unknown texture channel '{channel}' (base_color, roughness, metallic, normal, emission, alpha)"
            )));
        }
        if !value.is_string() {
            return Err(invalid(format!(
                "textures.{channel} must be an image file path or image name"
            )));
        }
    }
    let existed = !data.g("materials")?.call_method1("get", (name,))?.is_none();
    let (tree, label) = nodes::resolve(py, &format!("material:{name}"), true, "ShaderNodeTree")?;
    let mut node_list: Vec<Value> = Vec::new();
    let mut links: Vec<Value> = Vec::new();
    let mut bsdf_def = Map::new();
    let (bsdf, fresh) = match find_node(&tree, "ShaderNodeBsdfPrincipled")? {
        Some(n) => (n.string("name")?, false),
        None => {
            if existed && tree.g("nodes")?.len()? > 1 {
                return Err(invalid(format!(
                    "material '{name}' has a custom node setup without a Principled BSDF; edit it with the nodes tool"
                )));
            }
            bsdf_def.insert("type".into(), json!("ShaderNodeBsdfPrincipled"));
            let out = match find_node(&tree, "ShaderNodeOutputMaterial")? {
                Some(n) => n.string("name")?,
                None => {
                    node_list
                        .push(json!({"id": "Material Output", "type": "ShaderNodeOutputMaterial"}));
                    "Material Output".into()
                }
            };
            links.push(json!(["Principled BSDF", "BSDF", out, "Surface"]));
            ("Principled BSDF".to_string(), true)
        }
    };
    let mut inputs = Map::new();
    let mut said: Vec<String> = Vec::new();
    let base = match &a.base_color {
        Some(c) => Some(color(c, "base_color")?),
        None => None,
    };
    if let Some(c) = &base {
        inputs.insert("Base Color".into(), json!(c));
        said.push(format!(
            "base colour ({}, {}, {})",
            num(c[0]),
            num(c[1]),
            num(c[2])
        ));
    }
    for (label, key, v) in [
        ("metallic", "Metallic", a.metallic),
        ("roughness", "Roughness", a.roughness),
        ("alpha", "Alpha", a.alpha),
        ("transmission", "Transmission Weight", a.transmission),
        ("ior", "IOR", a.ior),
        (
            "emission strength",
            "Emission Strength",
            a.emission_strength,
        ),
    ] {
        if let Some(v) = v {
            inputs.insert(key.into(), json!(v));
            said.push(format!("{label} {}", num(v)));
        }
    }
    if let Some(e) = &a.emission {
        let c = color(e, "emission")?;
        inputs.insert("Emission Color".into(), json!(c));
        said.push(format!(
            "emission ({}, {}, {})",
            num(c[0]),
            num(c[1]),
            num(c[2])
        ));
    }
    let mut auto_strength = false;
    // An emission colour does nothing at the default strength of zero.
    if (a.emission.is_some() || a.textures.contains_key("emission"))
        && a.emission_strength.is_none()
    {
        let current = if fresh {
            0.0
        } else {
            tree.g("nodes")?
                .get_item(bsdf.as_str())
                .and_then(|n| {
                    n.g("inputs")?
                        .get_item("Emission Strength")?
                        .f("default_value")
                })
                .unwrap_or(0.0)
        };
        if current == 0.0 {
            inputs.insert("Emission Strength".into(), json!(1.0));
            auto_strength = true;
        }
    }
    let (warnings, unlinked) = if fresh {
        (Vec::new(), Vec::new())
    } else {
        let node = tree.g("nodes")?.get_item(bsdf.as_str())?;
        linked_inputs(&tree, &node, &mut inputs, a, policy, auto_strength, name)?
    };
    let mut data_nodes = Vec::new();
    if !a.textures.is_empty() {
        node_list.push(json!({"id": "Texture Coordinate", "type": "ShaderNodeTexCoord"}));
        node_list.push(json!({"id": "Mapping", "type": "ShaderNodeMapping"}));
        links.push(json!(["Texture Coordinate", "UV", "Mapping", "Vector"]));
    }
    for (channel, id, input, is_data) in CHANNELS {
        let Some(image) = a.textures.get(*channel) else {
            continue;
        };
        node_list.push(json!({"id": id, "type": "ShaderNodeTexImage", "props": {"image": image}}));
        links.push(json!(["Mapping", "Vector", id, "Vector"]));
        if *channel == "normal" {
            node_list.push(json!({"id": "Normal Map", "type": "ShaderNodeNormalMap"}));
            links.push(json!([id, "Color", "Normal Map", "Color"]));
            links.push(json!(["Normal Map", "Normal", bsdf, "Normal"]));
        } else {
            links.push(json!([id, "Color", bsdf, input]));
        }
        if *is_data {
            data_nodes.push(*id);
        }
        said.push(format!("{channel} texture"));
    }
    bsdf_def.insert("id".into(), json!(bsdf));
    bsdf_def.insert("inputs".into(), Value::Object(inputs));
    node_list.insert(0, Value::Object(bsdf_def));
    let spec: NodeSpec = serde_json::from_value(json!({"nodes": node_list, "links": links}))
        .expect("material spec is valid");
    nodes::apply(py, &tree, &label, &spec, false)?;
    let tree_nodes = tree.g("nodes")?;
    for id in data_nodes {
        if let Ok(image) = tree_nodes.get_item(id).and_then(|n| n.g("image")) {
            let _ = image
                .path("colorspace_settings")
                .and_then(|c| c.setattr("name", "Non-Color"));
        }
    }
    let mapping = if a.uv_scale.is_some() || a.uv_offset.is_some() || a.uv_rotation.is_some() {
        Some(map_textures(&tree, a)?)
    } else {
        None
    };
    let material = lookup::by_name(&data.g("materials")?, "material", name)?;
    // Solid-mode viewports and the look tool show these, not the nodes.
    if let Some(c) = &base {
        let _ = material.setattr("diffuse_color", c.clone());
    }
    if let Some(v) = a.metallic {
        let _ = material.setattr("metallic", v);
    }
    if let Some(v) = a.roughness {
        let _ = material.setattr("roughness", v);
    }
    for o in &objects {
        assign_material(o, &material, a.slot)?;
    }
    let mut text = format!(
        "Material {} {}",
        material.string("name")?,
        if existed { "updated" } else { "created" }
    );
    if !said.is_empty() {
        text.push_str(&format!(": {}", said.join(", ")));
    }
    text.push('.');
    if !objects.is_empty() {
        text.push_str(&format!(" Assigned to {} object(s).", objects.len()));
    }
    if !unlinked.is_empty() {
        text.push_str(&format!(
            " Unlinked {} to set the value.",
            unlinked.join(", ")
        ));
    }
    for w in &warnings {
        text.push_str(&format!(" Warning: {w}"));
    }
    let mut out = Map::new();
    out.insert("material".into(), json!(material.string("name")?));
    out.insert("created".into(), json!(!existed));
    if !unlinked.is_empty() {
        out.insert("unlinked".into(), json!(unlinked));
    }
    if !warnings.is_empty() {
        out.insert("warnings".into(), json!(warnings));
    }
    if let Some((said, info)) = mapping {
        text.push_str(&format!(" {said}"));
        out.insert("mapping".into(), info);
    } else if !a.textures.is_empty() {
        text.push_str(" Textures need UVs on the object; set the tiling with uv_scale.");
    }
    Ok(Reply {
        text,
        data: Some(Value::Object(out)),
        blobs: Vec::new(),
    })
}

/// Principled input names and the texture channel that drives each.
fn channel_of(input: &str) -> Option<&'static str> {
    CHANNELS
        .iter()
        .find(|(_, _, i, _)| *i == input)
        .map(|(c, ..)| *c)
}

/// Applies linked_policy to the values about to be written on inputs that a
/// link already drives. Returns the warnings and the inputs unlinked.
fn linked_inputs(
    tree: &Obj<'_>,
    node: &Obj<'_>,
    inputs: &mut Map<String, Value>,
    a: &MaterialArgs,
    policy: &str,
    auto_strength: bool,
    material: &str,
) -> Result<(Vec<String>, Vec<String>), crate::error::OpErr> {
    let sockets = node.g("inputs")?;
    let mut conflicts = Vec::new();
    for key in inputs.keys().cloned().collect::<Vec<_>>() {
        // A texture given in the same call replaces the link on purpose.
        if channel_of(&key).is_some_and(|c| a.textures.contains_key(c)) {
            continue;
        }
        let Ok(sock) = sockets.get_item(key.as_str()) else {
            continue;
        };
        if !sock.b("is_linked")? {
            continue;
        }
        if auto_strength && key == "Emission Strength" {
            inputs.remove(&key);
            continue;
        }
        let from = sock
            .g("links")?
            .each()?
            .first()
            .and_then(|l| l.path("from_node.name").ok())
            .and_then(|n| n.extract::<String>().ok())
            .unwrap_or_default();
        conflicts.push((key, sock, from));
    }
    let (mut warnings, mut unlinked) = (Vec::new(), Vec::new());
    if conflicts.is_empty() {
        return Ok((warnings, unlinked));
    }
    match policy {
        "error" => {
            let list: Vec<String> = conflicts
                .iter()
                .map(|(k, _, from)| format!("{k} (driven by '{from}')"))
                .collect();
            return Err(invalid(format!(
                "material '{material}': {} linked, so linked_policy=error refuses to set a value there. Use linked_policy=unlink to remove the link and set the value, or leave the value out.",
                list.join(", ")
            )));
        }
        "unlink" => {
            let links = tree.g("links")?;
            for (key, sock, _) in conflicts {
                for link in sock.g("links")?.each()? {
                    links.call_method1("remove", (link,))?;
                }
                unlinked.push(key);
            }
        }
        _ => {
            for (key, _, from) in conflicts {
                warnings.push(format!(
                    "{key} is driven by '{from}', so the value is stored but has no effect (linked_policy=unlink replaces the link)."
                ));
            }
        }
    }
    Ok((warnings, unlinked))
}

fn node_input<'py>(node: &Obj<'py>, name: &str) -> PyResult<Obj<'py>> {
    node.g("inputs")?.get_item(name)
}

/// Feeds every image texture of the tree from one Texture Coordinate ->
/// Mapping chain and writes uv_scale, uv_offset and uv_rotation on it.
fn map_textures(tree: &Obj<'_>, a: &MaterialArgs) -> Result<(String, Value), crate::error::OpErr> {
    let nodes = tree.g("nodes")?;
    let links = tree.g("links")?;
    let images: Vec<Obj<'_>> = nodes
        .each()?
        .into_iter()
        .filter(|n| {
            n.string("bl_idname")
                .is_ok_and(|t| t == "ShaderNodeTexImage")
        })
        .collect();
    if images.is_empty() {
        return Ok((
            "The material has no image textures, so uv_scale, uv_offset and uv_rotation were not applied.".into(),
            json!({"images": []}),
        ));
    }
    let named = nodes.call_method1("get", ("Mapping",))?;
    let mapping = if !named.is_none() && named.string("bl_idname")? == "ShaderNodeMapping" {
        named
    } else if let Some(n) = find_node(tree, "ShaderNodeMapping")? {
        n
    } else {
        let n = nodes.call_method1("new", ("ShaderNodeMapping",))?;
        n.setattr("name", "Mapping")?;
        let locs: Vec<Vec<f64>> = images
            .iter()
            .filter_map(|i| i.g("location").ok()?.extract().ok())
            .collect();
        let x = locs.iter().map(|l| l[0]).fold(0.0f64, f64::min);
        let y = locs.first().map(|l| l[1]).unwrap_or(0.0);
        n.setattr("location", vec![x - 300.0, y])?;
        n
    };
    let mapping_name = mapping.string("name")?;
    let vector_in = node_input(&mapping, "Vector")?;
    if !vector_in.b("is_linked")? {
        let coord = match find_node(tree, "ShaderNodeTexCoord")? {
            Some(n) => n,
            None => {
                let n = nodes.call_method1("new", ("ShaderNodeTexCoord",))?;
                n.setattr("name", "Texture Coordinate")?;
                let loc: Vec<f64> = mapping.g("location")?.extract()?;
                n.setattr("location", vec![loc[0] - 220.0, loc[1]])?;
                n
            }
        };
        links.call_method1("new", (coord.g("outputs")?.get_item("UV")?, &vector_in))?;
    }
    let out = mapping.g("outputs")?.get_item("Vector")?;
    let (mut fed, mut kept) = (Vec::new(), Vec::new());
    for image in &images {
        let name = image.string("name")?;
        let sock = node_input(image, "Vector")?;
        let source = sock
            .g("links")?
            .each()?
            .first()
            .and_then(|l| l.path("from_node.name").ok())
            .and_then(|n| n.extract::<String>().ok());
        match source {
            None => {
                links.call_method1("new", (&out, &sock))?;
                fed.push(name);
            }
            Some(s) if s == mapping_name => fed.push(name),
            Some(s) => kept.push(format!("{name} (fed by '{s}')")),
        }
    }
    let mut info = Map::new();
    let mut said = Vec::new();
    if let Some([u, v]) = a.uv_scale {
        node_input(&mapping, "Scale")?.setattr("default_value", vec![u, v, 1.0])?;
        info.insert("scale".into(), json!([u, v, 1.0]));
        said.push(format!("scale {} x {}", num(u), num(v)));
    }
    if let Some([u, v]) = a.uv_offset {
        node_input(&mapping, "Location")?.setattr("default_value", vec![u, v, 0.0])?;
        info.insert("location".into(), json!([u, v, 0.0]));
        said.push(format!("offset ({}, {})", num(u), num(v)));
    }
    if let Some(r) = a.uv_rotation {
        node_input(&mapping, "Rotation")?.setattr("default_value", vec![0.0, 0.0, rad(r)])?;
        info.insert("rotation_deg".into(), json!(r));
        said.push(format!("rotation {} deg", num(r)));
    }
    info.insert("node".into(), json!(mapping_name));
    info.insert("images".into(), json!(fed));
    if !kept.is_empty() {
        info.insert("skipped".into(), json!(kept));
    }
    let mut text = format!(
        "Texture mapping '{mapping_name}': {} on {} image texture(s).",
        said.join(", "),
        fed.len()
    );
    if !kept.is_empty() {
        text.push_str(&format!(
            " Left alone because another node feeds them: {}.",
            kept.join(", ")
        ));
    }
    Ok((text, Value::Object(info)))
}

fn list(py: Python<'_>) -> OpResult {
    let data = bpy(py)?.g("data")?;
    let mut users: std::collections::HashMap<String, Vec<String>> = Default::default();
    for o in data.g("objects")?.each()? {
        for slot in o.g("material_slots")?.each()? {
            if let Some(m) = slot.opt("material")? {
                let list = users.entry(m.string("name")?).or_default();
                let name = o.string("name")?;
                if !list.contains(&name) {
                    list.push(name);
                }
            }
        }
    }
    let all = data.g("materials")?.each()?;
    if all.is_empty() {
        return Ok(Reply::text("No materials."));
    }
    let mut lines = Vec::new();
    for m in all.iter().take(200) {
        let name = m.string("name")?;
        let mut parts = Vec::new();
        let bsdf = match m.opt("node_tree")? {
            Some(tree) => find_node(&tree, "ShaderNodeBsdfPrincipled")?,
            None => None,
        };
        match bsdf {
            Some(node) => {
                let inputs = node.g("inputs")?;
                for (label, key) in [
                    ("base", "Base Color"),
                    ("metallic", "Metallic"),
                    ("roughness", "Roughness"),
                    ("alpha", "Alpha"),
                    ("emission", "Emission Strength"),
                ] {
                    let Ok(sock) = inputs.get_item(key) else {
                        continue;
                    };
                    if sock.b("is_linked")? {
                        parts.push(format!("{label} <linked>"));
                        continue;
                    }
                    let v = sock.g("default_value")?;
                    match floats(&v) {
                        Some(c) => parts.push(format!(
                            "{label} ({}, {}, {})",
                            num(c[0]),
                            num(c[1]),
                            num(c[2])
                        )),
                        None => {
                            let f: f64 = v.extract().unwrap_or(0.0);
                            let default = matches!(
                                (key, f),
                                ("Alpha", 1.0) | ("Emission Strength", 0.0) | ("Metallic", 0.0)
                            );
                            if !default {
                                parts.push(format!("{label} {}", num(f)));
                            }
                        }
                    }
                }
            }
            None => parts.push("custom nodes".into()),
        }
        let on = users
            .get(&name)
            .map(|u| {
                let shown: Vec<&str> = u.iter().take(8).map(|s| s.as_str()).collect();
                format!(
                    "on {}{}",
                    shown.join(", "),
                    if u.len() > 8 {
                        format!(" and {} more", u.len() - 8)
                    } else {
                        String::new()
                    }
                )
            })
            .unwrap_or_else(|| "unused".into());
        lines.push(format!("{name} | {} | {on}", parts.join(", ")));
    }
    if all.len() > 200 {
        lines.push(format!("... {} more", all.len() - 200));
    }
    Ok(Reply::text(lines.join("\n")))
}

/// Swaps one material for another in the slots of the given objects.
fn replace(py: Python<'_>, a: &MaterialArgs) -> OpResult {
    let (Some(name), Some(with)) = (a.name.as_deref(), a.replace_with.as_deref()) else {
        return Err(invalid(
            "replace needs name (the material to swap out) and replace_with",
        ));
    };
    let materials = bpy(py)?.path("data.materials")?;
    let source = lookup::by_name(&materials, "material", name)?;
    let target = lookup::by_name(&materials, "material", with)?;
    if source.string("name")? == target.string("name")? {
        return Err(invalid("name and replace_with are the same material"));
    }
    let objects = if a.objects.is_empty() {
        bpy(py)?.path("context.scene.objects")?.each()?
    } else {
        lookup::objects(py, &a.objects)?
    };
    let mut replaced = Vec::new();
    let mut said = Vec::new();
    for o in &objects {
        let obj = o.string("name")?;
        let mut slots = Vec::new();
        for (i, slot) in o.g("material_slots")?.each()?.iter().enumerate() {
            let Some(m) = slot.opt("material")? else {
                continue;
            };
            if m.string("name")? == name {
                slot.setattr("material", &target)?;
                replaced.push(json!({"object": obj, "slot": i}));
                slots.push(i.to_string());
            }
        }
        if !slots.is_empty() {
            said.push(format!("{obj} [{}]", slots.join(", ")));
        }
    }
    let text = if replaced.is_empty() {
        format!(
            "{name} is not used by {}; nothing replaced.",
            if a.objects.is_empty() {
                "any object in the scene".to_string()
            } else {
                format!("the {} object(s) given", objects.len())
            }
        )
    } else {
        let shown: Vec<&str> = said.iter().take(20).map(|s| s.as_str()).collect();
        format!(
            "Replaced {name} with {with} in {} slot(s) on {} object(s): {}{}.",
            replaced.len(),
            said.len(),
            shown.join(", "),
            if said.len() > 20 { ", ..." } else { "" }
        )
    };
    Ok(Reply {
        text,
        data: Some(json!({"source": name, "target": with, "replaced": replaced})),
        blobs: Vec::new(),
    })
}

/// Image datablocks matching the patterns (all when empty), without render
/// results and viewer images.
fn pick_images<'py>(
    py: Python<'py>,
    patterns: &[String],
) -> Result<Vec<Obj<'py>>, crate::error::OpErr> {
    let all: Vec<Obj<'py>> = bpy(py)?
        .path("data.images")?
        .each()?
        .into_iter()
        .filter(|i| {
            i.string("type")
                .is_ok_and(|t| t != "RENDER_RESULT" && t != "COMPOSITING")
        })
        .collect();
    if patterns.is_empty() {
        return Ok(all);
    }
    let mut out = Vec::new();
    for pattern in patterns {
        let mut any = false;
        for image in &all {
            let name = image.string("name")?;
            if name == *pattern || lookup::glob(pattern, &name) {
                any = true;
                if !out.iter().any(|o: &Obj<'_>| o.is(image)) {
                    out.push(image.clone());
                }
            }
        }
        if !any {
            let names: Vec<String> = all
                .iter()
                .take(30)
                .filter_map(|i| i.string("name").ok())
                .collect();
            return Err(invalid(format!(
                "no image matches '{pattern}'. Images: {}",
                if names.is_empty() {
                    "none".to_string()
                } else {
                    names.join(", ")
                }
            )));
        }
    }
    Ok(out)
}

fn image_info(py: Python<'_>, image: &Obj<'_>) -> PyResult<Value> {
    let size: Vec<i64> = image.g("size")?.extract().unwrap_or_default();
    let source = image.string("source")?;
    let filepath = image.string("filepath")?;
    let packed = image.opt("packed_file")?.is_some();
    let abspath: String = if filepath.is_empty() {
        String::new()
    } else {
        bpy(py)?
            .path("path.abspath")?
            .call(
                (filepath.as_str(),),
                Some(&crate::kwargs!(py, "library" => image.g("library")?)),
            )?
            .extract()?
    };
    let missing = source == "FILE"
        && !packed
        && (abspath.is_empty() || !std::path::Path::new(&abspath).exists());
    Ok(json!({
        "name": image.string("name")?,
        "size": size,
        "source": source,
        "filepath": filepath,
        "abspath": abspath,
        "packed": packed,
        "colorspace": image.path("colorspace_settings.name")?.extract::<String>()?,
        "missing": missing,
        "users": image.i("users")?,
    }))
}

fn textures(py: Python<'_>, a: &MaterialArgs) -> OpResult {
    let mode = a.mode.as_deref().unwrap_or("list");
    if !matches!(mode, "list" | "pack" | "unpack" | "set_colorspace") {
        return Err(invalid(format!(
            "unknown textures mode '{mode}' (list, pack, unpack, set_colorspace)"
        )));
    }
    if mode == "set_colorspace" && a.images.is_empty() {
        return Err(invalid(
            "set_colorspace needs images (names or globs) and colorspace",
        ));
    }
    let images = pick_images(py, &a.images)?;
    if images.is_empty() {
        return Ok(Reply {
            text: "No images.".into(),
            data: Some(json!({"images": []})),
            blobs: Vec::new(),
        });
    }
    let mut changed = Vec::new();
    let mut failed = Vec::new();
    match mode {
        "pack" => {
            for image in &images {
                if image.opt("packed_file")?.is_some() {
                    continue;
                }
                let name = image.string("name")?;
                match image.call_method0("pack") {
                    Ok(_) => changed.push(name),
                    Err(e) => failed.push(format!("{name}: {}", crate::error::describe(py, &e))),
                }
            }
        }
        "unpack" => {
            for image in &images {
                if image.opt("packed_file")?.is_none() {
                    continue;
                }
                let name = image.string("name")?;
                match image.call_method(
                    "unpack",
                    (),
                    Some(&crate::kwargs!(py, "method" => "USE_ORIGINAL")),
                ) {
                    Ok(_) => changed.push(name),
                    Err(e) => failed.push(format!("{name}: {}", crate::error::describe(py, &e))),
                }
            }
        }
        "set_colorspace" => {
            let space = a.colorspace.as_deref().ok_or_else(|| {
                invalid("set_colorspace needs colorspace, e.g. \"sRGB\" or \"Non-Color\"")
            })?;
            let valid: Vec<String> = images[0]
                .path("colorspace_settings.bl_rna.properties")?
                .get_item("name")?
                .g("enum_items")?
                .each()?
                .iter()
                .filter_map(|i| i.string("identifier").ok())
                .collect();
            if !valid.iter().any(|v| v == space) {
                return Err(invalid(format!(
                    "unknown colorspace '{space}'. Valid: {}",
                    valid.join(", ")
                )));
            }
            for image in &images {
                image.path("colorspace_settings")?.setattr("name", space)?;
                changed.push(image.string("name")?);
            }
        }
        _ => {}
    }
    let infos: Vec<Value> = images
        .iter()
        .map(|i| image_info(py, i))
        .collect::<PyResult<_>>()?;
    let mut lines = Vec::new();
    for info in infos.iter().take(200) {
        let size = &info["size"];
        let mut parts = vec![
            info["name"].as_str().unwrap_or_default().to_string(),
            format!("{}x{}", size[0], size[1]),
            info["source"].as_str().unwrap_or_default().to_lowercase(),
            info["colorspace"].as_str().unwrap_or_default().to_string(),
        ];
        if info["packed"] == true {
            parts.push("packed".into());
        }
        let fp = info["filepath"].as_str().unwrap_or_default();
        if !fp.is_empty() {
            parts.push(fp.to_string());
        }
        if info["missing"] == true {
            parts.push("MISSING".into());
        }
        parts.push(format!("{} user(s)", info["users"]));
        lines.push(parts.join(" | "));
    }
    if infos.len() > 200 {
        lines.push(format!("... {} more", infos.len() - 200));
    }
    let missing = infos.iter().filter(|i| i["missing"] == true).count();
    let mut text = match mode {
        "list" => format!(
            "{} image(s){}:",
            infos.len(),
            if missing > 0 {
                format!(", {missing} missing on disk")
            } else {
                String::new()
            }
        ),
        "pack" => format!("Packed {} image(s):", changed.len()),
        "unpack" => format!("Unpacked {} image(s):", changed.len()),
        _ => format!(
            "Set colorspace {} on {} image(s):",
            a.colorspace.as_deref().unwrap_or_default(),
            changed.len()
        ),
    };
    text.push('\n');
    text.push_str(&lines.join("\n"));
    if !failed.is_empty() {
        text.push_str(&format!("\nFailed: {}", failed.join("; ")));
    }
    let mut data = json!({"images": infos});
    if mode != "list" {
        data["changed"] = json!(changed);
        data["failed"] = json!(failed);
    }
    Ok(Reply {
        text,
        data: Some(data),
        blobs: Vec::new(),
    })
}

pub fn run(py: Python<'_>, a: &MaterialArgs) -> OpResult {
    match a.action {
        MaterialAction::Set => set(py, a),
        MaterialAction::List => list(py),
        MaterialAction::Replace => replace(py, a),
        MaterialAction::Textures => textures(py, a),
        MaterialAction::Assign => {
            let name = a
                .name
                .as_deref()
                .ok_or_else(|| invalid("assign needs the material name"))?;
            let material = lookup::by_name(&bpy(py)?.path("data.materials")?, "material", name)?;
            let objects = lookup::objects(py, &a.objects)?;
            for o in &objects {
                assign_material(o, &material, a.slot)?;
            }
            Ok(Reply::text(format!(
                "Assigned {name} to {} object(s){}.",
                objects.len(),
                a.slot.map(|s| format!(" in slot {s}")).unwrap_or_default()
            )))
        }
    }
}
