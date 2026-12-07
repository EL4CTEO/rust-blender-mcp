//! Retry safety for calls that change the scene: a call that carries a
//! request_id is answered once, and a retry with the same id and the same
//! arguments gets the first reply back instead of running again. The same id
//! with other arguments is refused. Entries live for 24 hours, on disk, so a
//! retry after a server restart is still recognised.

use crate::sha256;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const TTL: Duration = Duration::from_secs(24 * 3600);

pub struct Idempotency {
    dir: PathBuf,
    in_flight: Mutex<HashSet<String>>,
}

/// What a call with a request_id should do.
pub enum Lookup {
    /// Not seen before (or expired): run it, then store the reply.
    Run(Ticket),
    /// Seen with the same arguments: hand back this reply.
    Replay(Value),
    /// Seen with other arguments.
    Conflict { tool: String, age_s: u64 },
    /// The first call with this id is still running.
    Busy,
}

/// Marks a request_id as running until it is dropped.
pub struct Ticket {
    owner: Arc<Idempotency>,
    request_id: String,
    hash: String,
    tool: String,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The JSON value with object keys sorted, so that the same arguments hash
/// the same whatever order the client wrote them in.
fn canonical(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            let mut out = Map::new();
            for k in keys {
                out.insert(k.clone(), canonical(&m[k]));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

/// Hash of a call: the tool and its arguments without the request_id.
pub fn args_hash(tool: &str, args: &Value) -> String {
    let mut args = args.clone();
    strip_request_id(&mut args);
    sha256::hex(json!([tool, canonical(&args)]).to_string().as_bytes())
}

fn strip_request_id(v: &mut Value) {
    if let Value::Object(m) = v {
        m.remove("request_id");
        // Ops are wrapped as {"Object": {...}} on the way to Blender.
        for inner in m.values_mut() {
            if let Value::Object(im) = inner {
                im.remove("request_id");
            }
        }
    }
}

impl Idempotency {
    pub fn open(dir: PathBuf) -> Arc<Self> {
        let me = Arc::new(Self {
            dir,
            in_flight: Mutex::default(),
        });
        me.prune();
        me
    }

    fn entry_path(&self, request_id: &str) -> PathBuf {
        self.dir.join(format!(
            "{}.json",
            &sha256::hex(request_id.as_bytes())[..32]
        ))
    }

    fn read(&self, request_id: &str) -> Option<Value> {
        let bytes = std::fs::read(self.entry_path(request_id)).ok()?;
        let entry: Value = serde_json::from_slice(&bytes).ok()?;
        let fresh =
            now_ms().saturating_sub(entry["created_unix_ms"].as_u64()?) < TTL.as_millis() as u64;
        (fresh && entry["request_id"] == request_id).then_some(entry)
    }

    pub fn lookup(self: &Arc<Self>, request_id: &str, tool: &str, args: &Value) -> Lookup {
        let hash = args_hash(tool, args);
        let mut running = self.in_flight.lock().unwrap();
        if running.contains(request_id) {
            return Lookup::Busy;
        }
        if let Some(entry) = self.read(request_id) {
            if entry["args_hash"] == hash.as_str() {
                return Lookup::Replay(entry["result"].clone());
            }
            return Lookup::Conflict {
                tool: entry["tool"].as_str().unwrap_or("?").to_string(),
                age_s: now_ms().saturating_sub(entry["created_unix_ms"].as_u64().unwrap_or(0))
                    / 1000,
            };
        }
        running.insert(request_id.to_string());
        Lookup::Run(Ticket {
            owner: self.clone(),
            request_id: request_id.to_string(),
            hash,
            tool: tool.to_string(),
        })
    }

    /// Removes entries older than the TTL.
    fn prune(&self) {
        let cutoff = SystemTime::now()
            .checked_sub(TTL)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        for entry in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t < cutoff);
            if old {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

impl Ticket {
    /// Keeps the reply for retries. Failures are not kept: a call that
    /// failed changed nothing, so running it again is the right answer.
    pub fn store(self, result: &Value) {
        let entry = json!({
            "request_id": self.request_id,
            "tool": self.tool,
            "args_hash": self.hash,
            "created_unix_ms": now_ms(),
            "result": result,
        });
        let path = self.owner.entry_path(&self.request_id);
        let _ = std::fs::create_dir_all(&self.owner.dir);
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        if std::fs::write(&tmp, entry.to_string()).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.owner
            .in_flight
            .lock()
            .unwrap()
            .remove(&self.request_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bmcp_idem_{tag}_{}_{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn miss_then_hit_then_conflict() {
        let dir = temp_dir("cycle");
        let idem = Idempotency::open(dir.clone());
        let args = json!({"action": "create", "kind": "cube", "request_id": "r1"});
        let Lookup::Run(ticket) = idem.lookup("r1", "object", &args) else {
            panic!("first call runs");
        };
        // A retry while the first call still runs waits for it.
        assert!(matches!(idem.lookup("r1", "object", &args), Lookup::Busy));
        ticket.store(&json!({"content": [{"type": "text", "text": "Created Cube"}]}));
        // Same id, same arguments in another key order: the stored reply.
        let reordered = json!({"request_id": "r1", "kind": "cube", "action": "create"});
        let Lookup::Replay(reply) = idem.lookup("r1", "object", &reordered) else {
            panic!("retry replays");
        };
        assert_eq!(reply["content"][0]["text"], "Created Cube");
        // Same id, other arguments or another tool: refused.
        let changed = json!({"action": "create", "kind": "sphere", "request_id": "r1"});
        assert!(matches!(
            idem.lookup("r1", "object", &changed),
            Lookup::Conflict { ref tool, .. } if tool == "object"
        ));
        assert!(matches!(
            idem.lookup("r1", "material", &args),
            Lookup::Conflict { .. }
        ));
        // A fresh registry on the same directory (a restarted server) still knows it.
        let again = Idempotency::open(dir.clone());
        assert!(matches!(
            again.lookup("r1", "object", &args),
            Lookup::Replay(_)
        ));
        // Another id is a miss; a dropped ticket (a failed call) stores nothing.
        let Lookup::Run(t2) = again.lookup("r2", "object", &args) else {
            panic!("new id runs");
        };
        drop(t2);
        assert!(matches!(
            again.lookup("r2", "object", &args),
            Lookup::Run(_)
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn entries_expire_after_a_day() {
        let dir = temp_dir("ttl");
        let idem = Idempotency::open(dir.clone());
        let args = json!({"x": 1});
        let Lookup::Run(t) = idem.lookup("old", "set", &args) else {
            panic!()
        };
        t.store(&json!({"ok": true}));
        let path = idem.entry_path("old");
        let mut entry: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        entry["created_unix_ms"] = json!(now_ms() - TTL.as_millis() as u64 - 1000);
        std::fs::write(&path, entry.to_string()).unwrap();
        assert!(matches!(idem.lookup("old", "set", &args), Lookup::Run(_)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_hash_ignores_the_request_id_and_key_order() {
        let a = args_hash(
            "object",
            &json!({"Object": {"a": 1, "b": [1, {"y": 2, "x": 1}], "request_id": "q"}}),
        );
        let b = args_hash(
            "object",
            &json!({"Object": {"b": [1, {"x": 1, "y": 2}], "a": 1}}),
        );
        assert_eq!(a, b);
        assert_ne!(a, args_hash("object", &json!({"Object": {"a": 2}})));
    }
}
