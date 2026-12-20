//! One JSONL record per agent step: `<data>/traces/YYYY-MM-DD.jsonl`.
//! SQLite mirroring comes with the store crate in M2.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

use backends::TimingSource;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraceRecord {
    pub ts: DateTime<Utc>,
    pub run_id: String,
    pub session_id: String,
    pub step: u32,
    pub backend: String,
    pub model: String,
    pub profile: String,
    pub thinking: bool,
    pub prompt_tokens: u64,
    pub cached_tokens: Option<u64>,
    pub prefill_ms: f64,
    pub ttft_ms: f64,
    pub decode_tokens: u64,
    pub decode_ms: f64,
    pub timing_source: TimingSource,
    /// Tool names called in this step, comma-joined (None when the step answered).
    pub tool: Option<String>,
    pub tool_ms: u64,
    /// "tool_calls", "answer", "cancelled" or "error".
    pub outcome: String,
}

pub struct TraceWriter {
    dir: PathBuf,
    lock: Mutex<()>,
}

impl TraceWriter {
    pub fn new(dir: impl Into<PathBuf>) -> std::io::Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)?;
        Ok(Self { dir, lock: Mutex::new(()) })
    }

    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    pub fn path_for(&self, ts: &DateTime<Utc>) -> PathBuf {
        self.dir.join(format!("{}.jsonl", ts.format("%Y-%m-%d")))
    }

    pub fn write(&self, rec: &TraceRecord) {
        let _g = self.lock.lock().unwrap();
        let line = match serde_json::to_string(rec) {
            Ok(l) => l,
            Err(e) => return tracing::warn!("trace serialize failed: {e}"),
        };
        let path = self.path_for(&rec.ts);
        let res = std::fs::OpenOptions::new().create(true).append(true).open(&path).and_then(|mut f| writeln!(f, "{line}"));
        if let Err(e) = res {
            tracing::warn!("trace write to {} failed: {e}", path.display());
        }
    }
}
