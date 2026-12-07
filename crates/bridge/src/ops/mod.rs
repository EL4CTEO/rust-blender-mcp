pub mod animate;
pub mod asset;
pub mod bake;
pub mod batch;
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
use bmcp_proto::{AnimateAction, MaterialAction, NodesAction, Op, Reply};
use pyo3::prelude::*;

/// Runs a scene-changing operation as one undo step, rolls it back if it
/// fails, and appends what changed to the reply.
pub fn transaction(py: Python<'_>, label: &str, f: impl FnOnce() -> OpResult) -> OpResult {
    let before = snapshot::take(py)?;
    prof::mark("snapshot");
    let ov = ctx::enter(py)?;
    ctx::ensure_baseline(py);
    prof::mark("context");
    let result = f();
    prof::mark("op");
    let outcome = match result {
        Ok(reply) => {
            runtime::scene_changed();
            let _ = bpy(py).and_then(|b| b.path("context.view_layer")?.call_method0("update"));
            prof::mark("update");
            ctx::undo_push(py, &format!("MCP: {label}"));
            prof::mark("undo_push");
            Ok(reply)
        }
        Err(e) => {
            let rolled_back = ctx::rollback(py);
            if !rolled_back {
                runtime::scene_changed();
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
    run_op(py, job, &job.op)
}

/// Runs one operation the way a call of its own would: as a transaction
/// when it changes the scene.
pub fn run_op(py: Python<'_>, job: &Job, op: &Op) -> OpResult {
    match op {
        Op::Batch(a) => batch::run(py, job, a),
        op => match undo_label(op) {
            Some(label) => transaction(py, label, || run_body(py, job, op)),
            None => run_body(py, job, op),
        },
    }
}

/// The undo step name of operations that run as a transaction; None for
/// those that only read or manage the undo history themselves.
fn undo_label(op: &Op) -> Option<&'static str> {
    Some(match op {
        Op::MeshSet(_) => "mesh_set",
        Op::Nodes(a) if matches!(a.action, NodesAction::Apply) => "nodes",
        Op::Import(_) => "import",
        Op::Asset(_) => "asset",
        Op::Object(_) => "object",
        Op::Set(_) => "set",
        Op::Modifier(_) => "modifier",
        Op::Material(a) if !matches!(a.action, MaterialAction::List) => "material",
        Op::MeshEdit(_) => "mesh_edit",
        Op::Uv(_) => "uv",
        Op::Bake(_) => "bake",
        Op::Animate(a) if !matches!(a.action, AnimateAction::Get) => "animate",
        Op::Stage(_) => "stage",
        _ => return None,
    })
}

/// The work of an operation without the transaction around it.
pub fn run_body(py: Python<'_>, job: &Job, op: &Op) -> OpResult {
    match op {
        Op::Ping => Ok(Reply::text("pong")),
        Op::Shutdown => Ok(Reply::text("shutting down")),
        Op::Exec(a) => exec::run(py, job, a),
        Op::Scene(a) => scene::run(py, a),
        Op::Inspect(a) => inspect::run(py, a),
        Op::Docs(a) => docs::run(py, a),
        Op::Look(a) => look::run(py, a),
        Op::Render(a) => render::run(py, job, a),
        Op::MeshGet(a) => mesh::get(py, a),
        Op::MeshSet(a) => mesh::set(py, a),
        Op::Check(a) => check::run(py, a),
        Op::Nodes(a) => nodes::run(py, a),
        Op::Export(a) => io::export(py, a),
        Op::Import(a) => io::import(py, a),
        Op::File(a) => io::file(py, a),
        Op::Undo(a) => io::undo(py, a),
        Op::Asset(a) => asset::run(py, a),
        Op::Object(a) => object::run(py, a),
        Op::Set(a) => set::run(py, a),
        Op::Modifier(a) => modifier::run(py, a),
        Op::Material(a) => material::run(py, a),
        Op::MeshEdit(a) => mesh_edit::run(py, a),
        Op::Uv(a) => uv::run(py, a),
        Op::Bake(a) => bake::run(py, a),
        Op::Animate(a) => animate::run(py, a),
        Op::Stage(a) => stage::run(py, a),
        Op::Measure(a) => {
            let ov = ctx::enter(py)?;
            let result = measure::run(py, a);
            ov.exit();
            result
        }
        Op::Batch(_) => Err(crate::error::invalid(
            "a batch cannot contain another batch",
        )),
    }
}
