//! The modifier stack: add, configure, apply, remove, reorder.

use crate::error::{OpErr, OpResult, describe, invalid};
use crate::ops::io::call_op;
use crate::ops::scene::mesh_counts;
use crate::ops::util::{object_mode, select_only, update};
use crate::px::{Obj, Px, bpy, json_to_py, py_to_json};
use crate::rna::assign;
use crate::{kwargs, lookup};
use bmcp_proto::{ModifierAction, ModifierArgs, Reply};
use pyo3::prelude::*;
use serde_json::{Map, Value, json};

/// One input socket of a node group's interface.
struct Input {
    identifier: String,
    name: String,
    /// Socket type without the "NodeSocket" prefix: Float, Int, Object, ...
    kind: String,
}

/// The input sockets of a Geometry Nodes group, panels flattened.
fn gn_inputs(group: &Obj<'_>) -> PyResult<Vec<Input>> {
    let mut out = Vec::new();
    for item in group.path("interface.items_tree")?.each()? {
        if item.string("item_type")? != "SOCKET" || item.string("in_out")? != "INPUT" {
            continue;
        }
        let kind = item.string("socket_type").unwrap_or_default();
        out.push(Input {
            identifier: item.string("identifier")?,
            name: item.string("name")?,
            kind: kind.strip_prefix("NodeSocket").unwrap_or(&kind).to_string(),
        });
    }
    Ok(out)
}

/// Where Blender 5.2+ keeps the input values of a NODES modifier
/// (modifier.properties.inputs); None on older versions, which store them
/// as ID properties on the modifier itself.
fn input_values<'py>(m: &Obj<'py>) -> Option<Obj<'py>> {
    m.getattr("properties").ok()?.getattr("inputs").ok()
}

/// Current value of one input and the attribute it reads, if any.
fn gn_value(m: &Obj<'_>, id: &str) -> (Value, Option<String>) {
    match input_values(m) {
        Some(values) => {
            let Ok(sock) = values.getattr(id) else {
                return (Value::Null, None);
            };
            let value = sock
                .getattr("value")
                .map(|v| py_to_json(&v))
                .unwrap_or(Value::Null);
            let attr = sock
                .string("type")
                .ok()
                .filter(|t| t == "ATTRIBUTE")
                .and_then(|_| sock.string("attribute_name").ok());
            (value, attr)
        }
        None => {
            let value = m
                .get_item(id)
                .map(|v| py_to_json(&v))
                .unwrap_or(Value::Null);
            let uses = m
                .get_item(format!("{id}_use_attribute"))
                .and_then(|v| v.is_truthy())
                .unwrap_or(false);
            let attr = uses
                .then(|| {
                    m.get_item(format!("{id}_attribute_name"))
                        .and_then(|v| v.extract::<String>())
                        .ok()
                })
                .flatten();
            (value, attr)
        }
    }
}

fn is_modifier_prop(m: &Obj<'_>, key: &str) -> PyResult<bool> {
    Ok(key.starts_with('[')
        || !m
            .path("bl_rna.properties")?
            .call_method1("get", (key,))?
            .is_none())
}

/// Sets one Geometry Nodes input, found by identifier or by name.
fn set_gn_input(py: Python<'_>, m: &Obj<'_>, key: &str, value: &Value) -> Result<String, OpErr> {
    let mname = m.string("name")?;
    let group = m.opt("node_group")?.ok_or_else(|| {
        invalid(format!(
            "'{key}' is not a property of {mname}, and {mname} has no node group whose inputs it could name: set props.node_group first"
        ))
    })?;
    let inputs = gn_inputs(&group)?;
    let found = inputs
        .iter()
        .find(|i| i.identifier == key)
        .or_else(|| inputs.iter().find(|i| i.name == key))
        .or_else(|| inputs.iter().find(|i| i.name.eq_ignore_ascii_case(key)));
    let Some(input) = found else {
        let known: Vec<String> = inputs
            .iter()
            .filter(|i| i.kind != "Geometry")
            .map(|i| format!("{} ({})", i.name, i.identifier))
            .collect();
        return Err(invalid(format!(
            "'{key}' is neither a property of {mname} nor an input of node group '{}'. Inputs: {}",
            group.string("name")?,
            if known.is_empty() {
                "none".to_string()
            } else {
                known.join(", ")
            }
        )));
    };
    if input.kind == "Geometry" {
        return Err(invalid(format!(
            "'{}' is a geometry input: it takes the geometry flowing into the modifier and has no value",
            input.name
        )));
    }
    let id = input.identifier.as_str();
    match input_values(m) {
        Some(values) => {
            let sock = values.getattr(id).map_err(|_| {
                invalid(format!(
                    "{mname} has no value for input '{}' ({id}); is the node group up to date?",
                    input.name
                ))
            })?;
            assign(py, &sock, "value", value)?;
        }
        None => {
            // ID properties: datablocks by name, floats kept floats.
            let collection = match input.kind.as_str() {
                "Object" => Some(("objects", "object")),
                "Collection" => Some(("collections", "collection")),
                "Material" => Some(("materials", "material")),
                "Image" => Some(("images", "image")),
                "Texture" => Some(("textures", "texture")),
                _ => None,
            };
            let py_value = match (collection, value) {
                (Some((coll, what)), Value::String(n)) => {
                    lookup::by_name(&bpy(py)?.path("data")?.g(coll)?, what, n)?
                }
                (_, Value::Number(n)) if input.kind.starts_with("Float") => {
                    json_to_py(py, &json!(n.as_f64().unwrap_or(0.0)))?
                }
                _ => json_to_py(py, value)?,
            };
            m.set_item(id, py_value).map_err(|e| {
                invalid(format!(
                    "cannot set input '{}' ({id}) to {value}: {}",
                    input.name,
                    describe(py, &e)
                ))
            })?;
        }
    }
    Ok(format!("{} ({id}) = {value}", input.name))
}

/// Applies props, viewport and render to one modifier. On a NODES modifier
/// keys that are not modifier properties name node group inputs; they are
/// set after the rest so that node_group is in place first.
fn apply_props(
    py: Python<'_>,
    o: &Obj<'_>,
    m: &Obj<'_>,
    a: &ModifierArgs,
) -> Result<Vec<String>, OpErr> {
    let nodes = m.string("type")? == "NODES";
    let mut sockets = Vec::new();
    let mut done = Vec::new();
    for (k, v) in &a.props {
        if nodes && !is_modifier_prop(m, k)? {
            sockets.push((k, v));
        } else {
            assign(py, m, k, v)?;
            done.push(k.clone());
        }
    }
    for (k, v) in sockets {
        done.push(set_gn_input(py, m, k, v)?);
    }
    if let Some(on) = a.viewport {
        m.setattr("show_viewport", on)?;
        done.push(format!("viewport {}", if on { "on" } else { "off" }));
    }
    if let Some(on) = a.render {
        m.setattr("show_render", on)?;
        done.push(format!("render {}", if on { "on" } else { "off" }));
    }
    if nodes {
        o.call_method0("update_tag")?;
    }
    Ok(done)
}

/// Instances in the evaluated geometry of an object.
fn instance_count(o: &Obj<'_>, depsgraph: &Obj<'_>) -> Option<usize> {
    let ev = o.call_method1("evaluated_get", (depsgraph,)).ok()?;
    if let Ok(geo) = ev.call_method0("evaluated_geometry") {
        let cloud = geo.call_method0("instances_pointcloud").ok()?;
        if cloud.is_none() {
            return Some(0);
        }
        return cloud.g("points").ok()?.len().ok();
    }
    // Before GeometrySet was exposed: count the depsgraph instances.
    let name = o.string("name").ok()?;
    let mut n = 0;
    for inst in depsgraph.g("object_instances").ok()?.try_iter().ok()? {
        let inst = inst.ok()?;
        if inst.b("is_instance").unwrap_or(false)
            && inst
                .opt("parent")
                .ok()
                .flatten()
                .and_then(|p| p.g("original").ok())
                .and_then(|p| p.string("name").ok())
                .is_some_and(|p| p == name)
        {
            n += 1;
        }
    }
    Some(n)
}

fn on_off(b: bool) -> &'static str {
    if b { "on" } else { "off" }
}

/// The modifier stacks, with Geometry Nodes inputs. Read-only.
pub fn list(py: Python<'_>, a: &ModifierArgs) -> OpResult {
    let bpy = bpy(py)?;
    let objs = if a.objects.is_empty() {
        let mut v = Vec::new();
        for o in bpy.path("context.scene.objects")?.each()? {
            if o.g("modifiers")?.len()? > 0 {
                v.push(o);
            }
        }
        v
    } else {
        lookup::objects(py, &a.objects)?
    };
    if objs.is_empty() {
        return Ok(Reply {
            text: "No object in the scene has modifiers.".into(),
            data: Some(json!({"objects": []})),
            ..Default::default()
        });
    }
    update(py);
    let depsgraph = bpy
        .path("context")?
        .call_method0("evaluated_depsgraph_get")?;
    let mut lines = Vec::new();
    let mut out = Vec::new();
    for o in &objs {
        let oname = o.string("name")?;
        let mods = o.g("modifiers")?;
        let mut entries = Vec::new();
        let mut text = Vec::new();
        let mut any_nodes = false;
        for m in mods.each()? {
            let name = m.string("name")?;
            if a.name.as_deref().is_some_and(|n| n != name) {
                continue;
            }
            let kind = m.string("type")?;
            let (viewport, render) = (m.b("show_viewport")?, m.b("show_render")?);
            let mut entry = Map::new();
            entry.insert("name".into(), json!(name));
            entry.insert("type".into(), json!(kind));
            entry.insert("show_viewport".into(), json!(viewport));
            entry.insert("show_render".into(), json!(render));
            let mut line = format!(
                "  {name} ({kind}) viewport {}, render {}",
                on_off(viewport),
                on_off(render)
            );
            if kind == "NODES" {
                any_nodes = true;
                let group = m.opt("node_group")?;
                entry.insert(
                    "node_group".into(),
                    group
                        .as_ref()
                        .and_then(|g| g.string("name").ok())
                        .map_or(Value::Null, Value::String),
                );
                match &group {
                    Some(g) => {
                        line.push_str(&format!(", group '{}'", g.string("name")?));
                        let mut inputs = Vec::new();
                        for input in gn_inputs(g)? {
                            let (value, attr) = if input.kind == "Geometry" {
                                (Value::Null, None)
                            } else {
                                gn_value(&m, &input.identifier)
                            };
                            let shown = match &attr {
                                Some(at) => format!("attribute \"{at}\""),
                                None if input.kind == "Geometry" => "geometry".into(),
                                None => value.to_string(),
                            };
                            line.push_str(&format!(
                                "\n    {} [{}] {} = {shown}",
                                input.name, input.identifier, input.kind
                            ));
                            let mut i = Map::new();
                            i.insert("name".into(), json!(input.name));
                            i.insert("identifier".into(), json!(input.identifier));
                            i.insert("type".into(), json!(input.kind));
                            i.insert("value".into(), value);
                            if let Some(at) = attr {
                                i.insert("attribute".into(), json!(at));
                            }
                            inputs.push(Value::Object(i));
                        }
                        entry.insert("inputs".into(), Value::Array(inputs));
                    }
                    None => line.push_str(", no node group"),
                }
            }
            text.push(line);
            entries.push(Value::Object(entry));
        }
        let mut obj = Map::new();
        obj.insert("name".into(), json!(oname));
        obj.insert("modifiers".into(), Value::Array(entries));
        let mut head = format!("{oname}: {} modifier(s)", text.len());
        if any_nodes && let Some(n) = instance_count(o, &depsgraph) {
            obj.insert("instances".into(), json!(n));
            head.push_str(&format!(", {n} evaluated instance(s)"));
        }
        lines.push(head);
        lines.extend(text);
        out.push(Value::Object(obj));
    }
    Ok(Reply {
        text: lines.join("\n"),
        data: Some(json!({"objects": out})),
        ..Default::default()
    })
}

fn title(kind: &str) -> String {
    kind.split('_')
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + &c.as_str().to_lowercase(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Applies one modifier through the operator, which needs the object active.
pub fn apply_one(py: Python<'_>, o: &Obj<'_>, name: &str) -> Result<(), OpErr> {
    if let Some(d) = o.opt("data")?
        && d.i("users")? > 1
    {
        return Err(invalid(format!(
            "'{}' shares its data with {} other object(s); a modifier cannot be applied to shared data",
            o.string("name")?,
            d.i("users")? - 1
        )));
    }
    let sel = select_only(py, std::slice::from_ref(o))?;
    let res = call_op(
        py,
        "object.modifier_apply",
        &kwargs!(py, "modifier" => name),
    );
    sel.restore();
    res
}

fn counts(o: &Obj<'_>) -> String {
    match o
        .opt("data")
        .ok()
        .flatten()
        .filter(|_| o.string("type").is_ok_and(|t| t == "MESH"))
    {
        Some(mesh) => match mesh_counts(&mesh) {
            Ok((v, f, t)) => format!("{v} verts, {f} faces, {t} tris"),
            Err(_) => String::new(),
        },
        None => String::new(),
    }
}

pub fn run(py: Python<'_>, a: &ModifierArgs) -> OpResult {
    if a.action == ModifierAction::List {
        return list(py, a);
    }
    let objs = lookup::objects(py, &a.objects)?;
    let mut lines = Vec::new();
    let need_name = || {
        a.name
            .as_deref()
            .ok_or_else(|| invalid("this action needs the modifier name"))
    };
    for o in &objs {
        let oname = o.string("name")?;
        let mods = o
            .getattr("modifiers")
            .map_err(|_| invalid(format!("'{oname}' cannot have modifiers")))?;
        match a.action {
            ModifierAction::Add => {
                let kind = a
                    .kind
                    .as_deref()
                    .ok_or_else(|| invalid("add needs type (BEVEL, SUBSURF, MIRROR, ...)"))?
                    .trim()
                    .to_uppercase();
                let name = a.name.clone().unwrap_or_else(|| title(&kind));
                let m = mods.call_method1("new", (&name, &kind)).map_err(|e| {
                    let types: Vec<String> = mods
                        .path("bl_rna.functions")
                        .and_then(|f| f.get_item("new"))
                        .and_then(|f| f.g("parameters")?.get_item("type")?.g("enum_items")?.each())
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(|i| i.string("identifier").ok())
                                .filter(|i| !i.starts_with("GREASE_PENCIL"))
                                .collect()
                        })
                        .unwrap_or_default();
                    if types.contains(&kind) {
                        invalid(format!(
                            "cannot add {kind} to '{oname}': {}",
                            describe(py, &e)
                        ))
                    } else {
                        invalid(format!(
                            "unknown modifier type '{kind}'. Types: {}",
                            types.join(", ")
                        ))
                    }
                })?;
                if m.is_none() {
                    return Err(invalid(format!(
                        "a {kind} modifier cannot be added to '{oname}' ({})",
                        o.string("type")?
                    )));
                }
                let done = apply_props(py, o, &m, a)?;
                if let Some(i) = a.index {
                    let last = mods.len()? - 1;
                    mods.call_method1("move", (last, i.min(last)))?;
                }
                let mut line = format!("{oname}: added {} ({kind})", m.string("name")?);
                if !done.is_empty() {
                    line.push_str(&format!(": {}", done.join(", ")));
                }
                lines.push(line);
            }
            ModifierAction::Set => {
                let m = lookup::by_name(&mods, "modifier", need_name()?)?;
                if a.props.is_empty() && a.viewport.is_none() && a.render.is_none() {
                    return Err(invalid("set needs props, viewport or render"));
                }
                let done = apply_props(py, o, &m, a)?;
                lines.push(format!(
                    "{oname}: {} updated ({})",
                    m.string("name")?,
                    done.join(", ")
                ));
            }
            ModifierAction::Apply => {
                object_mode(py)?;
                let names: Vec<String> = match &a.name {
                    Some(n) => vec![lookup::by_name(&mods, "modifier", n)?.string("name")?],
                    None => mods
                        .each()?
                        .iter()
                        .map(|m| m.string("name"))
                        .collect::<PyResult<_>>()?,
                };
                if names.is_empty() {
                    lines.push(format!("{oname}: no modifiers"));
                    continue;
                }
                for n in &names {
                    apply_one(py, o, n)?;
                }
                lines.push(format!(
                    "{oname}: applied {} -> {}",
                    names.join(", "),
                    counts(o)
                ));
            }
            ModifierAction::Remove => match &a.name {
                Some(n) => {
                    let m = lookup::by_name(&mods, "modifier", n)?;
                    mods.call_method1("remove", (m,))?;
                    lines.push(format!("{oname}: removed {n}"));
                }
                None => {
                    let n = mods.len()?;
                    mods.call_method0("clear")?;
                    lines.push(format!("{oname}: removed all {n} modifier(s)"));
                }
            },
            ModifierAction::Move => {
                let name = need_name()?;
                let to = a.index.ok_or_else(|| invalid("move needs index"))?;
                lookup::by_name(&mods, "modifier", name)?;
                let all: Vec<String> = mods
                    .each()?
                    .iter()
                    .map(|m| m.string("name"))
                    .collect::<PyResult<_>>()?;
                let from = all.iter().position(|n| n == name).unwrap_or(0);
                mods.call_method1("move", (from, to.min(all.len() - 1)))?;
                let order: Vec<String> = mods
                    .each()?
                    .iter()
                    .map(|m| m.string("name"))
                    .collect::<PyResult<_>>()?;
                lines.push(format!("{oname}: stack is now {}", order.join(" > ")));
            }
            ModifierAction::List => unreachable!("handled above"),
        }
    }
    update(py);
    Ok(Reply::text(lines.join("\n")))
}
