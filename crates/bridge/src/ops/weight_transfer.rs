//! object action=transfer_weights: gives garments the bone weights of the
//! nearest body surface, smoothed over the garment.

use crate::error::{OpErr, OpResult, invalid};
use crate::lookup;
use crate::ops::inventory::check_cancel;
use crate::ops::object::{Shared, guard_shared, with_notes};
use crate::ops::util::update;
use crate::px::Obj;
use bmcp_proto::{ObjectArgs, Reply};
use pyo3::prelude::*;
use pyo3::types::{PyCFunction, PyDict, PyList};
use serde_json::{Value, json};
use std::ffi::CStr;

/// plan() checks everything and computes the weights without a change to the
/// scene, write() stores them. stop() raises once the call was cancelled.
const TRANSFER: &CStr = cr#"
import bmesh, bpy, json
import numpy as np

class Refused(Exception):
    pass

# The bones cannot move the geometry these make as the weights say.
MULTIPLY = {'ARRAY', 'MIRROR', 'REMESH', 'SCREW', 'SKIN'}

def rigs(o):
    found = [m.object for m in o.modifiers if m.type == 'ARMATURE']
    if o.parent_type == 'ARMATURE':
        found.append(o.parent)
    return list(dict.fromkeys(r for r in found if r and r.type == 'ARMATURE'))

def points(o):
    """The vertices in world space, without modifiers."""
    if o.type != 'MESH' or not o.data.vertices:
        raise Refused(f"'{o.name}' is not a mesh with vertices")
    keys = o.data.shape_keys
    for k in keys.key_blocks[1:] if keys else ():
        if k.value and not k.mute:
            raise Refused(f"'{o.name}' shows shape key '{k.name}', but weights are copied between the basis shapes: set it to 0 or mute it")
    for m in o.modifiers:
        if m.type in MULTIPLY and (m.show_viewport or m.show_render):
            raise Refused(f"modifier '{m.name}' of '{o.name}' makes geometry that the weights of this mesh do not fit: apply or remove it first")
    m = np.array(o.matrix_world, float)
    size = np.linalg.svd(m[:3, :3], compute_uv=False) if np.isfinite(m).all() else [0]
    if size[-1] <= 1e-7 * size[0]:
        raise Refused(f"the scale of '{o.name}' is zero or no number")
    co = np.empty(len(o.data.vertices) * 3, np.float32)
    o.data.vertices.foreach_get('co', co)
    if not np.isfinite(co).all():
        raise Refused(f"'{o.name}' has coordinates that are no numbers")
    return co.reshape(-1, 3) @ m[:3, :3].T + m[:3, 3]

def weights(o, column, stop):
    """One row per vertex, one column per group in {group index: column}."""
    W = np.zeros((len(o.data.vertices), len(column)))
    for i, v in enumerate(o.data.vertices):
        if i % 4096 == 0:
            stop()
        for g in v.groups:
            if g.group in column:
                W[i, column[g.group]] = g.weight
    return W

def places(P):
    """For each vertex one that stands for all at its place, so that UV seams
    and touching shells do not tear."""
    to = np.arange(len(P))
    bm = bmesh.new()
    try:
        for p in P.tolist():
            bm.verts.new(p)
        bm.verts.index_update()
        near = 1e-5 * float(np.linalg.norm(np.ptp(P, axis=0)))
        for a, b in bmesh.ops.find_doubles(bm, verts=bm.verts[:], dist=near)['targetmap'].items():
            to[a.index] = b.index
    finally:
        bm.free()
    return to

def smooth(o, P, W, steps, stop):
    """Moves each vertex halfway to the mean of its neighbours, `steps` times."""
    to, E = places(P), np.empty(len(o.data.edges) * 2, np.int32)
    o.data.edges.foreach_get('vertices', E)
    E = np.unique(np.sort(to[E.reshape(-1, 2)], axis=1), axis=0)
    E = E[E[:, 0] != E[:, 1]]
    a, b = np.r_[E[:, 0], E[:, 1]], np.r_[E[:, 1], E[:, 0]]
    count = np.bincount(a, minlength=len(P))
    for _ in range(steps):
        for k in np.flatnonzero(W.any(0)):
            stop()
            w = W[:, k]
            W[:, k] = np.where(count, (w + np.bincount(a, w[b], len(P)) / np.maximum(count, 1)) / 2, w)
    return W[to]

def limited(W, limit):
    """The `limit` largest weights of each row that matter, with sum 1."""
    order = np.argsort(-W, axis=1, kind='stable')
    keep = np.zeros(W.shape, bool)
    np.put_along_axis(keep, order[:, :limit], True, 1)
    keep &= W >= 0.001
    np.put_along_axis(keep, order[:, :1], True, 1)
    W = np.where(keep, W, 0)
    return W / W.sum(1, keepdims=True)

def plan(body, garments, limit, steps, overwrite, own_mesh, stop):
    from mathutils.bvhtree import BVHTree
    if bpy.context.mode != 'OBJECT':
        raise Refused(f"Blender is in {bpy.context.mode} mode: transfer_weights needs Object Mode")
    if body in garments:
        raise Refused(f"'{body.name}' is the body: it cannot be a garment too")
    B, found = points(body), rigs(body)
    if len(found) != 1:
        raise Refused(f"'{body.name}' needs one armature, it has {', '.join(r.name for r in found) or 'none'}")
    rig = found[0]
    bones = {b.name for b in rig.data.bones if b.use_deform}
    if rig.data.pose_position == 'POSE':
        for b in rig.pose.bones:
            off = np.abs(np.array(b.matrix_channel) - np.eye(4)).max()
            if b.name in bones and off > 1e-4 * max(1, b.bone.length):
                raise Refused(f"'{rig.name}' is posed (bone '{b.name}'), but meshes are compared at rest: clear the pose or set pose_position of the armature data to REST")
    groups = [g for g in body.vertex_groups if g.name in bones]
    WB = weights(body, {g.index: k for k, g in enumerate(groups)}, stop)
    total = WB.sum(1)
    body.data.calc_loop_triangles()
    T = np.empty(len(body.data.loop_triangles) * 3, np.int32)
    body.data.loop_triangles.foreach_get('vertices', T)
    T = T.reshape(-1, 3)
    T = T[(total[T] > 1e-6).all(1)]
    if not len(T):
        raise Refused(f"no face of '{body.name}' has weights of deform bones of '{rig.name}'")
    WB /= np.maximum(total, 1e-6)[:, None]
    if not own_mesh and len({body.data, *(o.data for o in garments)}) <= len(garments):
        raise Refused("some of these objects or the body share one mesh: use shared_policy=make_single_user to give each its own mesh")
    reach = 0.05 * np.linalg.norm(np.ptp(B[T].reshape(-1, 3), axis=0))
    tree = BVHTree.FromPolygons(B.tolist(), T.tolist(), all_triangles=True)
    todo, rows, lines = [], [], []
    for o in garments:
        if any(i.library or i.override_library for i in (o, o.data) if i):
            raise Refused(f"'{o.name}' is linked from another file: make it local first")
        P, mine = points(o), rigs(o)
        if mine and mine != [rig]:
            raise Refused(f"'{o.name}' follows {', '.join(r.name for r in mine)}, but the body follows {rig.name}")
        ours = [g for g in o.vertex_groups if g.name in bones]
        old = weights(o, {g.index: k for k, g in enumerate(ours)}, stop) > 0
        for g, used in zip(ours, old.any(0)):
            if used and g.lock_weight:
                raise Refused(f"'{o.name}' has weights in the locked vertex group '{g.name}': unlock it to replace them")
        replaced = int(old.any(1).sum())
        if replaced and not overwrite:
            raise Refused(f"'{o.name}' already has bone weights on {replaced} vertices: options.overwrite=true replaces them")
        at, gap, face = np.empty(P.shape), np.empty(len(P)), np.empty(len(P), int)
        for i, p in enumerate(P.tolist()):
            if i % 4096 == 0:
                stop()
            at[i], _, face[i], gap[i] = tree.find_nearest(p)
        if gap.min() > reach:
            raise Refused(f"'{o.name}' is not on '{body.name}': its closest vertex is {gap.min():.3g} m away")
        # The place in the triangle; any corner does in one without area.
        corner = T[face]
        a, u, v = B[corner[:, 0]], B[corner[:, 1]] - B[corner[:, 0]], B[corner[:, 2]] - B[corner[:, 0]]
        uu, uv, vv, pu, pv = ((x * y).sum(1) for x, y in ((u, u), (u, v), (v, v), (at - a, u), (at - a, v)))
        area = uu * vv - uv * uv
        flat = area <= 0
        s, t = (np.where(flat, 0, x / np.where(flat, 1, area)) for x in (vv * pu - uv * pv, uu * pv - uv * pu))
        share = np.clip(np.stack([1 - s - t, s, t], 1), 0, 1)
        share /= share.sum(1, keepdims=True)
        W = sum(WB[corner[:, j]] * share[:, j, None] for j in range(3))
        W = limited(smooth(o, P, W, steps, stop) if steps else W, limit)
        most = (W > 0).sum(1)
        if not np.isfinite(W).all() or W.min() < 0 or abs(W.sum(1) - 1).max() > 1e-5 or most.min() < 1 or most.max() > limit:
            raise Refused(f"the weights computed for '{o.name}' are not valid, nothing was written")
        todo.append((o, W))
        rows.append(row := {'object': o.name, 'vertices': len(P), 'bones': int(W.any(0).sum()), 'most_influences': int(most.max()),
               'closest_m': round(float(gap.min()), 5), 'furthest_m': round(float(gap.max()), 5), 'replaced_vertices': replaced,
               'modifier_added': not mine, 'modifiers_not_read': [m.name for m in o.modifiers if m.type != 'ARMATURE']})
        lines.append(f"{o.name}: {len(P)} vertices, {row['bones']} bones of '{rig.name}', {row['closest_m']} to {row['furthest_m']} m from '{body.name}'"
                     + f', old bone weights of {replaced} vertices replaced' * bool(replaced) + ', added an Armature modifier' * (not mine)
                     + ', read without modifiers ' * bool(row['modifiers_not_read']) + ', '.join(row['modifiers_not_read']))
    stop()
    bare = int((total <= 1e-6).sum())
    if bare:
        lines.append(f"{body.name}: the faces at {bare} vertices without bone weight were left out")
    report = {'body': body.name, 'armature': rig.name, 'max_influences': limit, 'smooth_steps': steps,
              'body_vertices_without_weight': bare, 'garments': rows}
    return (rig, [g.name for g in groups], bones, todo), '\n  '.join(lines), json.dumps(report)

def write(plan, stop):
    rig, names, bones, todo = plan
    for o, W in todo:
        for g in o.vertex_groups:
            if g.name in bones:
                g.remove(list(range(len(W))))
        for k in np.flatnonzero(W.any(0)):
            stop()
            g = o.vertex_groups.get(names[k]) or o.vertex_groups.new(name=names[k])
            for i in np.flatnonzero(W[:, k]).tolist():
                g.add((i,), W[i, k], 'REPLACE')
        if not rigs(o):
            o.modifiers.new('Armature', 'ARMATURE').object = rig
"#;

pub(super) fn run(
    py: Python<'_>,
    a: &ObjectArgs,
    garments: &[Obj<'_>],
    shared: Shared,
) -> OpResult {
    let (mut limit, mut steps, mut overwrite) = (4, 10, false);
    for (key, v) in &a.options {
        let whole = |min: u64, max: u64| {
            let n = v.as_u64().filter(|n| (min..=max).contains(n));
            n.ok_or_else(|| invalid(format!("options.{key} is a whole number, {min} to {max}")))
        };
        match key.as_str() {
            "max_influences" => limit = whole(1, 1000)?,
            "smooth_steps" => steps = whole(0, 100)?,
            "overwrite" if v.is_boolean() => overwrite = v == true,
            "overwrite" => return Err(invalid("options.overwrite is true or false")),
            _ => {
                return Err(invalid(format!(
                    "unknown option '{key}' (max_influences, smooth_steps, overwrite)"
                )));
            }
        }
    }
    let bodies = match a.surface.is_empty() {
        true => Vec::new(),
        false => lookup::objects(py, &a.surface)?,
    };
    let [body] = &bodies[..] else {
        return Err(invalid("surface must name the one body to copy from"));
    };
    if shared == Shared::Reject {
        guard_shared(py, garments, shared, "transfer_weights")?;
    }
    update(py);

    let scope = PyDict::new(py);
    py.run(TRANSFER, Some(&scope), None)?;
    let scope = scope.as_any();
    let stop = PyCFunction::new_closure(py, None, None, |_, _| check_cancel(0, 1))?;
    let refused = scope.get_item("Refused")?;
    let garment_list = PyList::new(py, garments)?;
    let own_mesh = shared == Shared::Copy;
    let args = (body, garment_list, limit, steps, overwrite, own_mesh, &stop);
    let (plan, lines, report): (Obj<'_>, String, String) = scope
        .get_item("plan")?
        .call1(args)
        .map_err(|e| match e.matches(py, &refused) {
            Ok(true) => invalid(e.value(py).to_string()),
            _ => OpErr::Py(e),
        })?
        .extract()?;
    let (mut notes, mut done) = (Vec::new(), "Dry run, nothing was written. Would copy");
    if !a.dry_run {
        notes = guard_shared(py, garments, shared, "transfer_weights")?;
        scope.get_item("write")?.call1((plan, &stop))?;
        done = "Copied";
    }
    let mut data: Value = serde_json::from_str(&report).unwrap_or_default();
    data["dry_run"] = json!(a.dry_run);
    let reply = Reply {
        text: format!(
            "{done} the bone weights of the nearest surface, with {steps} smoothing steps and at most {limit} bones per vertex:\n  {lines}\nThis suits close garments. Look at loose areas (long skirts, wide sleeves, cloaks) in a few poses: they can stretch or follow the wrong bone."
        ),
        data: Some(data),
        ..Default::default()
    };
    with_notes(notes, Ok(reply))
}
