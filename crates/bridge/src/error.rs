use bmcp_proto::{ErrorCode, FailKind, Failure, Reply};
use pyo3::exceptions::PyKeyboardInterrupt;
use pyo3::prelude::*;

/// Error type for operations: either a ready-made failure or a Python
/// exception raised by bpy while we were driving it.
pub enum OpErr {
    Fail(Failure),
    Py(PyErr),
}

pub type OpResult = Result<Reply, OpErr>;

impl From<PyErr> for OpErr {
    fn from(e: PyErr) -> Self {
        OpErr::Py(e)
    }
}

impl From<Failure> for OpErr {
    fn from(f: Failure) -> Self {
        OpErr::Fail(f)
    }
}

pub fn invalid(msg: impl Into<String>) -> OpErr {
    OpErr::Fail(Failure::new(FailKind::Invalid, msg))
}

pub fn denied(msg: impl Into<String>) -> OpErr {
    OpErr::Fail(Failure::new(FailKind::Denied, msg))
}

/// Bad arguments with a specific error code.
pub fn coded(code: ErrorCode, msg: impl Into<String>) -> OpErr {
    OpErr::Fail(Failure::new(FailKind::Invalid, msg).with_code(code))
}

pub fn not_found(msg: impl Into<String>) -> OpErr {
    coded(ErrorCode::NotFound, msg)
}

/// A file could not be read or written.
pub fn io_error(msg: impl Into<String>) -> OpErr {
    coded(ErrorCode::IoError, msg)
}

/// "TypeName: message" for an exception, without the traceback.
pub fn describe(py: Python<'_>, e: &PyErr) -> String {
    let ty = e
        .get_type(py)
        .name()
        .map(|n| n.to_string())
        .unwrap_or_else(|_| "Exception".into());
    let msg = e.value(py).str().map(|s| s.to_string()).unwrap_or_default();
    if msg.is_empty() {
        ty
    } else {
        format!("{ty}: {msg}")
    }
}

impl OpErr {
    /// The message alone, for errors folded into a larger reply.
    pub fn message(self, py: Python<'_>) -> String {
        self.into_failure(py).message
    }

    pub fn into_failure(self, py: Python<'_>) -> Failure {
        match self {
            OpErr::Fail(f) => f,
            OpErr::Py(e) => {
                if e.is_instance_of::<PyKeyboardInterrupt>(py) {
                    Failure::new(FailKind::Cancelled, "interrupted")
                } else {
                    Failure::new(
                        FailKind::Internal,
                        format!("Blender raised {}", describe(py, &e)),
                    )
                }
            }
        }
    }
}
