//! Events the core streams to the UI/CLI. Names follow the blueprint's
//! Tauri contract (`token_delta`, `tool_call_proposed`, `tool_result`,
//! `step_metrics`, `run_finished`) plus a few for the UI's bookkeeping.

use backends::{Channel, TimingSource, Timings};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tools::{Preview, RiskTier};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Done,
    Error,
    Cancelled,
    StepCap,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StepMetrics {
    pub prompt_tokens: u64,
    pub cached_tokens: Option<u64>,
    pub prefill_ms: f64,
    pub ttft_ms: f64,
    pub decode_tokens: u64,
    pub decode_ms: f64,
    pub prefill_tps: Option<f64>,
    pub decode_tps: Option<f64>,
    pub timing_source: TimingSource,
}

impl From<&Timings> for StepMetrics {
    fn from(t: &Timings) -> Self {
        Self {
            prompt_tokens: t.prompt_tokens,
            cached_tokens: t.cached_tokens,
            prefill_ms: t.prefill_ms,
            ttft_ms: t.ttft_ms,
            decode_tokens: t.decode_tokens,
            decode_ms: t.decode_ms,
            prefill_tps: t.prefill_tps(),
            decode_tps: t.decode_tps(),
            timing_source: t.source,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    RunStarted { run_id: String, session_id: String },
    StepStarted { run_id: String, step: u32 },
    TokenDelta { run_id: String, channel: Channel, text: String },
    /// Every tool call, for the UI's tool card.
    ToolCallStarted { run_id: String, call_id: String, tool: String, args: Value, risk: RiskTier, needs_approval: bool },
    /// A call that waits for `approve_tool`.
    ToolCallProposed {
        run_id: String,
        call_id: String,
        tool: String,
        args: Value,
        risk: RiskTier,
        preview: Option<Preview>,
        /// The run read external content (mail) before this Dangerous call.
        #[serde(default)]
        untrusted_input: bool,
    },
    ToolResult {
        run_id: String,
        call_id: String,
        tool: String,
        ok: bool,
        summary: String,
        output: String,
        truncated: bool,
        /// Handle of the full output when it was truncated.
        artifact: Option<String>,
        /// Set when the call changed files and can be undone.
        plan_id: Option<String>,
        duration_ms: u64,
    },
    /// The oldest turns were replaced by a summary.
    /// `ms`: how long writing the summary took. After `RunFinished` when it was made between turns.
    ContextCompacted { run_id: String, summarized_messages: u32, tokens_before: u64, tokens_after: u64, summary: String, ms: u64 },
    /// Old tool results left the context; the calls and everything else stayed.
    ToolResultsCleared { run_id: String, results: u32, tokens_before: u64, tokens_after: u64 },
    StepMetrics { run_id: String, step: u32, metrics: StepMetrics },
    RunFinished { run_id: String, status: RunStatus, steps: u32, total_tokens: u64, error: Option<String> },
}
