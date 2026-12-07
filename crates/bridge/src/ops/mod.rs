pub mod animate;
pub mod asset;
pub mod bake;
pub mod check;
pub mod docs;
pub mod exec;
pub mod inspect;
pub mod io;
pub mod look;
pub mod material;
pub mod measure;
pub mod mesh;
pub mod mesh_edit;
pub mod modifier;
pub mod nodes;
pub mod object;
pub mod render;
pub mod scene;
pub mod set;
pub mod stage;
pub mod util;
pub mod uv;

use crate::error::{OpErr, OpResult};
use crate::px::{Px, bpy};
use crate::transport::Job;
use crate::{ctx, prof, runtime, snapshot};
use bmcp_proto::{Op, Reply};
use pyo3::prelude::*;

/// Runs a scene-changing operation as one undo step, rolls it back if it
/// fails, and appends what changed to the reply.
fn transaction(py: Python<'_>, label: &str, f: impl FnOnce() -> OpResult) -> OpResult {
    let before = snapshot::take(py)?;
    prof::mark("snapshot");
    let ov = ctx::enter(py)?;
    ctx::ensure_baseline(py);
    prof::mark("context");
    let result = f();
    prof::mark("op");
    let outcome = match result {
        Ok(reply) => {
            runtime::set_dirty(true);
            let _ = bpy(py).and_then(|b| b.path("context.view_layer")?.call_method0("update"));
            prof::mark("update");
            ctx::undo_push(py, &format!("MCP: {label}"));
            prof::mark("undo_push");
            Ok(reply)
        }
        Err(e) => {
            let rolled_back = ctx::rollback(py);
            if !rolled_back {
                runtime::set_dirty(true);
            }
            let mut failure = e.into_failure(py);
            failure.message.push_str(if rolled_back {
                "\nThe scene was rolled back."
            } else {
                "\nRollback was not possible: partial changes may remain."
            });
            Err(OpErr::Fail(failure))
        }
    };
    ov.exit();
    let mut reply = outcome?;
    let after = snapshot::take(py)?;
    prof::mark("snapshot2");
    if let Some(d) = snapshot::diff(&before, &after) {
        reply.text.push_str(&format!("\nchanges:\n{d}\n"));
    }
    Ok(reply)
}

pub fn dispatch(py: Python<'_>, job: &Job) -> OpResult {
    match &job.op {
        Op::Ping => Ok(Reply::text("pong")),
        Op::Shutdown => Ok(Reply::text("shutting down")),
        Op::Exec(a) => exec::run(py, job, a),
        Op::Scene(a) if a.view_layer_action.is_none() => scene::run(py, a),
        Op::Scene(a) if job.op.mutates() => {
            transaction(py, "view_layer", || scene::view_layers(py, a))
        }
        Op::Scene(a) => scene::view_layers(py, a),
        Op::Inspect(a) => inspect::run(py, a),
        Op::Docs(a) => docs::run(py, a),
        Op::Look(a) => look::run(py, a),
        Op::Render(a) => render::run(py, job, a),
        Op::MeshGet(a) => mesh::get(py, a),
        Op::MeshSet(a) => transaction(py, "mesh_set", || mesh::set(py, a)),
        Op::Check(a) => check::run(py, a),
        Op::Nodes(a) if matches!(a.action, bmcp_proto::NodesAction::Apply) => {
            transaction(py, "nodes", || nodes::run(py, a))
        }
        Op::Nodes(a) => nodes::run(py, a),
        Op::Export(a) => io::export(py, a),
        Op::Import(a) => transaction(py, "import", || io::import(py, a)),
        Op::File(a) => io::file(py, a),
        Op::Undo(a) => io::undo(py, a),
        Op::Asset(a) => transaction(py, "asset", || asset::run(py, a)),
        Op::Object(a) => transaction(py, "object", || object::run(py, a)),
        Op::Set(a) => transaction(py, "set", || set::run(py, a)),
        Op::Modifier(a) => transaction(py, "modifier", || modifier::run(py, a)),
        Op::Material(a) if matches!(a.action, bmcp_proto::MaterialAction::List) => {
            material::run(py, a)
        }
        Op::Material(a) => transaction(py, "material", || material::run(py, a)),
        Op::MeshEdit(a) => transaction(py, "mesh_edit", || mesh_edit::run(py, a)),
        Op::Uv(a) => transaction(py, "uv", || uv::run(py, a)),
        Op::Bake(a) => transaction(py, "bake", || bake::run(py, a)),
        Op::Animate(a) if matches!(a.action, bmcp_proto::AnimateAction::Get) => animate::run(py, a),
        Op::Animate(a) => transaction(py, "animate", || animate::run(py, a)),
        Op::Stage(a) if job.op.mutates() => transaction(py, "stage", || stage::run(py, a)),
        Op::Stage(a) => stage::run(py, a),
        Op::Measure(a) => {
            let ov = ctx::enter(py)?;
            let result = measure::run(py, a);
            ov.exit();
            result
        }
    }
}
