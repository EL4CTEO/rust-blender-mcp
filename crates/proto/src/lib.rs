//! Wire protocol shared by the MCP server and the in-Blender bridge.
//!
//! Frames are a little-endian u32 length followed by a MessagePack body.
//! The connection is multiplexed: every request carries an id and the bridge
//! may interleave progress events with final results.

pub mod args;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};
use std::path::PathBuf;

pub use args::*;

pub const PROTO_VERSION: u32 = 1;
/// Upper bound for one frame (512 MiB): large enough for bulk mesh data.
pub const MAX_FRAME: usize = 512 << 20;
pub const APP_DIR: &str = "rust-blender-mcp";
/// Environment variable that makes the bridge also listen on TCP, e.g.
/// `127.0.0.1:19876` (or port 0 for any free port). Unset: local socket only.
pub const TCP_LISTEN_ENV: &str = "BMCP_TCP_LISTEN";

#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    #[error("io: {0}")]
    Io(#[from] io::Error),
    #[error("encode: {0}")]
    Encode(#[from] rmp_serde::encode::Error),
    #[error("decode: {0}")]
    Decode(#[from] rmp_serde::decode::Error),
    #[error("frame of {0} bytes exceeds the limit")]
    TooLarge(usize),
}

/// How much the bridge lets scripts do. Chosen by the client at handshake and
/// enforced inside Blender at run time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ExecPolicy {
    /// No arbitrary Python at all.
    Off,
    /// Restricted builtins, import allowlist, denied attributes.
    #[default]
    Guarded,
    /// Unrestricted Python.
    Full,
}

impl std::str::FromStr for ExecPolicy {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "guarded" | "safe" => Ok(Self::Guarded),
            "full" => Ok(Self::Full),
            other => Err(format!(
                "unknown exec policy '{other}' (off, guarded, full)"
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    pub proto: u32,
    pub token: String,
    pub client: String,
    pub policy: ExecPolicy,
    /// Reject every operation that modifies the scene or the disk.
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloAck {
    pub ok: bool,
    pub error: Option<String>,
    pub blender_version: String,
    pub bridge_version: String,
    pub headless: bool,
    pub pid: u32,
}

/// Written by the bridge into the instances directory so servers can find it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceFile {
    pub pid: u32,
    pub pipe: String,
    pub token: String,
    pub blender_version: String,
    pub bridge_version: String,
    pub headless: bool,
    pub started_unix: u64,
    /// Address of the optional TCP listener (enabled with BMCP_TCP_LISTEN),
    /// as actually bound: the real port when port 0 was asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tcp: Option<String>,
}

// One message is decoded, handled and dropped: boxing the request would only
// add an allocation.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ClientMsg {
    Request {
        id: u64,
        op: Op,
    },
    /// Interrupts the request if it is running, drops it if it is queued.
    Cancel {
        id: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum BridgeMsg {
    Progress {
        id: u64,
        fraction: f32,
        message: String,
    },
    Done {
        id: u64,
        result: Result<Reply, Failure>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FailKind {
    /// The user's script raised.
    Python,
    /// Blocked by the exec policy or read-only mode.
    Denied,
    /// Bad arguments.
    Invalid,
    Cancelled,
    Internal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Failure {
    pub kind: FailKind,
    pub message: String,
}

impl Failure {
    pub fn new(kind: FailKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Blob {
    pub name: String,
    pub mime: String,
    #[serde(with = "serde_bytes")]
    pub bytes: Vec<u8>,
}

/// Result of an operation: text meant for the model, optional structured data
/// for the server, and binary attachments (images, geometry).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Reply {
    pub text: String,
    #[serde(default)]
    pub data: Option<serde_json::Value>,
    #[serde(default)]
    pub blobs: Vec<Blob>,
}

impl Reply {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Default::default()
        }
    }
}

pub fn encode<T: Serialize>(msg: &T) -> Result<Vec<u8>, ProtoError> {
    let mut buf = vec![0u8; 4];
    rmp_serde::encode::write_named(&mut buf, msg)?;
    let len = buf.len() - 4;
    if len > MAX_FRAME {
        return Err(ProtoError::TooLarge(len));
    }
    buf[..4].copy_from_slice(&(len as u32).to_le_bytes());
    Ok(buf)
}

pub fn decode<T: DeserializeOwned>(body: &[u8]) -> Result<T, ProtoError> {
    Ok(rmp_serde::from_slice(body)?)
}

pub fn write_frame<W: Write, T: Serialize>(w: &mut W, msg: &T) -> Result<(), ProtoError> {
    w.write_all(&encode(msg)?)?;
    w.flush()?;
    Ok(())
}

pub fn read_frame<R: Read, T: DeserializeOwned>(r: &mut R) -> Result<T, ProtoError> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(ProtoError::TooLarge(len));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    decode(&body)
}

/// Local socket name for a pipe id: a named pipe on Windows, an abstract or
/// file socket elsewhere.
pub fn socket_name(pipe: &str) -> io::Result<interprocess::local_socket::Name<'static>> {
    use interprocess::local_socket::{
        GenericFilePath, GenericNamespaced, NameType, ToFsName, ToNsName,
    };
    if GenericNamespaced::is_supported() {
        pipe.to_string().to_ns_name::<GenericNamespaced>()
    } else {
        std::env::temp_dir()
            .join(format!("{pipe}.sock"))
            .to_fs_name::<GenericFilePath>()
    }
}

pub fn app_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(APP_DIR)
}

pub fn instances_dir() -> PathBuf {
    app_dir().join("instances")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let msg = BridgeMsg::Done {
            id: 7,
            result: Ok(Reply {
                text: "ok".into(),
                data: Some(serde_json::json!({"a": [1, 2.5, "x"], "b": null})),
                blobs: vec![Blob {
                    name: "v".into(),
                    mime: "image/png".into(),
                    bytes: vec![1, 2, 3],
                }],
            }),
        };
        let buf = encode(&msg).unwrap();
        let back: BridgeMsg = read_frame(&mut &buf[..]).unwrap();
        match back {
            BridgeMsg::Done { id, result: Ok(r) } => {
                assert_eq!(id, 7);
                assert_eq!(r.blobs[0].bytes, vec![1, 2, 3]);
                assert_eq!(r.data.unwrap()["a"][1], 2.5);
            }
            _ => panic!("wrong variant"),
        }
        let req = ClientMsg::Request {
            id: 1,
            op: Op::Exec(ExecArgs {
                code: "1+1".into(),
                ..Default::default()
            }),
        };
        let buf = encode(&req).unwrap();
        let _: ClientMsg = read_frame(&mut &buf[..]).unwrap();
    }

    #[test]
    fn older_shapes_still_parse() {
        let old = r#"{"pid": 1, "pipe": "p", "token": "t", "blender_version": "5.2",
                      "bridge_version": "0.2.3", "headless": true, "started_unix": 0}"#;
        let info: InstanceFile = serde_json::from_str(old).unwrap();
        assert!(info.tcp.is_none());
        assert!(!serde_json::to_string(&info).unwrap().contains("tcp"));
        let dup: ObjectArgs =
            serde_json::from_str(r#"{"action": "duplicate", "objects": ["A"], "linked": true}"#)
                .unwrap();
        assert_eq!(dup.linked, Some(true));
        let scatter: ObjectArgs =
            serde_json::from_str(r#"{"action": "scatter", "objects": ["A"], "surface": ["B"]}"#)
                .unwrap();
        assert_eq!(scatter.action, ObjectAction::Scatter);
        assert_eq!(
            (scatter.linked, scatter.count, scatter.seed),
            (None, None, None)
        );
    }
}
