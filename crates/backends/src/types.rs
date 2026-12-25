use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// A tool call the model asked for. `args` is the parsed JSON object; when the
/// model produced arguments that are not valid JSON, `args` holds the raw text
/// as a JSON string and `args_error` says why.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub args: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args_error: Option<String>,
}

/// One turn in the conversation, in a provider-neutral shape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    pub fn system(text: impl Into<String>) -> Self {
        Self { role: Role::System, content: Some(text.into()), tool_calls: vec![], tool_call_id: None }
    }
    pub fn user(text: impl Into<String>) -> Self {
        Self { role: Role::User, content: Some(text.into()), tool_calls: vec![], tool_call_id: None }
    }
    pub fn assistant(text: Option<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self { role: Role::Assistant, content: text, tool_calls, tool_call_id: None }
    }
    pub fn tool(call_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self { role: Role::Tool, content: Some(text.into()), tool_calls: vec![], tool_call_id: Some(call_id.into()) }
    }
}

/// A tool as advertised to the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SamplingProfile {
    /// Filled from the `[profiles.<name>]` key when loaded from config.
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub thinking: bool,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub top_p: Option<f32>,
    #[serde(default)]
    pub top_k: Option<u32>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
}

impl Default for SamplingProfile {
    fn default() -> Self {
        Self { name: "default".into(), thinking: false, temperature: Some(0.7), top_p: Some(0.8), top_k: Some(20), max_tokens: Some(4096) }
    }
}

#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolSpec>,
    pub sampling: SamplingProfile,
    /// Constrain the answer to JSON that fits this schema.
    pub json_schema: Option<Value>,
    /// Ask for text only. The tools stay in the prompt, so its cached start still fits.
    pub no_tool_calls: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    Answer,
    Thinking,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: Option<u64>,
}

/// Where the timing numbers came from: the server's own per-request timings,
/// or the client's wall clock (time to first token stands in for prefill).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TimingSource {
    Server,
    #[default]
    Wall,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Timings {
    pub source: TimingSource,
    pub prompt_tokens: u64,
    pub cached_tokens: Option<u64>,
    pub prefill_ms: f64,
    pub decode_tokens: u64,
    pub decode_ms: f64,
    pub ttft_ms: f64,
    pub total_ms: f64,
}

impl Timings {
    pub fn prefill_tps(&self) -> Option<f64> {
        let fresh = self.prompt_tokens.saturating_sub(self.cached_tokens.unwrap_or(0));
        (self.prefill_ms > 0.0 && fresh > 0).then(|| fresh as f64 * 1000.0 / self.prefill_ms)
    }
    pub fn decode_tps(&self) -> Option<f64> {
        (self.decode_ms > 0.0 && self.decode_tokens > 0).then(|| self.decode_tokens as f64 * 1000.0 / self.decode_ms)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BackendEvent {
    Delta { channel: Channel, text: String },
    ToolCall(ToolCall),
    Done { usage: Usage, timings: Timings, finish_reason: Option<String> },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthInfo {
    pub ok: bool,
    pub models: Vec<String>,
    pub model_available: bool,
    /// Context the model is loaded with, when the server reports it.
    #[serde(default)]
    pub loaded_context: Option<u64>,
}

#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    #[error("cannot reach backend at {url}: {source}")]
    Connect { url: String, source: reqwest::Error },
    #[error("backend returned HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("stream error: {0}")]
    Stream(String),
    #[error("model server: {0}")]
    Server(String),
    #[error("bad response: {0}")]
    Decode(String),
}
