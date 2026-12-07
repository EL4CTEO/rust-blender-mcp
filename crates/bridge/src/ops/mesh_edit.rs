//! Mesh processing in one call: cleanup, reduction, shading, hulls and
//! booleans. Topology edits go through bmesh, heavier ones through a
//! temporary modifier.

use crate::error::{OpErr, OpResult, describe, invalid};
use crate::ops::io::call_op;
use crate::ops::modifier::apply_one;
use crate::ops::scene::mesh_counts;
use crate::ops::util::{object_mode, rad, remove_orphans, select_only, update};
use crate::px::{Obj, Px, bpy, foreach_set_bool};
use crate::rna::assign;
use crate::{kwargs, lookup};
use bmcp_proto::{MeshEditArgs, MeshEditOp, Reply};
use pyo3::prelude::*;
use pyo3::types::PyDict;
use serde_json::{Value, json};
use std::ffi::CStr;

struct Bm<'py> {
    bm: Obj<'py>,
    ops: Obj<'py>,
}

impl<'py> Bm<'py> {
    fn py(&self) -> Python<'py> {
        self.bm.py()
    }

    /// A Python expression over the bmesh (named bm): element filters that
    /// would otherwise cost one call per element.
    fn eval(&self, expr: &CStr) -> PyResult<Obj<'py>> {
        // As globals, so lambdas and nested scopes can see it too.
        let scope = PyDict::new(self.py());
        scope.set_item("bm", &self.bm)?;
        self.py().eval(expr, Some(&scope), None)
    }

    fn op(&self, name: &str, kw: &Bound<'py, PyDict>) -> Result<Obj<'py>, OpErr> {
        self.ops
            .getattr(name)?
            .call((&self.bm,), Some(kw))
            .map_err(|e| {
                invalid(format!(
                    "bmesh.ops.{name} failed: {}",
                    describe(self.py(), &e)
                ))
            })
    }
}

fn with_bmesh<'py>(
    py: Python<'py>,
    mesh: &Obj<'py>,
    f: impl FnOnce(&Bm<'py>) -> Result<(), OpErr>,
) -> Result<(), OpErr> {
    let bmesh = py.import("bmesh")?;
    let bm = bmesh.getattr("new")?.call0()?;
    bm.call_method1("from_mesh", (mesh,))?;
    let handle = Bm {
        bm: bm.clone(),
        ops: bmesh.getattr("ops")?,
    };
    let result = f(&handle);
    if result.is_ok() {
        bm.call_method1("to_mesh", (mesh,))?;
    }
    bm.call_method0("free")?;
    result?;
    mesh.call_method0("update")?;
    Ok(())
}

/// Adds a modifier at the top of the stack and applies it.
fn through_modifier(
    py: Python<'_>,
    o: &Obj<'_>,
    kind: &str,
    props: &[(&str, Value)],
) -> Result<(), OpErr> {
    const NAME: &str = "_bmcp_edit";
    let mods = o.g("modifiers")?;
    let m = mods.call_method1("new", (NAME, kind))?;
    for (k, v) in props {
        assign(py, &m, k, v)?;
    }
    let last = mods.len()? - 1;
    if last > 0 {
        mods.call_method1("move", (last, 0))?;
    }
    apply_one(py, o, NAME)?;
    let left = mods.call_method1("get", (NAME,))?;
    if !left.is_none() {
        mods.call_method1("remove", (left,))?;
        return Err(invalid(format!(
            "the {kind} modifier could not be applied to '{}' (is the mesh empty?)",
            o.string("name")?
        )));
    }
    Ok(())
}

fn shade(mesh: &Obj<'_>, smooth: bool) -> PyResult<()> {
    let polys = mesh.g("polygons")?;
    foreach_set_bool(&polys, "use_smooth", &vec![smooth as u8; polys.len()?])?;
    mesh.call_method0("update")?;
    Ok(())
}

fn direction(mode: Option<&str>) -> Result<&'static str, OpErr> {
    Ok(match mode.unwrap_or("POSITIVE_X").to_uppercase().as_str() {
        "POSITIVE_X" | "+X" | "X" => "X",
        "NEGATIVE_X" | "-X" => "-X",
        "POSITIVE_Y" | "+Y" | "Y" => "Y",
        "NEGATIVE_Y" | "-Y" => "-Y",
        "POSITIVE_Z" | "+Z" | "Z" => "Z",
        "NEGATIVE_Z" | "-Z" => "-Z",
        other => {
            return Err(invalid(format!(
                "unknown symmetrize mode '{other}' (POSITIVE_X, NEGATIVE_X, POSITIVE_Y, NEGATIVE_Y, POSITIVE_Z, NEGATIVE_Z)"
            )));
        }
    })
}

fn one(
    py: Python<'_>,
    a: &MeshEditArgs,
    o: &Obj<'_>,
    cutter: Option<&Obj<'_>>,
) -> Result<(), OpErr> {
    let mesh = o.g("data")?;
    let (_, _, tris) = mesh_counts(&mesh)?;
    match a.op {
        MeshEditOp::Merge => with_bmesh(py, &mesh, |b| {
            let kw = kwargs!(py, "verts" => b.eval(c"list(bm.verts)")?, "dist" => a.distance.unwrap_or(1e-4));
            b.op("remove_doubles", &kw).map(|_| ())
        }),
        MeshEditOp::Normals => with_bmesh(py, &mesh, |b| {
            b.op(
                "recalc_face_normals",
                &kwargs!(py, "faces" => b.eval(c"list(bm.faces)")?),
            )
            .map(|_| ())
        }),
        MeshEditOp::Flip => with_bmesh(py, &mesh, |b| {
            b.op(
                "reverse_faces",
                &kwargs!(py, "faces" => b.eval(c"list(bm.faces)")?),
            )
            .map(|_| ())
        }),
        MeshEditOp::Triangulate => with_bmesh(py, &mesh, |b| {
            b.op(
                "triangulate",
                &kwargs!(py, "faces" => b.eval(c"list(bm.faces)")?),
            )
            .map(|_| ())
        }),
        MeshEditOp::Quads => with_bmesh(py, &mesh, |b| {
            let limit = rad(a.angle.unwrap_or(40.0));
            let kw = kwargs!(py,
                "faces" => b.eval(c"list(bm.faces)")?,
                "angle_face_threshold" => limit,
                "angle_shape_threshold" => limit);
            b.op("join_triangles", &kw).map(|_| ())
        }),
        MeshEditOp::FillHoles => with_bmesh(py, &mesh, |b| {
            let kw = kwargs!(py, "edges" => b.eval(c"list(bm.edges)")?, "sides" => 0);
            b.op("holes_fill", &kw)?;
            b.op(
                "recalc_face_normals",
                &kwargs!(py, "faces" => b.eval(c"list(bm.faces)")?),
            )
            .map(|_| ())
        }),
        MeshEditOp::DeleteLoose => with_bmesh(py, &mesh, |b| {
            let edges = b.eval(c"[e for e in bm.edges if not e.link_faces]")?;
            b.op(
                "delete",
                &kwargs!(py, "geom" => edges, "context" => "EDGES"),
            )?;
            let verts = b.eval(c"[v for v in bm.verts if not v.link_edges]")?;
            b.op(
                "delete",
                &kwargs!(py, "geom" => verts, "context" => "VERTS"),
            )
            .map(|_| ())
        }),
        MeshEditOp::Degenerate => with_bmesh(py, &mesh, |b| {
            let kw = kwargs!(py, "edges" => b.eval(c"list(bm.edges)")?, "dist" => a.distance.unwrap_or(1e-4));
            b.op("dissolve_degenerate", &kw).map(|_| ())
        }),
        MeshEditOp::Dissolve => with_bmesh(py, &mesh, |b| {
            let kw = kwargs!(py,
                "angle_limit" => rad(a.angle.unwrap_or(5.0)),
                "verts" => b.eval(c"list(bm.verts)")?,
                "edges" => b.eval(c"list(bm.edges)")?);
            b.op("dissolve_limit", &kw).map(|_| ())
        }),
        MeshEditOp::ConvexHull => with_bmesh(py, &mesh, |b| {
            // Keep only the points, then wrap them.
            b.eval(c"(lambda cos: (bm.clear(), [bm.verts.new(c) for c in cos]))([v.co.copy() for v in bm.verts])")?;
            b.op(
                "convex_hull",
                &kwargs!(py, "input" => b.eval(c"list(bm.verts)")?),
            )?;
            let inside = b.eval(c"[v for v in bm.verts if not v.link_faces]")?;
            b.op(
                "delete",
                &kwargs!(py, "geom" => inside, "context" => "VERTS"),
            )?;
            b.op(
                "recalc_face_normals",
                &kwargs!(py, "faces" => b.eval(c"list(bm.faces)")?),
            )
            .map(|_| ())
        }),
        MeshEditOp::Symmetrize => {
            let dir = direction(a.mode.as_deref())?;
            with_bmesh(py, &mesh, |b| {
                let kw = kwargs!(py,
                    "input" => b.eval(c"list(bm.verts) + list(bm.edges) + list(bm.faces)")?,
                    "direction" => dir,
                    "dist" => a.distance.unwrap_or(1e-4));
                b.op("symmetrize", &kw).map(|_| ())
            })
        }
        MeshEditOp::ShadeSmooth => Ok(shade(&mesh, true)?),
        MeshEditOp::ShadeFlat => Ok(shade(&mesh, false)?),
        MeshEditOp::ShadeAuto => {
            shade(&mesh, true)?;
            mesh.call_method(
                "set_sharp_from_angle",
                (),
                Some(&kwargs!(py, "angle" => rad(a.angle.unwrap_or(30.0)))),
            )
            .map_err(|e| {
                invalid(format!(
                    "auto smooth is not available: {}",
                    describe(py, &e)
                ))
            })?;
            Ok(())
        }
        MeshEditOp::Decimate => {
            if let Some(angle) = a.angle {
                return through_modifier(
                    py,
                    o,
                    "DECIMATE",
                    &[
                        ("decimate_type", json!("DISSOLVE")),
                        ("angle_limit", json!(rad(angle))),
                    ],
                );
            }
            let ratio = match (a.ratio, a.target_tris) {
                (Some(r), _) => r,
                (None, Some(t)) if tris > 0 => t as f64 / tris as f64,
                _ => return Err(invalid("decimate needs ratio, target_tris or angle")),
            };
            if ratio >= 1.0 {
                return Ok(());
            }
            through_modifier(py, o, "DECIMATE", &[("ratio", json!(ratio.max(0.0)))])
        }
        MeshEditOp::Subdivide => {
            let levels = a.levels.unwrap_or(1).clamp(1, 6);
            let simple = a
                .mode
                .as_deref()
                .is_some_and(|m| m.eq_ignore_ascii_case("simple"));
            through_modifier(
                py,
                o,
                "SUBSURF",
                &[
                    ("levels", json!(levels)),
                    (
                        "subdivision_type",
                        json!(if simple { "SIMPLE" } else { "CATMULL_CLARK" }),
                    ),
                ],
            )
        }
        MeshEditOp::Remesh => {
            let size = match a.voxel_size {
                Some(s) if s > 0.0 => s,
                Some(_) => return Err(invalid("voxel_size must be positive")),
                None => {
                    let d: Vec<f64> = o.g("dimensions")?.extract()?;
                    (d.iter().cloned().fold(0.0, f64::max) / 64.0).max(1e-4)
                }
            };
            through_modifier(
                py,
                o,
                "REMESH",
                &[("mode", json!("VOXEL")), ("voxel_size", json!(size))],
            )
        }
        MeshEditOp::Boolean => {
            let cutter =
                cutter.ok_or_else(|| invalid("boolean needs other: the object to combine with"))?;
            let operation = match a
                .mode
                .as_deref()
                .unwrap_or("difference")
                .to_uppercase()
                .as_str()
            {
                "UNION" => "UNION",
                "DIFFERENCE" | "SUBTRACT" => "DIFFERENCE",
                "INTERSECT" | "INTERSECTION" => "INTERSECT",
                other => {
                    return Err(invalid(format!(
                        "unknown boolean mode '{other}' (union, difference, intersect)"
                    )));
                }
            };
            through_modifier(
                py,
                o,
                "BOOLEAN",
                &[
                    ("operation", json!(operation)),
                    ("object", json!(cutter.string("name")?)),
                    ("solver", json!("EXACT")),
                ],
            )
        }
        MeshEditOp::SeparateLoose | MeshEditOp::SeparateMaterial => {
            let mode = if a.op == MeshEditOp::SeparateLoose {
                "LOOSE"
            } else {
                "MATERIAL"
            };
            let sel = select_only(py, std::slice::from_ref(o))?;
            let res = (|| -> Result<(), OpErr> {
                call_op(py, "object.mode_set", &kwargs!(py, "mode" => "EDIT"))?;
                let sep = call_op(py, "mesh.separate", &kwargs!(py, "type" => mode));
                let _ = call_op(py, "object.mode_set", &kwargs!(py, "mode" => "OBJECT"));
                sep
            })();
            sel.restore();
            res
        }
    }
}

pub fn run(py: Python<'_>, a: &MeshEditArgs) -> OpResult {
    object_mode(py)?;
    let objs = lookup::meshes(py, &a.objects)?;
    let cutter = match (&a.other, a.op) {
        (Some(name), MeshEditOp::Boolean) => Some(lookup::object(py, name)?),
        _ => None,
    };
    if let Some(c) = &cutter {
        let cname = c.string("name")?;
        if objs
            .iter()
            .any(|o| o.string("name").is_ok_and(|n| n == cname))
        {
            return Err(invalid(format!("'{cname}' cannot be combined with itself")));
        }
    }
    update(py);
    let mut lines = Vec::new();
    for o in &objs {
        let mesh = o.g("data")?;
        let before = mesh_counts(&mesh)?;
        one(py, a, o, cutter.as_ref())?;
        let mesh = o.g("data")?;
        let after = mesh_counts(&mesh)?;
        lines.push(if before == after {
            format!(
                "{}: {}v {}f {}t{}",
                o.string("name")?,
                after.0,
                after.1,
                after.2,
                if matches!(
                    a.op,
                    MeshEditOp::ShadeSmooth
                        | MeshEditOp::ShadeFlat
                        | MeshEditOp::ShadeAuto
                        | MeshEditOp::Normals
                        | MeshEditOp::Flip
                ) {
                    ""
                } else {
                    " (counts unchanged)"
                }
            )
        } else {
            format!(
                "{}: {}v {}f {}t -> {}v {}f {}t",
                o.string("name")?,
                before.0,
                before.1,
                before.2,
                after.0,
                after.1,
                after.2
            )
        });
    }
    if let Some(c) = cutter
        && !a.keep_other
    {
        let name = c.string("name")?;
        let data = c.opt("data")?;
        bpy(py)?.path("data.objects")?.call_method(
            "remove",
            (&c,),
            Some(&kwargs!(py, "do_unlink" => true)),
        )?;
        remove_orphans(py, data.into_iter().collect());
        lines.push(format!("Removed the cutter {name}."));
    }
    update(py);
    Ok(Reply::text(format!("{:?}:\n{}", a.op, lines.join("\n"))))
}
