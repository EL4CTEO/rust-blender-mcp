//! Files: export with engine presets, import, open/save, undo.

use super::util::{select_only, update};
use crate::error::{OpErr, OpResult, describe, invalid};
use crate::px::{Obj, Px, bpy, json_to_py};
use crate::{ctx, kwargs, lookup, snapshot};
use bmcp_proto::{ExportArgs, ExportPreset, FileAction, FileArgs, ImportArgs, Reply, UndoArgs};
use pyo3::prelude::*;
use pyo3::types::PyDict;
use serde_json::{Map, Value, json};
use std::ffi::CStr;
use std::path::Path;

struct Exporter {
    op: &'static str,
    /// Keyword that restricts the export to the selection.
    selection: &'static str,
    base: Value,
}

fn exporter(ext: &str) -> Option<Exporter> {
    let e = |op, selection, base| {
        Some(Exporter {
            op,
            selection,
            base,
        })
    };
    match ext {
        "glb" => e(
            "export_scene.gltf",
            "use_selection",
            json!({"export_format": "GLB", "export_apply": true}),
        ),
        "gltf" => e(
            "export_scene.gltf",
            "use_selection",
            json!({"export_format": "GLTF_SEPARATE", "export_apply": true}),
        ),
        "fbx" => e(
            "export_scene.fbx",
            "use_selection",
            json!({"use_mesh_modifiers": true, "add_leaf_bones": false}),
        ),
        "obj" => e(
            "wm.obj_export",
            "export_selected_objects",
            json!({"apply_modifiers": true}),
        ),
        "stl" => e(
            "wm.stl_export",
            "export_selected_objects",
            json!({"apply_modifiers": true}),
        ),
        "ply" => e(
            "wm.ply_export",
            "export_selected_objects",
            json!({"apply_modifiers": true}),
        ),
        "usd" | "usdc" | "usda" | "usdz" => e("wm.usd_export", "selected_objects_only", json!({})),
        "abc" => e("wm.alembic_export", "selected", json!({})),
        _ => None,
    }
}

fn importer(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "glb" | "gltf" => "import_scene.gltf",
        "fbx" => "import_scene.fbx",
        "obj" => "wm.obj_import",
        "stl" => "wm.stl_import",
        "ply" => "wm.ply_import",
        "usd" | "usdc" | "usda" | "usdz" => "wm.usd_import",
        "abc" => "wm.alembic_import",
        "svg" => "import_curve.svg",
        _ => return None,
    })
}

/// Format and operator settings for each destination.
fn preset(p: ExportPreset, unit_scale: f64) -> (&'static str, Value) {
    let rigs = json!(["MESH", "ARMATURE", "EMPTY"]);
    match p {
        ExportPreset::Unity => (
            "fbx",
            json!({"apply_scale_options": "FBX_SCALE_ALL", "axis_forward": "-Z", "axis_up": "Y", "bake_space_transform": true, "object_types": rigs}),
        ),
        ExportPreset::Unreal => (
            "fbx",
            json!({"mesh_smooth_type": "FACE", "object_types": rigs}),
        ),
        ExportPreset::Godot => ("glb", json!({"export_apply": true})),
        ExportPreset::Web => (
            "glb",
            json!({"export_apply": true, "export_draco_mesh_compression_enable": true}),
        ),
        // Slicers read STL numbers as millimetres.
        ExportPreset::Print => ("stl", json!({"global_scale": 1000.0 * unit_scale})),
    }
}

fn extension(path: &str) -> String {
    Path::new(path)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// Builds operator keyword arguments, keeping only what this Blender's
/// operator accepts. Unknown keys from the caller are an error; unknown keys
/// from a preset are dropped (operators change between versions).
pub(crate) fn op_kwargs<'py>(
    py: Python<'py>,
    op: &Obj<'py>,
    preset: &Map<String, Value>,
    user: &Map<String, Value>,
) -> Result<Bound<'py, PyDict>, OpErr> {
    let props = op.call_method0("get_rna_type")?.g("properties")?;
    let kw = PyDict::new(py);
    for (source, strict) in [(preset, false), (user, true)] {
        for (k, v) in source {
            let prop = props.call_method1("get", (k.as_str(),))?;
            if prop.is_none() {
                if strict {
                    let known: Vec<String> = props
                        .each()?
                        .iter()
                        .filter_map(|p| p.string("identifier").ok())
                        .filter(|i| i != "rna_type")
                        .collect();
                    return Err(invalid(format!(
                        "the operator has no option '{k}'. Options: {}",
                        known.join(", ")
                    )));
                }
                continue;
            }
            let value =
                if v.is_array() && prop.string("type")? == "ENUM" && prop.b("is_enum_flag")? {
                    py.import("builtins")?
                        .getattr("set")?
                        .call1((json_to_py(py, v)?,))?
                } else {
                    json_to_py(py, v)?
                };
            kw.set_item(k, value)?;
        }
    }
    Ok(kw)
}

pub(crate) fn call_op<'py>(
    py: Python<'py>,
    path: &str,
    kw: &Bound<'py, PyDict>,
) -> Result<(), OpErr> {
    let op = bpy(py)?.g("ops")?.path(path)?;
    let result = op
        .call((), Some(kw))
        .map_err(|e| invalid(format!("bpy.ops.{path} failed: {}", describe(py, &e))))?;
    let finished = result.contains("FINISHED").unwrap_or(false);
    if !finished {
        return Err(invalid(format!(
            "bpy.ops.{path} did not finish (returned {result})"
        )));
    }
    Ok(())
}

fn human_size(bytes: u64) -> String {
    if bytes >= 1 << 20 {
        format!("{:.1} MB", bytes as f64 / (1 << 20) as f64)
    } else {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    }
}

/// An axis name as (negative, letter): accepts X, -Z, +Y, NEGATIVE_Z...
fn axis(value: &str) -> Result<(bool, &'static str), OpErr> {
    let up = value.trim().to_uppercase().replace([' ', '_'], "");
    let (neg, rest) = if let Some(r) = up.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = up.strip_prefix("NEGATIVE") {
        (true, r)
    } else if let Some(r) = up.strip_prefix('+') {
        (false, r)
    } else if let Some(r) = up.strip_prefix("POSITIVE") {
        (false, r)
    } else {
        (false, up.as_str())
    };
    let letter = match rest {
        "X" => "X",
        "Y" => "Y",
        "Z" => "Z",
        _ => {
            return Err(invalid(format!(
                "unknown axis '{value}' (X, Y, Z, -X, -Y, -Z)"
            )));
        }
    };
    Ok((neg, letter))
}

/// The typed export fields as this exporter's own keyword arguments.
/// has tells whether the operator takes an option.
fn typed_options(
    a: &ExportArgs,
    ext: &str,
    has: impl Fn(&str) -> bool,
    notes: &mut Vec<String>,
) -> Result<Map<String, Value>, OpErr> {
    let fmt = ext.to_uppercase();
    let mut out = Map::new();
    let first = |keys: &[&'static str]| keys.iter().copied().find(|k| has(k));
    if let Some(tri) = a.triangulate {
        match first(&[
            "use_triangles",
            "export_triangulated_mesh",
            "triangulate_meshes",
            "triangulate",
        ]) {
            Some(k) => {
                out.insert(k.into(), json!(tri));
            }
            None if matches!(ext, "glb" | "gltf" | "stl") => {
                if !tri {
                    return Err(invalid(format!(
                        "{fmt} always stores triangles; triangulate=false is not possible"
                    )));
                }
                notes.push(format!("{fmt} always stores triangles."));
            }
            None => {
                return Err(invalid(format!(
                    "the {fmt} exporter has no triangulate option"
                )));
            }
        }
    }
    if let Some(scale) = a.unit_scale {
        if !(scale > 0.0 && scale.is_finite()) {
            return Err(invalid("unit_scale must be a positive number"));
        }
        if !has("global_scale") {
            return Err(invalid(format!(
                "the {fmt} exporter has no scale option (FBX, OBJ, STL, PLY and Alembic do); scale the objects or the scene unit instead"
            )));
        }
        out.insert("global_scale".into(), json!(scale));
    }
    // FBX writes -Z, the other exporters NEGATIVE_Z.
    let short = |(neg, letter): (bool, &str)| format!("{}{letter}", if neg { "-" } else { "" });
    let long =
        |(neg, letter): (bool, &str)| format!("{}{letter}", if neg { "NEGATIVE_" } else { "" });
    if let Some(f) = &a.axis_forward {
        let ax = axis(f)?;
        if has("axis_forward") {
            out.insert("axis_forward".into(), json!(short(ax)));
        } else if has("forward_axis") {
            out.insert("forward_axis".into(), json!(long(ax)));
        } else if has("export_global_forward_selection") {
            out.insert("export_global_forward_selection".into(), json!(long(ax)));
            out.insert("convert_orientation".into(), json!(true));
        } else {
            return Err(invalid(format!(
                "the {fmt} exporter has no forward axis option"
            )));
        }
    }
    if let Some(u) = &a.axis_up {
        let ax = axis(u)?;
        if has("axis_up") {
            out.insert("axis_up".into(), json!(short(ax)));
        } else if has("up_axis") {
            out.insert("up_axis".into(), json!(long(ax)));
        } else if has("export_global_up_selection") {
            out.insert("export_global_up_selection".into(), json!(long(ax)));
            out.insert("convert_orientation".into(), json!(true));
        } else if has("export_yup") {
            match ax {
                (false, "Y") => out.insert("export_yup".into(), json!(true)),
                (false, "Z") => out.insert("export_yup".into(), json!(false)),
                _ => {
                    return Err(invalid(format!(
                        "the {fmt} exporter writes Y or Z up, not {u}"
                    )));
                }
            };
        } else {
            return Err(invalid(format!("the {fmt} exporter has no up axis option")));
        }
    }
    Ok(out)
}

/// Helpers for verify_reimport: what an export should contain, and a
/// scratch import that removes every datablock it brought in.
const VERIFY: &CStr = cr#"
import bpy

SKIP = {"window_managers", "screens", "workspaces"}

def ids():
    out = {}
    for p in bpy.data.bl_rna.properties:
        if p.type != "COLLECTION" or p.identifier in SKIP:
            continue
        coll = getattr(bpy.data, p.identifier, None)
        try:
            items = list(coll)
        except TypeError:
            continue
        for i in items:
            if isinstance(i, bpy.types.ID):
                out[i.as_pointer()] = i
    return out

def geometry(objs, evaluated):
    """Mesh objects, triangles and materials used by faces."""
    dg = bpy.context.evaluated_depsgraph_get() if evaluated else None
    count = tris = 0
    mats = set()
    for o in objs:
        if o.type != "MESH":
            continue
        src = o.evaluated_get(dg) if dg else o
        me = src.to_mesh() if dg else o.data
        count += 1
        tris += len(me.loops) - 2 * len(me.polygons)
        idx = [0] * len(me.polygons)
        me.polygons.foreach_get("material_index", idx)
        slots = src.material_slots
        for i in set(idx):
            if i < len(slots) and slots[i].material is not None:
                mats.add(slots[i].material.name)
        if dg:
            src.to_mesh_clear()
    return count, tris, len(mats)

def begin(name):
    vl = bpy.context.view_layer
    state = {
        "before": ids(),
        "selected": [o for o in vl.objects if o.select_get()],
        "active": vl.objects.active,
        "layer": vl.active_layer_collection,
    }
    coll = bpy.data.collections.new(name)
    bpy.context.scene.collection.children.link(coll)
    vl.active_layer_collection = vl.layer_collection.children[coll.name]
    return state

def measure(state):
    new = [i for p, i in ids().items() if p not in state["before"]]
    return geometry([i for i in new if isinstance(i, bpy.types.Object)], False)

def finish(state):
    vl = bpy.context.view_layer
    try:
        vl.active_layer_collection = state["layer"]
    except Exception:
        pass
    new = [i for p, i in ids().items() if p not in state["before"]]
    if new:
        bpy.data.batch_remove(new)
    for o in vl.objects:
        o.select_set(False)
    for o in state["selected"]:
        try:
            o.select_set(True)
        except Exception:
            pass
    vl.objects.active = state["active"]
    return len([p for p in ids() if p not in state["before"]])
"#;

/// Imports the written file into a scratch collection, measures it and
/// removes everything the import created. Returns the measurement and how
/// many datablocks could not be removed.
fn reimport<'py>(
    py: Python<'py>,
    helpers: &Bound<'py, PyDict>,
    path: &str,
    ext: &str,
) -> Result<(Value, usize), OpErr> {
    let Some(op_path) = importer(ext) else {
        return Err(invalid(format!("cannot re-import '.{ext}' to verify it")));
    };
    let call = |name: &str, args: (Obj<'py>,)| -> Result<Obj<'py>, OpErr> {
        helpers
            .get_item(name)?
            .ok_or_else(|| invalid("the verify helper is missing"))?
            .call1(args)
            .map_err(|e| invalid(format!("verify_reimport failed: {}", describe(py, &e))))
    };
    let state = call(
        "begin",
        (pyo3::types::PyString::new(py, "_bmcp_verify_reimport").into_any(),),
    )?;
    let measured = (|| {
        let op = bpy(py)?.g("ops")?.path(op_path)?;
        let mut base = Map::new();
        base.insert("filepath".into(), json!(path));
        let kw = op_kwargs(py, &op, &base, &Map::new())?;
        let ov = ctx::enter(py)?;
        let result = call_op(py, op_path, &kw);
        ov.exit();
        result?;
        call("measure", (state.clone(),))
    })();
    let left: usize = call("finish", (state,))?.extract()?;
    Ok((geometry_json(&measured?)?, left))
}

/// The (mesh objects, triangles, materials) tuple of the geometry helper.
fn geometry_json(v: &Obj<'_>) -> PyResult<Value> {
    let (objects, triangles, materials): (u64, u64, u64) = v.extract()?;
    Ok(json!({"objects": objects, "triangles": triangles, "materials": materials}))
}

pub fn export(py: Python<'_>, a: &ExportArgs) -> OpResult {
    let bpy = bpy(py)?;
    let scene = bpy.path("context.scene")?;
    let unit: f64 = scene.path("unit_settings.scale_length")?.extract()?;
    let ext = extension(&a.path);
    let (preset_kw, preset_name) = match a.preset {
        Some(p) => {
            let (want, kw) = preset(p, unit);
            if ext != want {
                return Err(invalid(format!(
                    "the {p:?} preset writes .{want}; change the path extension from .{ext}"
                )));
            }
            (kw, format!(" with the {p:?} preset"))
        }
        None => (json!({}), String::new()),
    };
    let Some(exp) = exporter(&ext) else {
        return Err(invalid(format!(
            "cannot export '.{ext}'. Supported: glb, gltf, fbx, obj, stl, ply, usd, usdc, usda, usdz, abc"
        )));
    };
    if let Some(dir) = Path::new(&a.path)
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
    {
        std::fs::create_dir_all(dir)
            .map_err(|e| invalid(format!("cannot create {}: {e}", dir.display())))?;
    }

    // Explicit objects, else the selection when asked for, else everything.
    let all = scene.g("objects")?.each()?;
    let selected_count = all
        .iter()
        .filter(|o| {
            o.call_method0("select_get")
                .and_then(|s| s.is_truthy())
                .unwrap_or(false)
        })
        .count();
    let targets = if a.objects.is_empty() {
        Vec::new()
    } else {
        lookup::objects(py, &a.objects)?
    };
    let use_selection = !targets.is_empty() || a.selected;
    let count = if !targets.is_empty() {
        targets.len()
    } else if a.selected {
        if selected_count == 0 {
            return Err(invalid("selected=true but nothing is selected"));
        }
        selected_count
    } else {
        all.len()
    };

    let mut base = exp.base.as_object().cloned().unwrap_or_default();
    base.extend(preset_kw.as_object().cloned().unwrap_or_default());
    base.insert(exp.selection.to_string(), json!(use_selection));
    base.insert("filepath".into(), json!(a.path));
    let op = bpy.g("ops")?.path(exp.op)?;
    let props = op.call_method0("get_rna_type")?.g("properties")?;
    let has = |k: &str| props.call_method1("get", (k,)).is_ok_and(|p| !p.is_none());
    let mut notes = Vec::new();
    let typed = typed_options(a, &ext, has, &mut notes)?;
    base.extend(typed.clone());
    // Whether the file holds the meshes with their modifiers applied.
    let applied = ["export_apply", "use_mesh_modifiers", "apply_modifiers"]
        .iter()
        .filter_map(|k| a.options.get(*k).or_else(|| base.get(*k)))
        .all(|v| v.as_bool() != Some(false));
    let verify = if a.verify_reimport {
        let helpers = PyDict::new(py);
        py.run(VERIFY, Some(&helpers), None)?;
        let exported: Vec<Obj<'_>> = if !targets.is_empty() {
            targets.clone()
        } else if a.selected {
            all.iter()
                .filter(|o| {
                    o.call_method0("select_get")
                        .and_then(|s| s.is_truthy())
                        .unwrap_or(false)
                })
                .cloned()
                .collect()
        } else {
            all.clone()
        };
        update(py);
        let expected = helpers
            .get_item("geometry")?
            .ok_or_else(|| invalid("the verify helper is missing"))?
            .call1((exported, applied))
            .map_err(|e| invalid(format!("verify_reimport failed: {}", describe(py, &e))))?;
        Some((helpers, geometry_json(&expected)?))
    } else {
        None
    };
    let ov = ctx::enter(py)?;
    let result = (|| {
        let kw = op_kwargs(py, &op, &base, &a.options)?;
        let selection = if targets.is_empty() {
            None
        } else {
            Some(select_only(py, &targets)?)
        };
        let result = call_op(py, exp.op, &kw);
        if let Some(selection) = selection {
            selection.restore();
        }
        result
    })();
    ov.exit();
    result?;
    let size = std::fs::metadata(&a.path).map(|m| m.len()).map_err(|_| {
        invalid(format!(
            "the exporter reported success but {} does not exist",
            a.path
        ))
    })?;
    let mut text = format!(
        "Exported {count} object(s){} to {} ({}, {}){preset_name}.",
        if use_selection { "" } else { " (whole scene)" },
        a.path,
        ext.to_uppercase(),
        human_size(size)
    );
    for note in &notes {
        text.push(' ');
        text.push_str(note);
    }
    let mut data = json!({
        "path": a.path,
        "format": ext,
        "bytes": size,
        "objects": count,
        "whole_scene": !use_selection,
        "options": typed,
    });
    if let Some((helpers, mut expected)) = verify {
        // STL and PLY files hold one merged mesh, without materials.
        let merged = matches!(ext.as_str(), "stl" | "ply");
        let no_materials = merged || ext == "abc";
        if merged && expected["objects"].as_u64().unwrap_or(0) > 1 {
            expected["objects"] = json!(1);
        }
        let (imported, left) = reimport(py, &helpers, &a.path, &ext)?;
        let same = |k: &str| expected[k] == imported[k];
        let objects_ok = same("objects");
        let tris_ok = same("triangles");
        let materials_ok = if no_materials {
            None
        } else {
            Some(same("materials"))
        };
        let parity = objects_ok && tris_ok && materials_ok.unwrap_or(true);
        let show = |v: &Value| {
            format!(
                "{} mesh object(s), {} tris{}",
                v["objects"],
                v["triangles"],
                if no_materials {
                    String::new()
                } else {
                    format!(", {} material(s)", v["materials"])
                }
            )
        };
        text.push_str(&format!(
            "\nRe-import check: {} (expected {}): {}. {}",
            show(&imported),
            show(&expected),
            if parity { "match" } else { "MISMATCH" },
            if left == 0 {
                "The scratch import was removed; the scene is unchanged.".to_string()
            } else {
                format!("{left} datablock(s) from the scratch import could not be removed.")
            }
        ));
        data["verify"] = json!({
            "expected": expected,
            "imported": imported,
            "match": {"objects": objects_ok, "triangles": tris_ok, "materials": materials_ok},
            "parity": parity,
            "leftovers": left,
        });
    }
    Ok(Reply {
        text,
        data: Some(data),
        ..Default::default()
    })
}

pub fn import(py: Python<'_>, a: &ImportArgs) -> OpResult {
    if !Path::new(&a.path).is_file() {
        return Err(invalid(format!("file not found: {}", a.path)));
    }
    let ext = extension(&a.path);
    let bpy = bpy(py)?;
    if ext == "blend" {
        // Append every object of the file into the current scene.
        let cm = bpy.path("data.libraries")?.call_method(
            "load",
            (&a.path,),
            Some(&kwargs!(py, "link" => false)),
        )?;
        let pair = cm.call_method0("__enter__")?;
        let (src, dst) = (pair.get_item(0)?, pair.get_item(1)?);
        dst.setattr("objects", src.g("objects")?)?;
        cm.call_method1("__exit__", (py.None(), py.None(), py.None()))?;
        let target = bpy.path("context.scene.collection.objects")?;
        let mut n = 0;
        for o in dst.g("objects")?.each()? {
            if !o.is_none() {
                target.call_method1("link", (o,))?;
                n += 1;
            }
        }
        return Ok(Reply::text(format!(
            "Appended {n} object(s) from {}.",
            a.path
        )));
    }
    let Some(op_path) = importer(&ext) else {
        return Err(invalid(format!(
            "cannot import '.{ext}'. Supported: glb, gltf, fbx, obj, stl, ply, usd, usdc, usda, usdz, abc, svg, blend"
        )));
    };
    let op = bpy.g("ops")?.path(op_path)?;
    let mut base = Map::new();
    base.insert("filepath".into(), json!(a.path));
    let kw = op_kwargs(py, &op, &base, &a.options)?;
    call_op(py, op_path, &kw)?;
    Ok(Reply::text(format!("Imported {}.", a.path)))
}

fn require_blend(path: &Option<String>) -> Result<&str, OpErr> {
    let p = path
        .as_deref()
        .ok_or_else(|| invalid("this action needs a path"))?;
    if extension(p) != "blend" {
        return Err(invalid("the path must end in .blend"));
    }
    Ok(p)
}

pub fn file(py: Python<'_>, a: &FileArgs) -> OpResult {
    let bpy = bpy(py)?;
    let data = bpy.g("data")?;
    let current = data.string("filepath")?;
    let dirty = crate::runtime::is_dirty(py);
    let guard_unsaved = |what: &str| -> Result<(), OpErr> {
        if dirty && !a.discard_changes {
            return Err(invalid(format!(
                "the current file has unsaved changes. Save first, or pass discard_changes=true to {what} anyway."
            )));
        }
        Ok(())
    };
    match a.action {
        FileAction::Info => {
            let size = std::fs::metadata(&current)
                .map(|m| human_size(m.len()))
                .unwrap_or_else(|_| "-".into());
            let counts: Vec<String> = [
                "objects",
                "meshes",
                "materials",
                "images",
                "node_groups",
                "actions",
                "collections",
                "scenes",
            ]
            .iter()
            .filter_map(|k| {
                data.g(k)
                    .and_then(|c| c.len())
                    .ok()
                    .map(|n| format!("{n} {k}"))
            })
            .collect();
            Ok(Reply::text(format!(
                "file: {}\nunsaved changes: {}\nsize on disk: {size}\nBlender {} ({})\ncontents: {}\n",
                if current.is_empty() {
                    "<never saved>".into()
                } else {
                    current
                },
                if dirty { "yes" } else { "no" },
                bpy.path("app.version_string")?.extract::<String>()?,
                if bpy.path("app.background")?.extract::<bool>()? {
                    "headless"
                } else {
                    "interactive"
                },
                counts.join(", ")
            )))
        }
        FileAction::Open => {
            let path = require_blend(&a.path)?;
            if !Path::new(path).is_file() {
                return Err(invalid(format!("file not found: {path}")));
            }
            guard_unsaved("open")?;
            call_op(py, "wm.open_mainfile", &kwargs!(py, "filepath" => path))?;
            crate::runtime::set_dirty(false);
            ctx::reset_baseline();
            Ok(Reply::text(format!("Opened {path}.")))
        }
        FileAction::New => {
            guard_unsaved("start a new file")?;
            call_op(py, "wm.read_homefile", &PyDict::new(py))?;
            crate::runtime::set_dirty(false);
            ctx::reset_baseline();
            Ok(Reply::text("Started a new file from the startup scene."))
        }
        FileAction::Save => {
            if current.is_empty() {
                return Err(invalid(
                    "the file has never been saved; use save_as with a path",
                ));
            }
            call_op(py, "wm.save_mainfile", &PyDict::new(py))?;
            crate::runtime::set_dirty(false);
            Ok(Reply::text(format!("Saved {current}.")))
        }
        FileAction::SaveAs | FileAction::SaveCopy => {
            let path = require_blend(&a.path)?;
            if let Some(dir) = Path::new(path)
                .parent()
                .filter(|d| !d.as_os_str().is_empty())
            {
                std::fs::create_dir_all(dir)
                    .map_err(|e| invalid(format!("cannot create {}: {e}", dir.display())))?;
            }
            let copy = a.action == FileAction::SaveCopy;
            call_op(
                py,
                "wm.save_as_mainfile",
                &kwargs!(py, "filepath" => path, "copy" => copy),
            )?;
            if !copy {
                crate::runtime::set_dirty(false);
            }
            Ok(Reply::text(if copy {
                format!("Saved a copy to {path}; the working file is unchanged.")
            } else {
                format!("Saved as {path}.")
            }))
        }
    }
}

pub fn undo(py: Python<'_>, a: &UndoArgs) -> OpResult {
    let before = snapshot::take(py)?;
    let op = bpy(py)?
        .path("ops.ed")?
        .g(if a.redo { "redo" } else { "undo" })?;
    let ov = ctx::enter(py)?;
    let steps = a.steps.unwrap_or(1).clamp(1, 64);
    let mut done = 0;
    for _ in 0..steps {
        match op.call0() {
            Ok(r) if r.contains("FINISHED").unwrap_or(false) => done += 1,
            _ => break,
        }
    }
    ov.exit();
    let word = if a.redo { "Redid" } else { "Undid" };
    if done > 0 {
        crate::runtime::set_dirty(true);
    }
    let mut text = format!("{word} {done} of {steps} step(s).");
    if done < steps {
        text.push_str(" Nothing more in the history.");
    }
    match snapshot::diff(&before, &snapshot::take(py)?) {
        Some(d) => text.push_str(&format!("\nchanges:\n{d}\n")),
        None => text.push_str("\nNo tracked change in the scene."),
    }
    Ok(Reply::text(text))
}
