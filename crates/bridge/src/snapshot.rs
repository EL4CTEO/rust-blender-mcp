//! Cheap before/after picture of the scene, so every mutating call can tell
//! the model what actually changed without another round-trip.

use crate::px::{Obj, Px, bpy, foreach_get_bool, foreach_get_f32, foreach_get_i32, vec3};
use pyo3::prelude::*;
use std::collections::{BTreeSet, HashMap};

/// Up to this many objects everything is tracked: geometry counts, data,
/// parent, modifiers and materials need several Blender wrappers per object,
/// which costs about 3 us per object on each side of a call.
const FULL_DETAIL_LIMIT: usize = 2_000;
/// Up to this many only names, types, transforms and visibility are tracked,
/// all read in bulk; above it only names and types.
const TRANSFORM_LIMIT: usize = 20_000;
const MAX_LINES: usize = 40;

const ID_KINDS: &[(&str, &str)] = &[
    ("materials", "material"),
    ("images", "image"),
    ("node_groups", "node group"),
    ("collections", "collection"),
    ("actions", "action"),
    ("worlds", "world"),
    ("scenes", "scene"),
];

#[derive(Clone, PartialEq, Default)]
pub struct ObjSnap {
    pub name: String,
    pub kind: String,
    pub data: String,
    pub parent: String,
    pub loc: [f32; 3],
    pub rot: [f32; 3],
    pub scale: [f32; 3],
    pub dims: [f32; 3],
    pub geo: Option<(usize, usize)>,
    pub mods: Vec<String>,
    pub mats: Vec<String>,
    pub hidden: bool,
}

impl ObjSnap {
    pub fn brief(&self) -> String {
        let geo = self
            .geo
            .map(|(v, f)| format!(" {v}v {f}f"))
            .unwrap_or_default();
        format!("{} [{}{}] at {}", self.name, self.kind, geo, vec3(self.loc))
    }
}

pub struct Snap {
    pub objs: HashMap<i32, ObjSnap>,
    pub ids: Vec<BTreeSet<String>>,
    pub active: String,
    pub mode: String,
    pub frame: i64,
    pub level: Detail,
}

/// How much of each object a snapshot holds.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Detail {
    Full,
    Transforms,
    Names,
}

fn triple(buf: &[f32], i: usize) -> [f32; 3] {
    [buf[i * 3], buf[i * 3 + 1], buf[i * 3 + 2]]
}

fn names(coll: &Obj<'_>) -> PyResult<Vec<String>> {
    coll.each()?.iter().map(|o| o.string("name")).collect()
}

pub fn take(py: Python<'_>) -> PyResult<Snap> {
    let bpy = bpy(py)?;
    let data = bpy.g("data")?;
    let coll = data.g("objects")?;
    let n = coll.len()?;
    let level = if n <= FULL_DETAIL_LIMIT {
        Detail::Full
    } else if n <= TRANSFORM_LIMIT {
        Detail::Transforms
    } else {
        Detail::Names
    };
    let uids = foreach_get_i32(&coll, "session_uid", n)?;
    let mut objs = HashMap::with_capacity(n);
    if level != Detail::Names {
        let loc = foreach_get_f32(&coll, "location", n * 3)?;
        let rot = foreach_get_f32(&coll, "rotation_euler", n * 3)?;
        let scale = foreach_get_f32(&coll, "scale", n * 3)?;
        let dims = foreach_get_f32(&coll, "dimensions", n * 3)?;
        let hidden = foreach_get_bool(&coll, "hide_viewport", n)?;
        for (i, o) in coll.each()?.iter().enumerate() {
            let kind = o.string("type")?;
            if level == Detail::Transforms {
                objs.insert(
                    uids[i],
                    ObjSnap {
                        name: o.string("name")?,
                        kind,
                        loc: triple(&loc, i),
                        rot: triple(&rot, i),
                        scale: triple(&scale, i),
                        dims: triple(&dims, i),
                        hidden: hidden[i] != 0,
                        ..Default::default()
                    },
                );
                continue;
            }
            let data = o.opt("data")?;
            let geo = match (&data, kind.as_str()) {
                (Some(d), "MESH") => Some((d.g("vertices")?.len()?, d.g("polygons")?.len()?)),
                _ => None,
            };
            let mods = o.g("modifiers")?;
            let slots = o.g("material_slots")?;
            objs.insert(
                uids[i],
                ObjSnap {
                    name: o.string("name")?,
                    kind,
                    data: data
                        .map(|d| d.string("name"))
                        .transpose()?
                        .unwrap_or_default(),
                    parent: o
                        .opt("parent")?
                        .map(|p| p.string("name"))
                        .transpose()?
                        .unwrap_or_default(),
                    loc: triple(&loc, i),
                    rot: triple(&rot, i),
                    scale: triple(&scale, i),
                    dims: triple(&dims, i),
                    geo,
                    mods: if mods.len()? > 0 {
                        names(&mods)?
                    } else {
                        Vec::new()
                    },
                    mats: if slots.len()? > 0 {
                        names(&slots)?
                    } else {
                        Vec::new()
                    },
                    hidden: hidden[i] != 0,
                },
            );
        }
    } else {
        for (i, o) in coll.each()?.iter().enumerate() {
            objs.insert(
                uids[i],
                ObjSnap {
                    name: o.string("name")?,
                    kind: o.string("type")?,
                    ..Default::default()
                },
            );
        }
    }
    let mut ids = Vec::with_capacity(ID_KINDS.len());
    for (attr, _) in ID_KINDS {
        ids.push(names(&data.g(attr)?)?.into_iter().collect());
    }
    let context = bpy.g("context")?;
    let active = match context
        .getattr("view_layer")
        .and_then(|v| v.path("objects.active"))
    {
        Ok(a) if !a.is_none() => a.string("name")?,
        _ => String::new(),
    };
    Ok(Snap {
        objs,
        ids,
        active,
        mode: context.string("mode").unwrap_or_default(),
        frame: context
            .path("scene.frame_current")
            .and_then(|f| f.extract())
            .unwrap_or(0),
        level,
    })
}

fn far(a: [f32; 3], b: [f32; 3]) -> bool {
    a.iter()
        .zip(b)
        .any(|(x, y)| (x - y).abs() > 1e-4 * (1.0 + x.abs().max(y.abs())))
}

fn list_delta(what: &str, old: &[String], new: &[String], out: &mut Vec<String>) {
    for n in new.iter().filter(|n| !old.contains(n)) {
        out.push(format!("+{what} {n}"));
    }
    for o in old.iter().filter(|o| !new.contains(o)) {
        out.push(format!("-{what} {o}"));
    }
    if out.is_empty() && old != new {
        out.push(format!("{what}s reordered"));
    }
}

/// Human-readable difference, or None when nothing tracked changed.
pub fn diff(a: &Snap, b: &Snap) -> Option<String> {
    let mut lines = Vec::new();
    let mut added: Vec<&ObjSnap> = b
        .objs
        .iter()
        .filter(|(k, _)| !a.objs.contains_key(k))
        .map(|(_, v)| v)
        .collect();
    let mut removed: Vec<&ObjSnap> = a
        .objs
        .iter()
        .filter(|(k, _)| !b.objs.contains_key(k))
        .map(|(_, v)| v)
        .collect();
    added.sort_by(|x, y| x.name.cmp(&y.name));
    removed.sort_by(|x, y| x.name.cmp(&y.name));
    for o in &added {
        lines.push(format!("+ {}", o.brief()));
    }
    for o in &removed {
        lines.push(format!("- {} [{}]", o.name, o.kind));
    }
    let mut changed: Vec<(&ObjSnap, &ObjSnap)> = a
        .objs
        .iter()
        .filter_map(|(k, old)| {
            b.objs
                .get(k)
                .filter(|new| *new != old)
                .map(|new| (old, new))
        })
        .collect();
    changed.sort_by(|x, y| x.1.name.cmp(&y.1.name));
    for (old, new) in changed {
        let mut d = Vec::new();
        if old.name != new.name {
            d.push(format!("renamed from {}", old.name));
        }
        if far(old.loc, new.loc) {
            d.push(format!("location {} -> {}", vec3(old.loc), vec3(new.loc)));
        }
        if far(old.rot, new.rot) {
            d.push(format!("rotation {} -> {}", vec3(old.rot), vec3(new.rot)));
        }
        if far(old.scale, new.scale) {
            d.push(format!("scale {} -> {}", vec3(old.scale), vec3(new.scale)));
        }
        if old.geo != new.geo {
            let f = |g: Option<(usize, usize)>| {
                g.map(|(v, f)| format!("{v}v {f}f"))
                    .unwrap_or_else(|| "none".into())
            };
            d.push(format!("geometry {} -> {}", f(old.geo), f(new.geo)));
        } else if far(old.dims, new.dims) && !far(old.scale, new.scale) {
            d.push(format!(
                "dimensions {} -> {}",
                vec3(old.dims),
                vec3(new.dims)
            ));
        }
        if old.data != new.data {
            d.push(format!("data {} -> {}", old.data, new.data));
        }
        if old.parent != new.parent {
            let p = |s: &str| {
                if s.is_empty() {
                    "none".to_string()
                } else {
                    s.to_string()
                }
            };
            d.push(format!("parent {} -> {}", p(&old.parent), p(&new.parent)));
        }
        let mut sub = Vec::new();
        list_delta("modifier", &old.mods, &new.mods, &mut sub);
        d.append(&mut sub);
        list_delta("material", &old.mats, &new.mats, &mut sub);
        d.append(&mut sub);
        if old.hidden != new.hidden {
            d.push(if new.hidden {
                "hidden".into()
            } else {
                "shown".into()
            });
        }
        if !d.is_empty() {
            lines.push(format!("~ {}: {}", new.name, d.join("; ")));
        }
    }
    for (i, (_, label)) in ID_KINDS.iter().enumerate() {
        for n in b.ids[i].difference(&a.ids[i]) {
            lines.push(format!("+ {label} {n}"));
        }
        for n in a.ids[i].difference(&b.ids[i]) {
            lines.push(format!("- {label} {n}"));
        }
    }
    if a.active != b.active {
        lines.push(format!(
            "active object: {}",
            if b.active.is_empty() {
                "none"
            } else {
                &b.active
            }
        ));
    }
    if a.mode != b.mode {
        lines.push(format!("mode: {} -> {}", a.mode, b.mode));
    }
    if a.frame != b.frame {
        lines.push(format!("frame: {} -> {}", a.frame, b.frame));
    }
    if lines.is_empty() {
        return None;
    }
    match b.level {
        Detail::Full => {}
        Detail::Transforms => lines.push(format!(
            "(over {FULL_DETAIL_LIMIT} objects: geometry, data, parents, modifiers and materials are not tracked)"
        )),
        Detail::Names => lines.push(format!(
            "(over {TRANSFORM_LIMIT} objects: only additions, removals and renames are tracked)"
        )),
    }
    if lines.len() > MAX_LINES {
        let extra = lines.len() - MAX_LINES;
        lines.truncate(MAX_LINES);
        lines.push(format!("... and {extra} more changes"));
    }
    Some(lines.join("\n"))
}

/// True when the only tracked difference between two snapshots is the removal
/// of Blender's transient `Render Result` image datablock.
pub fn is_render_result_only(a: &Snap, b: &Snap) -> bool {
    diff(a, b).as_deref() == Some("- image Render Result")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_snap() -> Snap {
        Snap {
            objs: HashMap::new(),
            ids: vec![BTreeSet::new(); ID_KINDS.len()],
            active: String::new(),
            mode: "OBJECT".into(),
            frame: 1,
            level: Detail::Full,
        }
    }

    fn images_idx() -> usize {
        ID_KINDS
            .iter()
            .position(|(attr, _)| *attr == "images")
            .unwrap()
    }

    #[test]
    fn render_result_only_removal_is_detected() {
        let mut before = empty_snap();
        before.ids[images_idx()].insert("Render Result".into());
        let after = empty_snap();
        assert!(is_render_result_only(&before, &after));
    }

    #[test]
    fn render_result_removal_with_object_change_is_not_render_result_only() {
        let mut before = empty_snap();
        before.ids[images_idx()].insert("Render Result".into());
        before.objs.insert(
            1,
            ObjSnap {
                name: "Kolo_L".into(),
                kind: "MESH".into(),
                loc: [0.85, 0.0, 0.5],
                ..Default::default()
            },
        );
        let mut after = empty_snap();
        after.objs.insert(
            1,
            ObjSnap {
                name: "Kolo_L".into(),
                kind: "MESH".into(),
                loc: [0.62, 0.0, 0.5],
                ..Default::default()
            },
        );
        assert!(!is_render_result_only(&before, &after));
    }

    #[test]
    fn other_image_or_no_change_or_addition_is_not_render_result_only() {
        let empty = empty_snap();
        assert!(!is_render_result_only(&empty, &empty));

        let mut with_tex = empty_snap();
        with_tex.ids[images_idx()].insert("Albedo.png".into());
        assert!(!is_render_result_only(&with_tex, &empty));

        let mut with_rr = empty_snap();
        with_rr.ids[images_idx()].insert("Render Result".into());
        assert!(!is_render_result_only(&empty, &with_rr));
    }
}
