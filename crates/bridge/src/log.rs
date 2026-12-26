//! Ring buffer of recent MCP invocations shown in Blender's sidebar panel.

use bmcp_proto::{FailKind, Failure, MeasureAction, ObjectAction, Op, Reply};
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

pub const MAX_LOGS: usize = 50;
const DETAIL_MAX_CHARS: usize = 48;
const ERROR_MAX_CHARS: usize = 120;

#[derive(Debug, Clone)]
pub struct InvocationLog {
    pub seq: u64,
    pub started_unix_ms: u64,
    pub tool: String,
    pub detail: String,
    pub duration_ms: u64,
    pub status: &'static str,
    pub error: Option<String>,
}

struct LogBuffer {
    entries: VecDeque<InvocationLog>,
    next_seq: u64,
    cap: usize,
}

impl LogBuffer {
    const fn new(cap: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            next_seq: 1,
            cap,
        }
    }

    fn record(
        &mut self,
        started_unix_ms: u64,
        op: &Op,
        elapsed: Duration,
        result: &Result<Reply, Failure>,
    ) {
        let (status, error) = match result {
            Ok(_) => ("ok", None),
            Err(f) => {
                let status = match f.kind {
                    FailKind::Cancelled => "cancelled",
                    FailKind::Denied => "denied",
                    FailKind::Python | FailKind::Invalid | FailKind::Internal => "error",
                };
                (status, Some(error_summary(&f.message)))
            }
        };
        let entry = InvocationLog {
            seq: self.next_seq,
            started_unix_ms,
            tool: op.name().to_string(),
            detail: summarize_op(op),
            duration_ms: elapsed.as_millis().min(u64::MAX as u128) as u64,
            status,
            error,
        };
        self.next_seq += 1;
        self.entries.push_back(entry);
        while self.entries.len() > self.cap {
            self.entries.pop_front();
        }
    }

    fn recent(&self, limit: Option<usize>) -> Vec<InvocationLog> {
        let cap = limit.unwrap_or(self.cap);
        self.entries.iter().rev().take(cap).cloned().collect()
    }

    fn clear(&mut self) {
        self.entries.clear();
    }
}

static LOGS: Mutex<LogBuffer> = Mutex::new(LogBuffer::new(MAX_LOGS));

/// Extracts the basename across both POSIX and Windows path separators.
fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .unwrap_or(path)
}

/// Collapses whitespace and clips to at most `max` Unicode scalar values.
fn clip_chars(s: &str, max: usize) -> String {
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max {
        return collapsed;
    }
    let keep = max.saturating_sub(3);
    let mut out: String = collapsed.chars().take(keep).collect();
    out.push_str("...");
    out
}

/// Converts a PascalCase Debug enum variant name into lowercase snake_case.
fn enum_label(v: impl std::fmt::Debug) -> String {
    let raw = format!("{v:?}");
    let mut out = String::with_capacity(raw.len() + 4);
    for (i, ch) in raw.chars().enumerate() {
        if ch.is_uppercase() && i > 0 {
            out.push('_');
        }
        for lc in ch.to_lowercase() {
            out.push(lc);
        }
    }
    out
}

fn objects_label(objects: &[String]) -> Option<String> {
    let first = objects.first()?;
    if objects.len() > 1 {
        Some(format!("{first} (+{})", objects.len() - 1))
    } else {
        Some(first.clone())
    }
}

fn join_parts(parts: impl IntoIterator<Item = String>) -> String {
    parts
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn summarize_op(op: &Op) -> String {
    let raw = match op {
        Op::Ping | Op::Shutdown => String::new(),
        Op::Exec(a) => {
            if let Some(label) = a.label.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                label.to_string()
            } else {
                let first_line = a
                    .code
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty() && !l.starts_with('#'));
                match (a.read_only, first_line) {
                    (true, Some(line)) => format!("[ro] {line}"),
                    (true, None) => "read_only".to_string(),
                    (false, Some(line)) => line.to_string(),
                    (false, None) => String::new(),
                }
            }
        }
        Op::Scene(a) => {
            if let Some(act) = &a.view_layer_action {
                format!("view_layer {act}")
            } else if a.instances {
                "instances".to_string()
            } else if let Some(name) = &a.name {
                name.clone()
            } else {
                String::new()
            }
        }
        Op::Inspect(a) => match a.action {
            bmcp_proto::InspectAction::Datablock => a.target.clone(),
            bmcp_proto::InspectAction::Docs => format!("docs {}", a.query),
            bmcp_proto::InspectAction::Mesh => format!("mesh {}", a.object),
        },
        Op::Look(a) => {
            let mut parts = vec![enum_label(a.view)];
            if let Some(objs) = objects_label(&a.targets) {
                parts.push(objs);
            }
            join_parts(parts)
        }
        Op::Render(a) => {
            let mut parts = vec![enum_label(a.action)];
            if let Some(job_id) = &a.job_id {
                parts.push(job_id.clone());
            }
            join_parts(parts)
        }
        Op::Nodes(a) => {
            let mut parts = vec![enum_label(a.action)];
            if let Some(target) = &a.target {
                parts.push(target.clone());
            }
            join_parts(parts)
        }
        Op::File(a) => {
            let mut parts = vec![enum_label(a.action)];
            if let Some(path) = &a.path {
                parts.push(file_name(path).to_string());
            }
            join_parts(parts)
        }
        Op::Undo(a) => {
            let verb = if a.redo { "redo" } else { "undo" };
            match a.steps {
                Some(n) if n > 1 => format!("{verb} x{n}"),
                _ => verb.to_string(),
            }
        }
        Op::Asset(a) => format!("{} {}", a.kind, a.name),
        Op::Object(a) => {
            let mut parts = vec![enum_label(a.action)];
            if a.action == ObjectAction::Create {
                if let Some(kind) = &a.kind {
                    parts.push(kind.clone());
                }
                if let Some(name) = &a.name {
                    parts.push(name.clone());
                }
            } else if let Some(objs) = objects_label(&a.objects) {
                parts.push(objs);
            }
            join_parts(parts)
        }
        Op::Set(a) => a.target.clone(),
        Op::Modifier(a) => {
            let mut parts = vec![enum_label(a.action)];
            if let Some(kind) = &a.kind {
                parts.push(kind.clone());
            } else if let Some(name) = &a.name {
                parts.push(name.clone());
            }
            if let Some(objs) = objects_label(&a.objects) {
                parts.push(objs);
            }
            join_parts(parts)
        }
        Op::Material(a) => {
            let mut parts = vec![enum_label(a.action)];
            if let Some(name) = &a.name {
                parts.push(name.clone());
            }
            join_parts(parts)
        }
        Op::MeshEdit(a) => {
            let mut parts = vec![enum_label(a.op)];
            if let Some(objs) = objects_label(&a.objects) {
                parts.push(objs);
            }
            join_parts(parts)
        }
        Op::Uv(a) => {
            let mut parts = vec![enum_label(a.method)];
            if let Some(objs) = objects_label(&a.objects) {
                parts.push(objs);
            }
            join_parts(parts)
        }
        Op::Bake(a) => format!("{} {}", a.kind.as_deref().unwrap_or("bake"), a.object),
        Op::Animate(a) => {
            let mut parts = vec![enum_label(a.action)];
            if let Some(target) = &a.target {
                parts.push(target.clone());
            }
            join_parts(parts)
        }
        Op::Stage(a) => {
            if let Some(act) = &a.viewpoint_action {
                let mut parts = vec![act.clone()];
                if let Some(vp) = &a.viewpoint {
                    parts.push(vp.clone());
                }
                join_parts(parts)
            } else {
                "stage".to_string()
            }
        }
        Op::Measure(a) => {
            if a.action == MeasureAction::Check {
                format!("check {}", enum_label(a.profile))
            } else {
                enum_label(a.action)
            }
        }
        Op::Batch(a) => {
            let n = a.steps.len();
            if a.dry_run {
                format!("{n} steps (dry_run)")
            } else if let Some(label) = &a.label {
                format!("{label} ({n} steps)")
            } else {
                format!("{n} steps")
            }
        }
    };
    clip_chars(&raw, DETAIL_MAX_CHARS)
}

fn error_summary(message: &str) -> String {
    let lines: Vec<&str> = message
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let line = if lines.first().is_some_and(|l| l.starts_with("Traceback (")) {
        lines
            .iter()
            .rev()
            .copied()
            .find(|l| {
                !l.starts_with("The scene was rolled back")
                    && !l.starts_with("Rollback was not possible")
            })
            .unwrap_or_else(|| lines.last().copied().unwrap_or(message.trim()))
    } else {
        lines.first().copied().unwrap_or(message.trim())
    };
    clip_chars(line, ERROR_MAX_CHARS)
}

pub fn record(started_unix_ms: u64, op: &Op, elapsed: Duration, result: &Result<Reply, Failure>) {
    crate::runtime::lock(&LOGS).record(started_unix_ms, op, elapsed, result);
}

pub fn recent(limit: Option<usize>) -> Vec<InvocationLog> {
    crate::runtime::lock(&LOGS).recent(limit)
}

pub fn clear() {
    crate::runtime::lock(&LOGS).clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmcp_proto::{ExecArgs, FileAction, FileArgs};

    #[test]
    fn clip_chars_handles_utf8_and_whitespace() {
        assert_eq!(clip_chars("  hello\n\tworld  ", 20), "hello world");
        assert_eq!(clip_chars("αβγδεζηθικ", 6), "αβγ...");
    }

    #[test]
    fn enum_label_converts_pascal_case_to_snake_case() {
        assert_eq!(
            enum_label(bmcp_proto::MeshEditOp::SetGeometry),
            "set_geometry"
        );
        assert_eq!(enum_label(bmcp_proto::LookView::Angles), "angles");
    }

    #[test]
    fn summarize_op_formats_common_ops() {
        let exec = Op::Exec(ExecArgs {
            code: "# comment\n  \nprint('hi')\n".into(),
            read_only: true,
            ..Default::default()
        });
        assert_eq!(summarize_op(&exec), "[ro] print('hi')");

        let file = Op::File(FileArgs {
            action: FileAction::Export,
            path: Some(r"C:\tmp\model.stl".into()),
            ..Default::default()
        });
        assert_eq!(summarize_op(&file), "export model.stl");

        let posix_file = Op::File(FileArgs {
            action: FileAction::Open,
            path: Some("/tmp/scene.blend".into()),
            ..Default::default()
        });
        assert_eq!(summarize_op(&posix_file), "open scene.blend");
    }

    #[test]
    fn error_summary_extracts_traceback_exception_line() {
        let tb = "Traceback (most recent call last):\n  File \"<mcp:1>\", line 1, in <module>\n    raise RuntimeError('boom')\nRuntimeError: boom\nThe scene was rolled back.";
        assert_eq!(error_summary(tb), "RuntimeError: boom");
        assert_eq!(
            error_summary("Invalid arguments: missing name\nMore detail"),
            "Invalid arguments: missing name"
        );
    }

    #[test]
    fn log_buffer_records_newest_first_evicts_at_cap_and_maps_statuses() {
        let mut buf = LogBuffer::new(3);
        let ok = Ok(Reply::text("ok"));
        let err = Err(Failure::new(FailKind::Invalid, "bad arg"));
        let cancelled = Err(Failure::new(FailKind::Cancelled, "stopped"));
        let denied = Err(Failure::new(FailKind::Denied, "read-only"));

        buf.record(100, &Op::Ping, Duration::from_millis(1), &ok);
        let first = buf.recent(None);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].seq, 1);
        assert_eq!(first[0].status, "ok");
        assert!(first[0].error.is_none());

        buf.record(200, &Op::Ping, Duration::from_millis(2), &err);
        buf.record(300, &Op::Ping, Duration::from_millis(3), &cancelled);
        buf.record(400, &Op::Ping, Duration::from_millis(4), &denied);

        let all = buf.recent(None);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].seq, 4);
        assert_eq!(all[0].status, "denied");
        assert_eq!(all[0].error.as_deref(), Some("read-only"));
        assert_eq!(all[1].seq, 3);
        assert_eq!(all[1].status, "cancelled");
        assert_eq!(all[2].seq, 2);
        assert_eq!(all[2].status, "error");
        assert_eq!(all[2].error.as_deref(), Some("bad arg"));

        let top2 = buf.recent(Some(2));
        assert_eq!(top2.len(), 2);
        assert_eq!(top2[0].seq, 4);
        assert_eq!(top2[1].seq, 3);

        buf.clear();
        assert!(buf.recent(None).is_empty());
    }
}
