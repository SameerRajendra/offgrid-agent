//! One JSONL record per agent step: `<data>/traces/YYYY-MM-DD.jsonl`.
//! The same record goes to the `steps` table in SQLite (see `store::StepRow`),
//! except for compactions, which are not steps.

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
    /// "tool_calls", "answer", "length", "cancelled" or "error". The summary call of
    /// a compaction has its own record: "compacted" when the step waited for it,
    /// "compacted_idle" when it was made after the run's last step.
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

impl From<&TraceRecord> for store::StepRow {
    fn from(r: &TraceRecord) -> Self {
        store::StepRow {
            run_id: r.run_id.clone(),
            step: r.step,
            session_id: r.session_id.clone(),
            ts: r.ts,
            backend: r.backend.clone(),
            model: r.model.clone(),
            profile: r.profile.clone(),
            thinking: r.thinking,
            prompt_tokens: r.prompt_tokens,
            cached_tokens: r.cached_tokens,
            prefill_ms: r.prefill_ms,
            ttft_ms: r.ttft_ms,
            decode_tokens: r.decode_tokens,
            decode_ms: r.decode_ms,
            timing_source: serde_json::to_value(r.timing_source).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default(),
            tool: r.tool.clone(),
            tool_ms: r.tool_ms,
            outcome: r.outcome.clone(),
        }
    }
}
