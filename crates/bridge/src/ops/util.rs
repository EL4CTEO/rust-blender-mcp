//! Helpers shared by the structured tools.

use crate::error::{OpErr, describe, invalid};
use crate::kwargs;
use crate::px::{Obj, Px, bpy};
use pyo3::prelude::*;

/// Recomputes world matrices after data-level changes.
pub fn update(py: Python<'_>) {
    let _ = bpy(py).and_then(|b| b.path("context.view_layer")?.call_method0("update"));
}

/// Leaves edit, sculpt or paint mode: the structured tools work on object data.
pub fn object_mode(py: Python<'_>) -> Result<(), OpErr> {
    let bpy = bpy(py)?;
    let mode: String = bpy.path("context.mode")?.extract()?;
    if mode != "OBJECT" {
        bpy.path("ops.object.mode_set")?
            .call((), Some(&kwargs!(py, "mode" => "OBJECT")))
            .map_err(|e| invalid(format!("could not leave {mode} mode: {}", describe(py, &e))))?;
    }
    Ok(())
}

pub fn mode_set(py: Python<'_>, mode: &str) -> Result<(), OpErr> {
    bpy(py)?
        .path("ops.object.mode_set")?
        .call((), Some(&kwargs!(py, "mode" => mode)))
        .map_err(|e| invalid(format!("could not enter {mode} mode: {}", describe(py, &e))))?;
    Ok(())
}

fn is_selected(o: &Obj<'_>) -> bool {
    o.call_method0("select_get")
        .and_then(|s| s.is_truthy())
        .unwrap_or(false)
}

/// The selection as it was before select_only, to put back afterwards.
pub struct Selection<'py> {
    objects: Obj<'py>,
    selected: Vec<Obj<'py>>,
    active: Obj<'py>,
}

/// Selects exactly these objects and makes the first one active, which is
/// what operators act on.
pub fn select_only<'py>(py: Python<'py>, objs: &[Obj<'py>]) -> Result<Selection<'py>, OpErr> {
    let objects = bpy(py)?.path("context.view_layer.objects")?;
    let active = objects.g("active")?;
    let mut selected = Vec::new();
    for o in objects.each()? {
        if is_selected(&o) {
            let _ = o.call_method1("select_set", (false,));
            selected.push(o);
        }
    }
    let saved = Selection {
        active,
        objects: objects.clone(),
        selected,
    };
    for o in objs {
        let ok = o.call_method1("select_set", (true,)).is_ok() && is_selected(o);
        if !ok {
            let name = o.string("name").unwrap_or_default();
            saved.restore();
            return Err(invalid(format!(
                "'{name}' is hidden or not in the active view layer, so operators cannot act on it; make it visible first"
            )));
        }
    }
    if let Some(first) = objs.first()
        && let Err(err) = objects.setattr("active", first)
    {
        saved.restore();
        return Err(err.into());
    }
    Ok(saved)
}

impl Selection<'_> {
    /// Puts the earlier selection back. Objects that no longer exist are skipped.
    pub fn restore(self) {
        if let Ok(all) = self.objects.each() {
            for o in all {
                let _ = o.call_method1("select_set", (false,));
            }
        }
        for o in &self.selected {
            let _ = o.call_method1("select_set", (true,));
        }
        // A removed object raises on access: then leave the active one alone.
        if self.active.is_none() || self.active.getattr("name").is_ok() {
            let _ = self.objects.setattr("active", &self.active);
        }
    }
}

pub fn matrix(o: &Obj<'_>) -> PyResult<Vec<Vec<f64>>> {
    o.g("matrix_world")?.extract()
}

pub fn translation(o: &Obj<'_>) -> PyResult<[f64; 3]> {
    let m = matrix(o)?;
    Ok([m[0][3], m[1][3], m[2][3]])
}

/// The collection with this name, created under the scene collection if missing.
pub fn ensure_collection<'py>(py: Python<'py>, name: &str) -> PyResult<Obj<'py>> {
    let bpy = bpy(py)?;
    let scene_coll = bpy.path("context.scene.collection")?;
    if name == scene_coll.string("name")? {
        return Ok(scene_coll);
    }
    let colls = bpy.path("data.collections")?;
    let found = colls.call_method1("get", (name,))?;
    if !found.is_none() {
        return Ok(found);
    }
    let made = colls.call_method1("new", (name,))?;
    scene_coll.g("children")?.call_method1("link", (&made,))?;
    Ok(made)
}

/// Moves an object so that it is in this collection only.
pub fn move_to_collection(o: &Obj<'_>, coll: &Obj<'_>) -> PyResult<()> {
    for c in o.g("users_collection")?.each()? {
        c.g("objects")?.call_method1("unlink", (o,))?;
    }
    coll.g("objects")?.call_method1("link", (o,))?;
    Ok(())
}

/// Sets or clears the parent without moving the child in world space.
/// World matrices must be current (call update first).
pub fn set_parent<'py>(child: &Obj<'py>, parent: Option<&Obj<'py>>) -> Result<(), OpErr> {
    let py = child.py();
    let world = child.g("matrix_world")?.call_method0("copy")?;
    match parent {
        Some(p) => {
            child.setattr("parent", p)?;
            let now = child.g("parent")?;
            if now.is_none() || now.string("name")? != p.string("name")? {
                return Err(invalid(format!(
                    "cannot parent '{}' to '{}' (that would make a loop)",
                    child.string("name")?,
                    p.string("name")?
                )));
            }
            child.setattr(
                "matrix_parent_inverse",
                p.g("matrix_world")?.call_method0("inverted")?,
            )?;
        }
        None => child.setattr("parent", py.None())?,
    }
    child.setattr("matrix_world", world)?;
    Ok(())
}

/// Removes datablocks nothing uses any more.
pub fn remove_orphans(py: Python<'_>, ids: Vec<Obj<'_>>) {
    let orphans: Vec<&Obj<'_>> = ids
        .iter()
        .filter(|d| d.i("users").is_ok_and(|u| u == 0))
        .collect();
    if !orphans.is_empty() {
        let _ = bpy(py).and_then(|b| b.g("data")?.call_method1("batch_remove", (orphans,)));
    }
}

/// Assigns a material: to one slot, or replacing every slot.
pub fn assign_material(o: &Obj<'_>, material: &Obj<'_>, slot: Option<usize>) -> Result<(), OpErr> {
    let name = o.string("name")?;
    let mats = o
        .opt("data")?
        .and_then(|d| d.getattr("materials").ok())
        .ok_or_else(|| {
            invalid(format!(
                "'{name}' ({}) cannot take a material",
                o.string("type").unwrap_or_default()
            ))
        })?;
    match slot {
        None => {
            mats.call_method0("clear")?;
            mats.call_method1("append", (material,))?;
        }
        Some(i) => {
            // Blender holds at most 32767 slots per object.
            if i >= 32_767 {
                return Err(invalid(format!("slot {i} is out of range (0 to 32766)")));
            }
            while mats.len()? <= i {
                let before = mats.len()?;
                mats.call_method1("append", (o.py().None(),))?;
                if mats.len()? == before {
                    return Err(invalid(format!(
                        "'{name}' cannot hold {} material slots",
                        i + 1
                    )));
                }
            }
            mats.set_item(i, material)?;
        }
    }
    Ok(())
}

/// Users of a datablock that are real objects or materials: a fake user only
/// keeps the data alive and does not make it shared.
pub fn real_users(data: &Obj<'_>) -> PyResult<i64> {
    let users = data.i("users")?;
    let fake = data.b("use_fake_user").unwrap_or(false);
    Ok(users - i64::from(fake))
}

pub fn rad(v: f64) -> f64 {
    v.to_radians()
}

/// Refuses an operation whose guard no longer holds, before anything runs:
/// the scene revision moved on (expected_revision), or the objects it names
/// resolve to another number than expect_count. Jobs run one at a time on
/// the main thread, so nothing can change between this check and the call.
pub fn check_guard(py: Python<'_>, op: &bmcp_proto::Op, what: &str) -> Result<(), OpErr> {
    let Some(guard) = op.guard() else {
        return Ok(());
    };
    check_revision(guard.expected_revision, what)?;
    check_count(py, op)
}

/// expected_revision against the scene revision now.
pub fn check_revision(expected: Option<u64>, what: &str) -> Result<(), OpErr> {
    let current = crate::runtime::revision();
    if let Some(expected) = expected
        && expected != current
    {
        return Err(crate::error::coded(
            bmcp_proto::ErrorCode::RevisionConflict,
            format!(
                "revision conflict: expected {expected}, current {current}. The scene changed since {what} was planned: read it again (scene and file show the revision) and resubmit. Nothing was run."
            ),
        ));
    }
    Ok(())
}

/// expect_count against what the objects (or the target) of the call
/// resolve to now.
pub fn check_count(py: Python<'_>, op: &bmcp_proto::Op) -> Result<(), OpErr> {
    use bmcp_proto::{ErrorCode, Op};
    let Some(guard) = op.guard() else {
        return Ok(());
    };
    let Some(want) = guard.expect_count else {
        return Ok(());
    };
    // What the call names: a list of objects (names or globs), or one target.
    let single = |found: bool, label: &str| (usize::from(found), vec![label.to_string()]);
    let resolves = |t: &str| crate::lookup::target(py, t).is_ok();
    let (got, names) = match op {
        Op::Object(a) if !a.objects.is_empty() => {
            let n = crate::lookup::matching_names(py, &a.objects)?;
            (n.len(), n)
        }
        Op::Modifier(a) if !a.objects.is_empty() => names_of(py, &a.objects)?,
        Op::Material(a) if !a.objects.is_empty() => names_of(py, &a.objects)?,
        Op::MeshEdit(a) if !a.objects.is_empty() => names_of(py, &a.objects)?,
        Op::Uv(a) if !a.objects.is_empty() => names_of(py, &a.objects)?,
        Op::File(a) if !a.objects.is_empty() => names_of(py, &a.objects)?,
        Op::Stage(a) if !a.targets.is_empty() => names_of(py, &a.targets)?,
        Op::Set(a) => single(resolves(&a.target), &a.target),
        Op::Nodes(a) if a.target.is_some() => {
            let t = a.target.as_deref().unwrap_or_default();
            single(super::nodes::resolve(py, t, false, "").is_ok(), t)
        }
        Op::Animate(a) if a.target.is_some() => {
            let t = a.target.as_deref().unwrap_or_default();
            single(resolves(t), t)
        }
        Op::Bake(a) => single(crate::lookup::object(py, &a.object).is_ok(), &a.object),
        _ => {
            return Err(invalid(format!(
                "expect_count applies to calls that name objects or a target; '{}' here names none",
                op.name()
            )));
        }
    };
    if got != want {
        let shown: Vec<&str> = names.iter().take(20).map(String::as_str).collect();
        return Err(crate::error::coded(
            ErrorCode::CountMismatch,
            format!(
                "expect_count: expected {want}, the names resolve to {got}{}. Nothing was run.",
                if shown.is_empty() {
                    String::new()
                } else {
                    format!(
                        " ({}{})",
                        shown.join(", "),
                        if names.len() > shown.len() {
                            ", ..."
                        } else {
                            ""
                        }
                    )
                }
            ),
        ));
    }
    Ok(())
}

fn names_of(py: Python<'_>, patterns: &[String]) -> PyResult<(usize, Vec<String>)> {
    let names = crate::lookup::matching_names(py, patterns)?;
    Ok((names.len(), names))
}
