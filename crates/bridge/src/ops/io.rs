//! Files: export with engine presets, import, open/save, undo.

use super::util::select_only;
use crate::error::{OpErr, OpResult, describe, invalid};
use crate::px::{Obj, Px, Saved, bpy, json_to_py};
use crate::{ctx, kwargs, lookup, snapshot};
use bmcp_proto::{ExportArgs, ExportPreset, FileAction, FileArgs, ImportArgs, Reply, UndoArgs};
use pyo3::prelude::*;
use pyo3::types::PyDict;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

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
    Ok(Reply::text(format!(
        "Exported {count} object(s){} to {} ({}, {}){preset_name}.",
        if use_selection { "" } else { " (whole scene)" },
        a.path,
        ext.to_uppercase(),
        human_size(size)
    )))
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

fn verify_blend(py: Python<'_>, path: &str) -> Result<(String, u64, String), OpErr> {
    let meta =
        std::fs::metadata(path).map_err(|e| invalid(format!("cannot verify {path}: {e}")))?;
    let size = meta.len();
    if size < 12 {
        return Err(invalid(format!(
            "saved file {path} is too small ({size} bytes) to be a valid .blend"
        )));
    }
    let mut head = [0u8; 12];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut head))
        .map_err(|e| invalid(format!("cannot read header of {path}: {e}")))?;
    let format = if head.starts_with(b"BLENDER") {
        let ver = String::from_utf8_lossy(&head[7..12]).trim().to_string();
        format!("BLENDER ({ver})")
    } else if head.starts_with(&[0x1f, 0x8b]) {
        "gzip-compressed .blend".to_string()
    } else if head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        "zstd-compressed .blend".to_string()
    } else {
        return Err(invalid(format!(
            "saved file {path} does not have a valid .blend header"
        )));
    };
    let locals = PyDict::new(py);
    locals.set_item("p", path)?;
    let sha: String = py
        .eval(
            c"(lambda h, f: ([h.update(c) for c in iter(lambda: f.read(1048576), b'')], f.close(), h.hexdigest())[2])(__import__('hashlib').sha256(), open(p, 'rb'))",
            Some(&locals),
            None,
        )?
        .extract()?;
    Ok((format, size, sha))
}

fn collect_files(roots: &[String]) -> Result<HashMap<String, Vec<PathBuf>>, OpErr> {
    let mut index: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let mut stack: Vec<PathBuf> = Vec::new();
    for r in roots {
        let p = PathBuf::from(r);
        if !p.exists() {
            return Err(invalid(format!("relink root does not exist: {r}")));
        }
        stack.push(p);
    }
    let mut visited = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            visited += 1;
            if visited > 200_000 {
                break;
            }
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file()
                && let Some(name) = path.file_name().and_then(|n| n.to_str())
            {
                index.entry(name.to_lowercase()).or_default().push(path);
            }
        }
    }
    Ok(index)
}

fn abspath(py: Python<'_>, raw: &str, lib: Option<&Obj<'_>>) -> PyResult<String> {
    let f = bpy(py)?.path("path.abspath")?;
    let res = match lib {
        Some(l) if !l.is_none() => f.call((raw,), Some(&kwargs!(py, "library" => l)))?,
        _ => f.call1((raw,))?,
    };
    res.extract()
}

fn file_deps(py: Python<'_>) -> OpResult {
    let data = bpy(py)?.g("data")?;
    let mut missing = Vec::new();
    let mut packed = Vec::new();
    let mut ok = Vec::new();
    for img in data.g("images")?.each()? {
        let name = img.string("name")?;
        let source = img.string("source").unwrap_or_default();
        if matches!(source.as_str(), "GENERATED" | "VIEWER") {
            continue;
        }
        let is_packed = !img.g("packed_file")?.is_none();
        let raw = img.string("filepath").unwrap_or_default();
        if raw.is_empty() && is_packed {
            packed.push(format!("image {name} (packed)"));
            continue;
        }
        if raw.is_empty() {
            continue;
        }
        let lib = img.g("library").ok();
        let abs = abspath(py, &raw, lib.as_ref()).unwrap_or_else(|_| raw.clone());
        if is_packed {
            packed.push(format!("image {name}: {raw} (packed)"));
        } else if Path::new(&abs).is_file() {
            ok.push(format!("image {name}: {abs}"));
        } else {
            missing.push(format!("image {name}: {raw} (resolved: {abs})"));
        }
    }
    for lib in data.g("libraries")?.each()? {
        let name = lib.string("name")?;
        let raw = lib.string("filepath").unwrap_or_default();
        let parent = lib.g("library").ok();
        let abs = abspath(py, &raw, parent.as_ref()).unwrap_or_else(|_| raw.clone());
        if Path::new(&abs).is_file() {
            ok.push(format!("library {name}: {abs}"));
        } else {
            missing.push(format!("library {name}: {raw} (resolved: {abs})"));
        }
    }
    let mut out = format!(
        "Dependencies: {} missing, {} packed, {} ok external.\n",
        missing.len(),
        packed.len(),
        ok.len()
    );
    if !missing.is_empty() {
        out.push_str("MISSING:\n");
        for line in missing.iter().take(100) {
            out.push_str(&format!("  ! {line}\n"));
        }
    }
    if !packed.is_empty() {
        out.push_str("PACKED:\n");
        for line in packed.iter().take(50) {
            out.push_str(&format!("  * {line}\n"));
        }
    }
    if !ok.is_empty() {
        out.push_str("OK:\n");
        for line in ok.iter().take(50) {
            out.push_str(&format!("  + {line}\n"));
        }
    }
    Ok(Reply::text(out))
}

fn file_relink(py: Python<'_>, a: &FileArgs) -> OpResult {
    if a.roots.is_empty() {
        return Err(invalid("relink needs at least one directory in roots"));
    }
    let index = collect_files(&a.roots)?;
    let data = bpy(py)?.g("data")?;
    let mut resolved = Vec::new();
    let mut ambiguous = Vec::new();
    let mut unresolved = Vec::new();

    for img in data.g("images")?.each()? {
        let source = img.string("source").unwrap_or_default();
        if matches!(source.as_str(), "GENERATED" | "VIEWER") || !img.g("packed_file")?.is_none() {
            continue;
        }
        let raw = img.string("filepath").unwrap_or_default();
        if raw.is_empty() {
            continue;
        }
        let lib = img.g("library").ok();
        let abs = abspath(py, &raw, lib.as_ref()).unwrap_or_else(|_| raw.clone());
        if Path::new(&abs).is_file() {
            continue;
        }
        let name = img.string("name")?;
        let base = Path::new(&raw)
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_lowercase())
            .unwrap_or_default();
        match index.get(&base).map(|v| v.as_slice()) {
            Some([one]) => {
                let target = one.to_string_lossy().to_string();
                if !a.dry_run {
                    img.setattr("filepath", &target)?;
                    let _ = img.call_method0("reload");
                    if a.pack {
                        let _ = img.call_method0("pack");
                    }
                }
                resolved.push(format!("image {name}: {raw} -> {target}"));
            }
            Some(many) if many.len() > 1 => {
                ambiguous.push(format!("image {name}: {raw} ({} matches)", many.len()));
            }
            _ => unresolved.push(format!("image {name}: {raw}")),
        }
    }
    for lib in data.g("libraries")?.each()? {
        let raw = lib.string("filepath").unwrap_or_default();
        if raw.is_empty() {
            continue;
        }
        let parent = lib.g("library").ok();
        let abs = abspath(py, &raw, parent.as_ref()).unwrap_or_else(|_| raw.clone());
        if Path::new(&abs).is_file() {
            continue;
        }
        let name = lib.string("name")?;
        let base = Path::new(&raw)
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_lowercase())
            .unwrap_or_default();
        match index.get(&base).map(|v| v.as_slice()) {
            Some([one]) => {
                let target = one.to_string_lossy().to_string();
                if !a.dry_run {
                    lib.setattr("filepath", &target)?;
                    let _ = lib.call_method0("reload");
                }
                resolved.push(format!("library {name}: {raw} -> {target}"));
            }
            Some(many) if many.len() > 1 => {
                ambiguous.push(format!("library {name}: {raw} ({} matches)", many.len()));
            }
            _ => unresolved.push(format!("library {name}: {raw}")),
        }
    }
    let verb = if a.dry_run {
        "Would relink"
    } else {
        "Relinked"
    };
    let mut out = format!(
        "{verb} {} asset(s); {} ambiguous, {} unresolved.\n",
        resolved.len(),
        ambiguous.len(),
        unresolved.len()
    );
    for l in &resolved {
        out.push_str(&format!("  + {l}\n"));
    }
    for l in &ambiguous {
        out.push_str(&format!("  ? {l}\n"));
    }
    for l in &unresolved {
        out.push_str(&format!("  ! {l}\n"));
    }
    Ok(Reply::text(out))
}

fn orphan_counts(py: Python<'_>) -> PyResult<Vec<(&'static str, usize)>> {
    let data = bpy(py)?.g("data")?;
    let mut counts = Vec::new();
    for kind in [
        "meshes",
        "materials",
        "images",
        "node_groups",
        "actions",
        "textures",
        "curves",
        "lights",
        "cameras",
        "collections",
    ] {
        if let Ok(coll) = data.g(kind) {
            let n = coll
                .each()?
                .iter()
                .filter(|item| item.i("users").unwrap_or(1) == 0)
                .count();
            if n > 0 {
                counts.push((kind, n));
            }
        }
    }
    Ok(counts)
}

fn file_purge(py: Python<'_>, a: &FileArgs) -> OpResult {
    let before = orphan_counts(py)?;
    let total_before: usize = before.iter().map(|(_, n)| *n).sum();
    if a.dry_run {
        if total_before == 0 {
            return Ok(Reply::text("No orphan datablocks found."));
        }
        let parts: Vec<String> = before.iter().map(|(k, n)| format!("{n} {k}")).collect();
        return Ok(Reply::text(format!(
            "Dry run: {total_before} orphan datablock(s) would be purged ({}).",
            parts.join(", ")
        )));
    }
    let removed: i64 = bpy(py)?
        .path("data.orphans_purge")?
        .call((), Some(&kwargs!(py, "do_recursive" => true)))?
        .extract()?;
    let after = orphan_counts(py)?;
    let total_after: usize = after.iter().map(|(_, n)| *n).sum();
    Ok(Reply::text(format!(
        "Purged {removed} orphan datablock(s) ({total_before} -> {total_after} remaining)."
    )))
}

fn run_save(
    py: Python<'_>,
    a: &FileArgs,
    op_path: &str,
    kw: &Bound<'_, PyDict>,
    dest: &str,
) -> OpResult {
    let mut saved = Saved::default();
    if a.no_thumbnail
        && let Ok(fp) = bpy(py)?.path("context.preferences.filepaths")
    {
        saved.try_set(&fp, "file_preview_type", "NONE");
    }
    if let Some(compress) = a.compress {
        kw.set_item("compress", compress)?;
    }
    let res = call_op(py, op_path, kw);
    saved.restore();
    res?;
    let mut extra = String::new();
    let mut data = None;
    if a.verify {
        let (fmt, size, sha) = verify_blend(py, dest)?;
        extra = format!(
            " Verified {fmt}, {} ({size} bytes), sha256={sha}.",
            human_size(size)
        );
        data = Some(json!({
            "path": dest,
            "format": fmt,
            "size_bytes": size,
            "sha256": sha,
        }));
    }
    Ok(Reply {
        text: extra,
        data,
        blobs: Vec::new(),
    })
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
            let kw = PyDict::new(py);
            let mut reply = run_save(py, a, "wm.save_mainfile", &kw, &current)?;
            crate::runtime::set_dirty(false);
            reply.text = format!("Saved {current}.{}", reply.text);
            Ok(reply)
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
            let kw = kwargs!(py, "filepath" => path, "copy" => copy);
            let mut reply = run_save(py, a, "wm.save_as_mainfile", &kw, path)?;
            if !copy {
                crate::runtime::set_dirty(false);
            }
            reply.text = if copy {
                format!(
                    "Saved a copy to {path}; the working file is unchanged.{}",
                    reply.text
                )
            } else {
                format!("Saved as {path}.{}", reply.text)
            };
            Ok(reply)
        }
        FileAction::Deps => file_deps(py),
        FileAction::Relink => file_relink(py, a),
        FileAction::Purge => file_purge(py, a),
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
