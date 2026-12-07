//! Node trees as data: dump any tree to JSON, and build or edit one from the
//! same JSON in a single call. Works for shader, geometry and compositor
//! trees because it goes through RNA rather than per-node code.

use crate::error::{OpErr, OpResult, describe, invalid};
use crate::kwargs;
use crate::lookup;
use crate::px::{Obj, Px, bpy, json_to_py, py_to_json};
use crate::rna::{collection_for, describe_prop, fmt_value};
use bmcp_proto::{NodeDef, NodeSpec, NodesAction, NodesArgs, Reply};
use pyo3::prelude::*;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

fn socket_collection(bl_idname: &str) -> Option<&'static str> {
    Some(match bl_idname {
        "NodeSocketObject" => "objects",
        "NodeSocketImage" => "images",
        "NodeSocketMaterial" => "materials",
        "NodeSocketCollection" => "collections",
        "NodeSocketTexture" => "textures",
        _ => return None,
    })
}

fn tree_type_for(node_type: &str) -> &'static str {
    if node_type.starts_with("ShaderNode") {
        "ShaderNodeTree"
    } else if node_type.starts_with("CompositorNode") {
        "CompositorNodeTree"
    } else if node_type.starts_with("TextureNode") {
        "TextureNodeTree"
    } else {
        "GeometryNodeTree"
    }
}

fn ensure_geometry_interface(py: Python<'_>, tree: &Obj<'_>) -> PyResult<()> {
    let interface = tree.g("interface")?;
    if interface.g("items_tree")?.len()? == 0 {
        for dir in ["INPUT", "OUTPUT"] {
            interface.call_method("new_socket", (), Some(&kwargs!(py, "name" => "Geometry", "in_out" => dir, "socket_type" => "NodeSocketGeometry")))?;
        }
    }
    Ok(())
}

/// Finds the node tree a target string names, creating it when asked.
pub fn resolve<'py>(
    py: Python<'py>,
    target: &str,
    create: bool,
    tree_type: &str,
) -> Result<(Obj<'py>, String), OpErr> {
    let bpy = bpy(py)?;
    let data = bpy.g("data")?;
    let mut parts = target.split('/');
    let head = parts.next().unwrap_or_default().trim();
    let (kind, name) = head
        .split_once(':')
        .map(|(k, n)| (k.trim(), n.trim()))
        .unwrap_or((head, ""));
    let get_or_new = |coll: &str, what: &str| -> Result<Obj<'py>, OpErr> {
        let c = data.g(coll)?;
        let found = c.call_method1("get", (name,))?;
        if !found.is_none() {
            return Ok(found);
        }
        if !create {
            return lookup::by_name(&c, what, name);
        }
        Ok(c.call_method1("new", (name,))?)
    };
    let need_tree = |owner: &Obj<'py>, label: String| -> Result<(Obj<'py>, String), OpErr> {
        // Older data may still have node use switched off; only an edit turns it on.
        if create {
            let _ = owner.setattr("use_nodes", true);
        }
        match owner.opt("node_tree")? {
            Some(tree) => Ok((tree, label)),
            None => Err(invalid(format!("{label} has no node tree"))),
        }
    };
    match kind {
        "material" => {
            let m = get_or_new("materials", "material")?;
            need_tree(&m, format!("material:{}", m.string("name")?))
        }
        "world" => {
            let w = get_or_new("worlds", "world")?;
            need_tree(&w, format!("world:{}", w.string("name")?))
        }
        "group" | "node_group" => {
            let groups = data.g("node_groups")?;
            let found = groups.call_method1("get", (name,))?;
            let tree = if !found.is_none() {
                found
            } else if create {
                groups.call_method1("new", (name, tree_type))?
            } else {
                return Err(lookup::by_name(&groups, "node group", name).err().unwrap());
            };
            Ok((tree.clone(), format!("group:{}", tree.string("name")?)))
        }
        "object" => {
            let object = lookup::object(py, name)?;
            let mods = object.g("modifiers")?;
            let wanted = parts
                .next()
                .and_then(|p| p.trim().split_once(':').map(|(_, n)| n.trim().to_string()));
            let existing = match &wanted {
                Some(n) => mods.call_method1("get", (n.as_str(),))?,
                None => mods
                    .each()?
                    .into_iter()
                    .find(|m| m.string("type").is_ok_and(|t| t == "NODES"))
                    .unwrap_or_else(|| py.None().into_bound(py)),
            };
            let modifier = if !existing.is_none() {
                existing
            } else if create {
                mods.call_method1(
                    "new",
                    (wanted.as_deref().unwrap_or("GeometryNodes"), "NODES"),
                )?
            } else {
                return Err(invalid(format!(
                    "object '{name}' has no such geometry nodes modifier"
                )));
            };
            if modifier.string("type")? != "NODES" {
                return Err(invalid(format!(
                    "modifier '{}' is a {}, not geometry nodes",
                    modifier.string("name")?,
                    modifier.string("type")?
                )));
            }
            let tree = match modifier.opt("node_group")? {
                Some(t) => t,
                None if create => {
                    let t = data
                        .g("node_groups")?
                        .call_method1("new", (modifier.string("name")?, "GeometryNodeTree"))?;
                    ensure_geometry_interface(py, &t)?;
                    modifier.setattr("node_group", &t)?;
                    t
                }
                None => {
                    return Err(invalid(format!(
                        "modifier '{}' has no node group yet",
                        modifier.string("name")?
                    )));
                }
            };
            Ok((
                tree,
                format!(
                    "object:{}/modifier:{}",
                    object.string("name")?,
                    modifier.string("name")?
                ),
            ))
        }
        "scene" => {
            let scene = if name.is_empty() {
                bpy.path("context.scene")?
            } else {
                lookup::by_name(&data.g("scenes")?, "scene", name)?
            };
            let label = format!("scene:{}", scene.string("name")?);
            // Blender 5 keeps the compositor in a node group; older versions on the scene.
            if scene.hasattr("compositing_node_group")? {
                if let Some(t) = scene.opt("compositing_node_group")? {
                    return Ok((t, label));
                }
                if !create {
                    return Err(invalid(format!("{label} has no compositor node tree yet")));
                }
                let t = data
                    .g("node_groups")?
                    .call_method1("new", ("Compositor", "CompositorNodeTree"))?;
                scene.setattr("compositing_node_group", &t)?;
                return Ok((t, label));
            }
            need_tree(&scene, label)
        }
        _ => Err(invalid(format!(
            "unknown node target '{target}'. Use material:Name, world:Name, group:Name, object:Name/modifier:Name or scene:Name."
        ))),
    }
}

fn enabled(sock: &Obj<'_>) -> bool {
    sock.b("enabled").unwrap_or(true)
}

/// Shortest unambiguous key for a socket: its name when unique among the
/// node's active sockets, else its identifier.
fn socket_key(sock: &Obj<'_>, siblings: &[Obj<'_>]) -> PyResult<String> {
    let name = sock.string("name")?;
    let same = siblings
        .iter()
        .filter(|s| enabled(s) && s.string("name").is_ok_and(|n| n == name))
        .count();
    if same <= 1 && !name.is_empty() {
        Ok(name)
    } else {
        sock.string("identifier")
    }
}

fn find_socket<'py>(
    sockets: &Obj<'py>,
    key: &Value,
    node: &str,
    dir: &str,
) -> Result<Obj<'py>, OpErr> {
    let all = sockets.each()?;
    let by_index = |i: usize| all.get(i).cloned();
    let found = match key {
        Value::Number(n) => n.as_u64().and_then(|i| by_index(i as usize)),
        Value::String(s) => {
            let matches = |attr: &str, only_enabled: bool| {
                all.iter()
                    .find(|k| {
                        (!only_enabled || enabled(k)) && k.string(attr).is_ok_and(|v| &v == s)
                    })
                    .cloned()
            };
            matches("identifier", true)
                .or_else(|| matches("name", true))
                .or_else(|| matches("identifier", false))
                .or_else(|| matches("name", false))
                .or_else(|| s.parse::<usize>().ok().and_then(by_index))
        }
        _ => None,
    };
    found.ok_or_else(|| {
        let names: Vec<String> = all
            .iter()
            .filter(|s| enabled(s))
            .map(|s| {
                let (n, id) = (
                    s.string("name").unwrap_or_default(),
                    s.string("identifier").unwrap_or_default(),
                );
                if n == id { n } else { format!("{n} ({id})") }
            })
            .collect();
        invalid(format!(
            "node '{node}' has no {dir} socket {key}; available: {}",
            names.join(", ")
        ))
    })
}

pub(crate) fn socket_value_attr(sock: &Obj<'_>) -> Option<&'static str> {
    if sock.hasattr("default_value").unwrap_or(false) {
        Some("default_value")
    } else if sock.hasattr("value").unwrap_or(false) {
        Some("value")
    } else {
        None
    }
}

fn set_socket_value(
    py: Python<'_>,
    sock: &Obj<'_>,
    value: &Value,
    node: &str,
) -> Result<(), OpErr> {
    let name = sock.string("name")?;
    let Some(attr) = socket_value_attr(sock) else {
        return Err(invalid(format!(
            "socket '{name}' of '{node}' ({}) holds no value; connect it with a link instead",
            sock.string("bl_idname")?
        )));
    };
    let data = bpy(py)?.g("data")?;
    let result = match (socket_collection(&sock.string("bl_idname")?), value) {
        (Some(coll), Value::String(n)) => {
            sock.setattr(attr, lookup::by_name(&data.g(coll)?, "datablock", n)?)
        }
        _ => {
            let mut v = value.clone();
            // Colours take four components: add alpha when only RGB is given.
            if let (Value::Array(items), Ok(cur)) = (&mut v, sock.g(attr)?.len())
                && cur == 4
                && items.len() == 3
            {
                items.push(json!(1.0));
            }
            sock.setattr(attr, json_to_py(py, &v)?)
        }
    };
    result.map_err(|e| {
        invalid(format!(
            "cannot set socket '{name}' of '{node}' to {value}: {}; current value is {}",
            describe(py, &e),
            fmt_value(&sock.g(attr).unwrap())
        ))
    })
}

pub(crate) fn is_id_pointer(prop: &Obj<'_>) -> bool {
    let mut ty = prop.opt("fixed_type").ok().flatten();
    while let Some(t) = ty {
        if t.string("identifier").is_ok_and(|i| i == "ID") {
            return true;
        }
        ty = t.opt("base").ok().flatten();
    }
    false
}

fn set_prop(
    py: Python<'_>,
    node: &Obj<'_>,
    key: &str,
    value: &Value,
    base: &HashSet<String>,
) -> Result<(), OpErr> {
    let name = node.string("name")?;
    let props = node.path("bl_rna.properties")?;
    let prop = props.call_method1("get", (key,))?;
    if prop.is_none() {
        let own: Vec<String> = props
            .each()?
            .iter()
            .filter_map(|p| p.string("identifier").ok())
            .filter(|i| !base.contains(i) && i != "rna_type")
            .collect();
        return Err(invalid(format!(
            "node '{name}' ({}) has no property '{key}'; it has: {}",
            node.string("bl_idname")?,
            own.join(", ")
        )));
    }
    let kind = prop.string("type")?;
    let data = bpy(py)?.g("data")?;
    let py_value = match (kind.as_str(), value) {
        ("POINTER", Value::String(n)) => {
            let fixed = prop.g("fixed_type")?.string("identifier")?;
            let coll = collection_for(&fixed).ok_or_else(|| {
                invalid(format!(
                    "property '{key}' points to a {fixed}, which cannot be set by name"
                ))
            })?;
            let found = data.g(coll)?.call_method1("get", (n.as_str(),))?;
            if !found.is_none() {
                found
            } else if fixed == "Image" && std::path::Path::new(n).is_file() {
                data.g("images")?.call_method(
                    "load",
                    (n.as_str(),),
                    Some(&kwargs!(py, "check_existing" => true)),
                )?
            } else {
                lookup::by_name(&data.g(coll)?, &fixed.to_lowercase(), n)?
            }
        }
        ("ENUM", Value::Array(_)) if prop.b("is_enum_flag")? => py
            .import("builtins")?
            .getattr("set")?
            .call1((json_to_py(py, value)?,))?,
        _ => json_to_py(py, value)?,
    };
    node.setattr(key, py_value).map_err(|e| {
        invalid(format!(
            "cannot set '{key}' of node '{name}' to {value}: {}. {}",
            describe(py, &e),
            describe_prop(&prop, false).unwrap_or_default()
        ))
    })
}

fn base_props(py: Python<'_>) -> PyResult<HashSet<String>> {
    Ok(bpy(py)?
        .path("types.Node.bl_rna.properties")?
        .each()?
        .iter()
        .filter_map(|p| p.string("identifier").ok())
        .collect())
}

/// Scratch tree used to learn what a freshly made node looks like.
struct Scratch<'py> {
    tree: Obj<'py>,
    refs: HashMap<String, Option<Obj<'py>>>,
}

impl<'py> Scratch<'py> {
    fn new(py: Python<'py>, tree_type: &str) -> PyResult<Self> {
        let tree = bpy(py)?
            .path("data.node_groups")?
            .call_method1("new", ("_bmcp_scratch", tree_type))?;
        Ok(Self {
            tree,
            refs: HashMap::new(),
        })
    }
    fn fresh(&mut self, node_type: &str) -> Option<Obj<'py>> {
        if !self.refs.contains_key(node_type) {
            let made = self
                .tree
                .g("nodes")
                .and_then(|n| n.call_method1("new", (node_type,)))
                .ok();
            self.refs.insert(node_type.to_string(), made);
        }
        self.refs[node_type].clone()
    }
    fn drop(self) {
        let py = self.tree.py();
        let _ = bpy(py).and_then(|b| {
            b.path("data.node_groups")?
                .call_method1("remove", (&self.tree,))
        });
    }
}

fn dump_node(node: &Obj<'_>, fresh: Option<&Obj<'_>>, base: &HashSet<String>) -> PyResult<Value> {
    let mut out = Map::new();
    out.insert("id".into(), json!(node.string("name")?));
    out.insert("type".into(), json!(node.string("bl_idname")?));
    let label = node.string("label")?;
    if !label.is_empty() {
        out.insert("label".into(), json!(label));
    }
    let loc: Vec<f64> = node.g("location")?.extract()?;
    out.insert(
        "loc".into(),
        json!([loc[0].round() as i64, loc[1].round() as i64]),
    );

    let mut props = Map::new();
    for prop in node.path("bl_rna.properties")?.each()? {
        let id = prop.string("identifier")?;
        if base.contains(&id) || id == "rna_type" || prop.b("is_readonly").unwrap_or(false) {
            continue;
        }
        if prop.string("type")? == "POINTER" && !is_id_pointer(&prop) {
            continue;
        }
        let Ok(v) = node.getattr(id.as_str()) else {
            continue;
        };
        let value = py_to_json(&v);
        if fresh
            .and_then(|f| f.getattr(id.as_str()).ok())
            .is_some_and(|f| py_to_json(&f) == value)
        {
            continue;
        }
        props.insert(id, value);
    }
    if !props.is_empty() {
        out.insert("props".into(), Value::Object(props));
    }

    let values = |attr: &str, only_unlinked: bool| -> PyResult<Map<String, Value>> {
        let socks = node.g(attr)?.each()?;
        let fresh_socks = fresh
            .and_then(|f| f.g(attr).and_then(|s| s.each()).ok())
            .unwrap_or_default();
        let mut m = Map::new();
        for s in &socks {
            if !enabled(s) || (only_unlinked && s.b("is_linked")?) {
                continue;
            }
            let Some(attr) = socket_value_attr(s) else {
                continue;
            };
            let Ok(v) = s.getattr(attr) else {
                continue;
            };
            let value = py_to_json(&v);
            let id = s.string("identifier")?;
            let same = fresh_socks
                .iter()
                .find(|f| f.string("identifier").is_ok_and(|i| i == id))
                .and_then(|f| f.getattr(attr).ok())
                .is_some_and(|f| py_to_json(&f) == value);
            if !same {
                m.insert(socket_key(s, &socks)?, value);
            }
        }
        Ok(m)
    };
    let inputs = values("inputs", true)?;
    if !inputs.is_empty() {
        out.insert("inputs".into(), Value::Object(inputs));
    }
    if node.g("inputs")?.len()? == 0 {
        let outputs = values("outputs", false)?;
        if !outputs.is_empty() {
            out.insert("outputs".into(), Value::Object(outputs));
        }
    }
    Ok(Value::Object(out))
}

/// One line about a node for a summary: what it is and how it is wired.
fn summarize_node(node: &Obj<'_>) -> PyResult<Value> {
    let linked = |attr: &str| -> PyResult<usize> {
        let mut n = 0;
        for s in node.g(attr)?.each()? {
            if s.b("is_linked")? {
                n += 1;
            }
        }
        Ok(n)
    };
    let mut out = Map::new();
    out.insert("id".into(), json!(node.string("name")?));
    out.insert("type".into(), json!(node.string("bl_idname")?));
    let label = node.string("label")?;
    if !label.is_empty() {
        out.insert("label".into(), json!(label));
    }
    out.insert("linked_inputs".into(), json!(linked("inputs")?));
    out.insert("linked_outputs".into(), json!(linked("outputs")?));
    Ok(Value::Object(out))
}

fn get(py: Python<'_>, tree: &Obj<'_>, label: &str, a: &NodesArgs) -> OpResult {
    let all_nodes = tree.g("nodes")?.each()?;
    let total = all_nodes.len();
    let paged = a.limit.is_some() || a.offset > 0;
    let start = a.offset.min(total);
    let end = a
        .limit
        .map_or(total, |l| start.saturating_add(l).min(total));
    let nodes = &all_nodes[start..end];
    let shown: HashSet<String> = nodes
        .iter()
        .map(|n| n.string("name"))
        .collect::<PyResult<_>>()?;
    let mut dumped = Vec::with_capacity(nodes.len());
    if a.summary {
        for node in nodes {
            dumped.push(summarize_node(node)?.to_string());
        }
    } else {
        let base = base_props(py)?;
        let mut scratch = Scratch::new(py, &tree.string("bl_idname")?)?;
        let mut failure = None;
        for node in nodes {
            let fresh = scratch.fresh(&node.string("bl_idname")?);
            match dump_node(node, fresh.as_ref(), &base) {
                Ok(v) => dumped.push(v.to_string()),
                Err(e) => {
                    failure = Some(e);
                    break;
                }
            }
        }
        scratch.drop();
        if let Some(e) = failure {
            return Err(e.into());
        }
    }
    let mut links = Vec::new();
    let mut links_total = 0;
    for link in tree.g("links")?.each()? {
        links_total += 1;
        let (from, to) = (link.g("from_node")?, link.g("to_node")?);
        // A page shows the links that touch its nodes.
        if paged && !shown.contains(&from.string("name")?) && !shown.contains(&to.string("name")?) {
            continue;
        }
        links.push(
            json!([
                from.string("name")?,
                socket_key(&link.g("from_socket")?, &from.g("outputs")?.each()?)?,
                to.string("name")?,
                socket_key(&link.g("to_socket")?, &to.g("inputs")?.each()?)?
            ])
            .to_string(),
        );
    }
    let mut interface = Vec::new();
    if let Ok(items) = tree.path("interface.items_tree") {
        for item in items.each()? {
            if item.string("item_type")? != "SOCKET" {
                continue;
            }
            let mut m = json!({"name": item.string("name")?, "in_out": item.string("in_out")?, "type": item.string("socket_type")?});
            if let Ok(v) = item.getattr("default_value") {
                m["default"] = py_to_json(&v);
            }
            interface.push(m.to_string());
        }
    }
    let mut out = if paged {
        format!(
            "{label} ({}): nodes {}-{} of {total}, {} of {links_total} links (those touching them)\n",
            tree.string("bl_idname")?,
            start + usize::from(end > start),
            end,
            links.len()
        )
    } else {
        format!(
            "{label} ({}): {} nodes, {} links\n",
            tree.string("bl_idname")?,
            dumped.len(),
            links.len()
        )
    };
    out.push_str(&format!(
        "{{\"nodes\":[\n{}\n],\n\"links\":[{}]",
        dumped.join(",\n"),
        links.join(",")
    ));
    if !interface.is_empty() {
        out.push_str(&format!(",\n\"interface\":[{}]", interface.join(",")));
    }
    out.push_str("}\n");
    if paged && end < total {
        out.push_str(&format!(
            "{} more node(s): call again with offset={end}.\n",
            total - end
        ));
    }
    Ok(Reply {
        text: out,
        data: Some(json!({
            "nodes_total": total,
            "offset": start,
            "returned": end - start,
            "links_total": links_total,
            "links_returned": links.len(),
            "summary": a.summary,
        })),
        ..Default::default()
    })
}

fn apply_node(
    py: Python<'_>,
    tree: &Obj<'_>,
    def: &NodeDef,
    base: &HashSet<String>,
) -> Result<bool, OpErr> {
    let nodes = tree.g("nodes")?;
    let existing = nodes.call_method1("get", (&def.id,))?;
    let (node, created) = if !existing.is_none() {
        if let Some(kind) = &def.kind {
            let actual = existing.string("bl_idname")?;
            if &actual != kind {
                return Err(invalid(format!(
                    "node '{}' already exists with type {actual}, not {kind}; remove it first or use another id",
                    def.id
                )));
            }
        }
        (existing, false)
    } else {
        let Some(kind) = &def.kind else {
            return Err(invalid(format!(
                "node '{}' does not exist; give its type to create it",
                def.id
            )));
        };
        let node = nodes.call_method1("new", (kind.as_str(),)).map_err(|e| {
            invalid(format!("cannot create a node of type '{kind}' here ({}). Use nodes action=search to find the right type name.", describe(py, &e)))
        })?;
        node.setattr("name", &def.id)?;
        (node, true)
    };
    if let Some(label) = &def.label {
        node.setattr("label", label)?;
    }
    if let Some(loc) = def.loc {
        node.setattr("location", loc.to_vec())?;
    }
    for (k, v) in &def.props {
        set_prop(py, &node, k, v, base)?;
    }
    for (k, v) in &def.inputs {
        let sock = find_socket(
            &node.g("inputs")?,
            &Value::String(k.clone()),
            &def.id,
            "input",
        )?;
        set_socket_value(py, &sock, v, &def.id)?;
    }
    for (k, v) in &def.outputs {
        let sock = find_socket(
            &node.g("outputs")?,
            &Value::String(k.clone()),
            &def.id,
            "output",
        )?;
        set_socket_value(py, &sock, v, &def.id)?;
    }
    Ok(created)
}

fn layout(tree: &Obj<'_>, ids: &[String]) -> PyResult<()> {
    let nodes = tree.g("nodes")?.each()?;
    let names: Vec<String> = nodes
        .iter()
        .map(|n| n.string("name"))
        .collect::<PyResult<_>>()?;
    let index: HashMap<&str, usize> = names
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), i))
        .collect();
    let mut links = Vec::new();
    for link in tree.g("links")?.each()? {
        let (f, t) = (
            link.g("from_node")?.string("name")?,
            link.g("to_node")?.string("name")?,
        );
        if let (Some(a), Some(b)) = (index.get(f.as_str()), index.get(t.as_str())) {
            links.push((*a, *b));
        }
    }
    let depth = bmcp_geom::layer_depths(nodes.len(), &links);
    let mut cursor: HashMap<usize, f64> = HashMap::new();
    for (i, node) in nodes.iter().enumerate() {
        if !ids.contains(&names[i]) {
            continue;
        }
        let rows = node
            .g("inputs")?
            .each()?
            .iter()
            .filter(|s| enabled(s))
            .count()
            + node
                .g("outputs")?
                .each()?
                .iter()
                .filter(|s| enabled(s))
                .count();
        let y = cursor.entry(depth[i]).or_insert(0.0);
        node.setattr("location", vec![-(depth[i] as f64) * 280.0, *y])?;
        *y -= 90.0 + rows as f64 * 24.0;
    }
    Ok(())
}

pub fn apply(
    py: Python<'_>,
    tree: &Obj<'_>,
    label: &str,
    spec: &NodeSpec,
    clear: bool,
) -> OpResult {
    let base = base_props(py)?;
    let nodes = tree.g("nodes")?;
    if clear {
        nodes.call_method0("clear")?;
    }
    for name in &spec.remove {
        let node = nodes.call_method1("get", (name,))?;
        if !node.is_none() {
            nodes.call_method1("remove", (node,))?;
        }
    }
    if !spec.interface.is_empty() {
        let interface = tree.g("interface")?;
        for def in &spec.interface {
            let dir = def.in_out.to_uppercase();
            let existing = interface.g("items_tree")?.each()?.into_iter().find(|i| {
                i.string("item_type").is_ok_and(|t| t == "SOCKET")
                    && i.string("name").is_ok_and(|n| n == def.name)
                    && i.string("in_out").is_ok_and(|d| d == dir)
            });
            let item = match existing {
                Some(i) => i,
                None => interface
                    .call_method("new_socket", (), Some(&kwargs!(py, "name" => &def.name, "in_out" => &dir, "socket_type" => &def.kind)))
                    .map_err(|e| invalid(format!("cannot add interface socket '{}' ({}): {}", def.name, def.kind, describe(py, &e))))?,
            };
            if let Some(v) = &def.default {
                item.setattr("default_value", json_to_py(py, v)?)?;
            }
        }
    }
    let (mut created, mut updated) = (0, 0);
    let mut unplaced = Vec::new();
    for def in &spec.nodes {
        if apply_node(py, tree, def, &base)? {
            created += 1;
            if def.loc.is_none() {
                unplaced.push(def.id.clone());
            }
        } else {
            updated += 1;
        }
    }
    let links = tree.g("links")?;
    for (i, link) in spec.links.iter().enumerate() {
        let [from, from_sock, to, to_sock] = link.as_slice() else {
            return Err(invalid(format!(
                "link {i} must be [from_node, from_socket, to_node, to_socket]"
            )));
        };
        let node = |v: &Value| -> Result<(Obj<'_>, String), OpErr> {
            let name = v
                .as_str()
                .ok_or_else(|| invalid(format!("link {i}: node names must be strings")))?;
            Ok((lookup::by_name(&nodes, "node", name)?, name.to_string()))
        };
        let (a, a_name) = node(from)?;
        let (b, b_name) = node(to)?;
        let out_sock = find_socket(&a.g("outputs")?, from_sock, &a_name, "output")?;
        let in_sock = find_socket(&b.g("inputs")?, to_sock, &b_name, "input")?;
        links.call_method1("new", (out_sock, in_sock))?;
    }
    if !unplaced.is_empty() {
        layout(tree, &unplaced)?;
    }
    let invalid_links = tree
        .g("links")?
        .each()?
        .iter()
        .filter(|l| !l.b("is_valid").unwrap_or(true))
        .count();
    let mut text = format!(
        "{label}: {created} node(s) created, {updated} updated, {} link(s) added; the tree now has {} nodes and {} links.",
        spec.links.len(),
        nodes.len()?,
        tree.g("links")?.len()?
    );
    if invalid_links > 0 {
        text.push_str(&format!(
            " Warning: {invalid_links} link(s) connect incompatible sockets and do nothing."
        ));
    }
    Ok(Reply::text(text))
}

struct NodeType {
    id: String,
    label: String,
    desc: String,
    lower: String,
}

static NODE_TYPES: OnceLock<Vec<NodeType>> = OnceLock::new();

fn node_types(py: Python<'_>) -> PyResult<&'static Vec<NodeType>> {
    if let Some(t) = NODE_TYPES.get() {
        return Ok(t);
    }
    let types = bpy(py)?.g("types")?;
    let node_base = types.g("Node")?;
    let issubclass = py.import("builtins")?.getattr("issubclass")?;
    let abstract_bases = [
        "Node",
        "NodeInternal",
        "ShaderNode",
        "GeometryNode",
        "CompositorNode",
        "TextureNode",
        "FunctionNode",
        "NodeCustomGroup",
        "GeometryNodeCustomGroup",
        "ShaderNodeCustomGroup",
        "CompositorNodeCustomGroup",
    ];
    let mut out = Vec::new();
    for name in types.dir()?.iter() {
        let name: String = name.extract()?;
        if !name.contains("Node") || abstract_bases.contains(&name.as_str()) {
            continue;
        }
        let Ok(cls) = types.getattr(name.as_str()) else {
            continue;
        };
        if !issubclass
            .call1((&cls, &node_base))
            .and_then(|r| r.is_truthy())
            .unwrap_or(false)
        {
            continue;
        }
        let Ok(rna) = cls.getattr("bl_rna") else {
            continue;
        };
        let (label, desc) = (
            rna.string("name").unwrap_or_default(),
            rna.string("description").unwrap_or_default(),
        );
        let lower = format!("{name} {label} {desc}").to_lowercase();
        out.push(NodeType {
            id: name,
            label,
            desc,
            lower,
        });
    }
    Ok(NODE_TYPES.get_or_init(|| out))
}

fn search(py: Python<'_>, query: &str) -> OpResult {
    let tokens: Vec<String> = query
        .to_lowercase()
        .split_whitespace()
        .map(String::from)
        .collect();
    let mut hits: Vec<&NodeType> = node_types(py)?
        .iter()
        .filter(|t| tokens.iter().all(|k| t.lower.contains(k)))
        .collect();
    hits.sort_by_key(|t| {
        (
            !tokens
                .iter()
                .all(|k| t.label.to_lowercase().contains(k) || t.id.to_lowercase().contains(k)),
            t.id.len(),
        )
    });
    if hits.is_empty() {
        return Ok(Reply::text(format!("No node type matches '{query}'.")));
    }
    let total = hits.len();
    let mut out = String::new();
    for t in hits.into_iter().take(40) {
        let desc: String = t.desc.chars().take(100).collect();
        out.push_str(&format!(
            "{} | {}{}\n",
            t.id,
            t.label,
            if desc.is_empty() {
                String::new()
            } else {
                format!(" - {desc}")
            }
        ));
    }
    if total > 40 {
        out.push_str(&format!("... {} more; refine the query.\n", total - 40));
    }
    Ok(Reply::text(out))
}

fn describe_node(py: Python<'_>, node_type: &str) -> OpResult {
    let base = base_props(py)?;
    let mut scratch = Scratch::new(py, tree_type_for(node_type))?;
    let Some(node) = scratch.fresh(node_type) else {
        scratch.drop();
        return Err(invalid(format!(
            "'{node_type}' is not a node type that can be created. Use nodes action=search to find the right name."
        )));
    };
    let result = (|| -> PyResult<String> {
        let rna = node.g("bl_rna")?;
        let mut out = format!(
            "{node_type} | {}\n{}\n",
            rna.string("name")?,
            rna.string("description").unwrap_or_default()
        );
        let mut props = Vec::new();
        for prop in rna.g("properties")?.each()? {
            let id = prop.string("identifier")?;
            if base.contains(&id) || id == "rna_type" || prop.b("is_readonly").unwrap_or(false) {
                continue;
            }
            if prop.string("type")? == "POINTER" && !is_id_pointer(&prop) {
                continue;
            }
            let current = node
                .getattr(id.as_str())
                .map(|v| fmt_value(&v))
                .unwrap_or_default();
            props.push(format!(
                "  {} | default {current}",
                describe_prop(&prop, false)?
            ));
        }
        if !props.is_empty() {
            out.push_str(&format!("properties:\n{}\n", props.join("\n")));
        }
        for (attr, title) in [("inputs", "inputs"), ("outputs", "outputs")] {
            let socks = node.g(attr)?.each()?;
            if socks.is_empty() {
                continue;
            }
            out.push_str(&format!("{title}:\n"));
            for (i, s) in socks.iter().enumerate() {
                let (name, id) = (s.string("name")?, s.string("identifier")?);
                let mut line = format!("  {i} {name}");
                if id != name {
                    line.push_str(&format!(" ({id})"));
                }
                line.push_str(&format!(
                    " {}",
                    s.string("bl_idname")?.trim_start_matches("NodeSocket")
                ));
                if let Some(attr) = socket_value_attr(s)
                    && let Ok(v) = s.getattr(attr)
                {
                    line.push_str(&format!(" = {}", fmt_value(&v)));
                }
                if !enabled(s) {
                    line.push_str(" [inactive until a property changes]");
                }
                out.push_str(&line);
                out.push('\n');
            }
        }
        Ok(out)
    })();
    scratch.drop();
    Ok(Reply::text(result?))
}

pub fn run(py: Python<'_>, a: &NodesArgs) -> OpResult {
    let query = a.query.as_deref().unwrap_or("").trim();
    match a.action {
        NodesAction::Search => search(py, query),
        NodesAction::Describe => {
            if query.is_empty() {
                return Err(invalid(
                    "describe needs the node type in query, e.g. ShaderNodeTexNoise",
                ));
            }
            describe_node(py, query)
        }
        NodesAction::Get => {
            let target = a
                .target
                .as_deref()
                .ok_or_else(|| invalid("get needs a target, e.g. material:Name"))?;
            let (tree, label) = resolve(py, target, false, "")?;
            get(py, &tree, &label, a)
        }
        NodesAction::Apply => {
            let target = a
                .target
                .as_deref()
                .ok_or_else(|| invalid("apply needs a target, e.g. material:Name"))?;
            let spec = a
                .spec
                .as_ref()
                .ok_or_else(|| invalid("apply needs a spec"))?;
            let hint = spec
                .nodes
                .iter()
                .find_map(|n| n.kind.as_deref())
                .map(tree_type_for)
                .unwrap_or("GeometryNodeTree");
            let (tree, label) = resolve(py, target, true, hint)?;
            apply(py, &tree, &label, spec, a.clear)
        }
    }
}
