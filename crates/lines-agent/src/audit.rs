//! Append-only JSONL audit log (`agent-audit.jsonl`, decision 0040, M2).
//!
//! Records every agent tool call, connection/order approval decision, order submission, and
//! kill-switch (`StopAgent`) event. Never logs credentials or raw secrets.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::Serialize;

/// Default audit log path under `data_dir`.
pub fn default_audit_path(data_dir: &Path) -> PathBuf {
    data_dir.join("agent-audit.jsonl")
}

/// One append-only audit record.
#[derive(Clone, Debug, Serialize)]
pub struct AuditRecord<'a> {
    pub ts_ms: i64,
    pub event: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<&'a str>,
}

/// Thread-safe append-only JSONL writer.
pub struct AuditLog {
    path: Option<PathBuf>,
    file: Mutex<Option<File>>,
}

impl AuditLog {
    /// Open (or create) an append-only audit log file.
    pub fn open(path: PathBuf) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create audit log dir {}", parent.display()))?;
        }
        let f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("open audit log {}", path.display()))?;
        Ok(AuditLog {
            path: Some(path),
            file: Mutex::new(Some(f)),
        })
    }

    /// No-op audit log for unit tests without disk output.
    pub fn noop() -> Self {
        AuditLog {
            path: None,
            file: Mutex::new(None),
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Append one JSONL record and flush. Errors are logged via `tracing` and never panic.
    pub fn record(&self, rec: AuditRecord<'_>) {
        let Ok(mut line) = serde_json::to_string(&rec) else {
            return;
        };
        line.push('\n');
        let mut guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = guard.as_mut()
            && let Err(e) = f.write_all(line.as_bytes()).and_then(|()| f.flush())
        {
            tracing::warn!(error = %e, "failed to append to agent-audit.jsonl");
        }
    }

    pub fn now_ms() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_log_appends_valid_jsonl_lines() {
        let dir = lines_core::scratch::Scratch::new("agent-audit");
        let path = default_audit_path(&dir);
        let log = AuditLog::open(path.clone()).unwrap();
        log.record(AuditRecord {
            ts_ms: 1000,
            event: "order_proposed",
            peer_pid: Some(42),
            tool: Some("stage_order"),
            decision: Some("pending"),
            summary: Some("BUY 1 ES limit @ 6000.00 (paper)"),
            detail: None,
        });
        log.record(AuditRecord {
            ts_ms: 2000,
            event: "order_decided",
            peer_pid: Some(42),
            tool: Some("stage_order"),
            decision: Some("approved"),
            summary: None,
            detail: Some("order_id=1"),
        });
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let v1: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(v1["event"], "order_proposed");
        assert_eq!(v1["peer_pid"], 42);
        let v2: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(v2["decision"], "approved");
    }
}
