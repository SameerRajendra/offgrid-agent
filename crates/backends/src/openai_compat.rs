//! `LlamaServerBackend`: OpenAI-compatible `/v1/chat/completions` streaming.
//! Works against llama-server and LM Studio's local server.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use eventsource_stream::Eventsource;
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::normalize::StreamNormalizer;
use crate::types::*;
use crate::Backend;

#[derive(Debug, Clone)]
pub struct LlamaServerConfig {
    /// Backend id shown in traces, e.g. "lmstudio" or "llama-server".
    pub id: String,
    /// Base URL including `/v1`, e.g. `http://127.0.0.1:1234/v1`.
    pub base_url: String,
    pub model: String,
    /// Send `chat_template_kwargs.enable_thinking` (llama-server honours it).
    pub send_chat_template_kwargs: bool,
}

/// How long to wait for a connection to a server on this machine. One that runs
/// accepts within a millisecond, even while it is busy; without a limit Windows
/// takes 2 s to report that nothing listens on a port.
pub(crate) const LOCAL_CONNECT: Duration = Duration::from_millis(300);

pub struct LlamaServerBackend {
    cfg: LlamaServerConfig,
    client: reqwest::Client,
}

impl LlamaServerBackend {
    pub fn new(cfg: LlamaServerConfig) -> Self {
        let local = reqwest::Url::parse(&cfg.base_url).is_ok_and(|u| matches!(u.host_str(), Some("127.0.0.1" | "localhost")));
        let client = reqwest::Client::builder()
            .connect_timeout(if local { LOCAL_CONNECT } else { Duration::from_secs(5) })
            .build()
            .expect("reqwest client");
        Self { cfg, client }
    }

    fn url(&self, path: &str) -> String {
        format!("{}/{}", self.cfg.base_url.trim_end_matches('/'), path.trim_start_matches('/'))
    }

    pub fn build_body(&self, req: &ChatRequest) -> Value {
        let messages: Vec<Value> = req.messages.iter().map(message_to_wire).collect();
        let mut body = json!({
            "model": self.cfg.model,
            "messages": messages,
            "stream": true,
            "stream_options": { "include_usage": true },
        });
        let s = &req.sampling;
        if let Some(t) = s.temperature {
            body["temperature"] = json!(t);
        }
        if let Some(p) = s.top_p {
            body["top_p"] = json!(p);
        }
        if let Some(k) = s.top_k {
            body["top_k"] = json!(k);
        }
        if let Some(m) = s.max_tokens {
            body["max_tokens"] = json!(m);
        }
        if !req.tools.is_empty() {
            body["tools"] = Value::Array(
                req.tools
                    .iter()
                    .map(|t| json!({"type":"function","function":{"name":t.name,"description":t.description,"parameters":t.parameters}}))
                    .collect(),
            );
            if req.no_tool_calls {
                body["tool_choice"] = json!("none");
            }
        }
        if self.cfg.send_chat_template_kwargs {
            body["chat_template_kwargs"] = json!({ "enable_thinking": s.thinking });
        }
        if !s.thinking {
            // LM Studio ignores enable_thinking but honours reasoning_effort "none".
            body["reasoning_effort"] = json!("none");
        }
        if let Some(schema) = &req.json_schema {
            body["response_format"] = json!({ "type": "json_schema", "json_schema": { "name": "answer", "strict": true, "schema": schema } });
        }
        body
    }
}

/// Converts a neutral message to the OpenAI wire shape.
pub fn message_to_wire(m: &ChatMessage) -> Value {
    let role = serde_json::to_value(m.role).unwrap();
    let mut v = json!({ "role": role });
    match m.role {
        Role::Assistant => {
            v["content"] = m.content.clone().map(Value::String).unwrap_or(Value::Null);
            if !m.tool_calls.is_empty() {
                v["tool_calls"] = Value::Array(
                    m.tool_calls
                        .iter()
                        .map(|c| {
                            let args = match &c.args {
                                // Arguments that never parsed (cut off at max_tokens) are kept as
                                // raw text. Servers parse this field to render the chat template
                                // and answer 500 to broken JSON, so send an empty object; the
                                // tool result that follows says what went wrong.
                                Value::String(s) if !serde_json::from_str::<Value>(s).is_ok_and(|v| v.is_object()) => "{}".to_string(),
                                Value::String(s) => s.clone(),
                                other => other.to_string(),
                            };
                            json!({"id": c.id, "type": "function", "function": {"name": c.name, "arguments": args}})
                        })
                        .collect(),
                );
            }
        }
        Role::Tool => {
            v["content"] = json!(m.content.clone().unwrap_or_default());
            v["tool_call_id"] = json!(m.tool_call_id.clone().unwrap_or_default());
        }
        _ => v["content"] = json!(m.content.clone().unwrap_or_default()),
    }
    v
}

#[async_trait]
impl Backend for LlamaServerBackend {
    fn id(&self) -> &str {
        &self.cfg.id
    }

    fn model_id(&self) -> &str {
        &self.cfg.model
    }

    async fn health(&self) -> Result<HealthInfo, BackendError> {
        let url = self.url("models");
        let resp = self.client.get(&url).timeout(Duration::from_secs(5)).send().await.map_err(|source| BackendError::Connect { url: url.clone(), source })?;
        let status = resp.status();
        if !status.is_success() {
            return Err(BackendError::Http { status: status.as_u16(), body: resp.text().await.unwrap_or_default() });
        }
        let v: Value = resp.json().await.map_err(|e| BackendError::Decode(e.to_string()))?;
        let models: Vec<String> = v
            .get("data")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_string)).collect())
            .unwrap_or_default();
        let model_available = models.iter().any(|m| m == &self.cfg.model);
        let loaded_context = if model_available { self.loaded_context().await } else { None };
        Ok(HealthInfo { ok: true, models, model_available, loaded_context })
    }

    async fn loaded_context(&self) -> Option<u64> {
        // The server root, without the OpenAI-style /v1.
        let base = self.cfg.base_url.trim_end_matches('/');
        let root = base.strip_suffix("/v1").unwrap_or(base);
        // Outer None: nothing answers there, so asking again is a waste of time.
        let get = |url: String| async move {
            let r = match self.client.get(&url).timeout(Duration::from_secs(3)).send().await {
                Err(e) if e.is_connect() => return None,
                r => r.ok().filter(|r| r.status().is_success()),
            };
            Some(match r {
                Some(r) => r.json::<Value>().await.ok(),
                None => None,
            })
        };
        // LM Studio: /api/v0/models/<id> has loaded_context_length while loaded.
        if let Some(v) = get(format!("{root}/api/v0/models/{}", self.cfg.model)).await?
            && let Some(n) = v.get("loaded_context_length").and_then(Value::as_u64)
        {
            return Some(n);
        }
        // llama-server: /props has the slot context size.
        let v = get(format!("{root}/props")).await??;
        v.pointer("/default_generation_settings/n_ctx").or_else(|| v.get("n_ctx")).and_then(Value::as_u64)
    }

    async fn chat_stream(&self, req: ChatRequest) -> Result<BoxStream<'static, Result<BackendEvent, BackendError>>, BackendError> {
        let url = self.url("chat/completions");
        let body = self.build_body(&req);
        tracing::debug!(target: "backend", %url, "chat_stream request");
        let started = Instant::now();
        let resp = self.client.post(&url).json(&body).send().await.map_err(|source| BackendError::Connect { url: url.clone(), source })?;
        let status = resp.status();
        if !status.is_success() {
            return Err(BackendError::Http { status: status.as_u16(), body: resp.text().await.unwrap_or_default() });
        }

        // A task drives the HTTP stream; dropping the returned stream closes the
        // channel, the task exits, and the connection is closed (server stops generating).
        const CHUNK_TIMEOUT: Duration = Duration::from_secs(300);
        let (tx, mut rx) = mpsc::channel::<Result<BackendEvent, BackendError>>(256);
        tokio::spawn(async move {
            let mut sse = resp.bytes_stream().eventsource();
            let mut norm = StreamNormalizer::new();
            let mut ttft: Option<Instant> = None;
            let mut saw_done = false;
            loop {
                let item = tokio::select! {
                    biased;
                    _ = tx.closed() => return,
                    r = tokio::time::timeout(CHUNK_TIMEOUT, sse.next()) => match r {
                        Ok(Some(item)) => item,
                        Ok(None) => break,
                        Err(_) => {
                            let _ = tx.send(Err(BackendError::Stream(format!("no data from server for {} s", CHUNK_TIMEOUT.as_secs())))).await;
                            return;
                        }
                    },
                };
                let ev = match item {
                    Ok(ev) => ev,
                    Err(e) => {
                        let _ = tx.send(Err(BackendError::Stream(e.to_string()))).await;
                        return;
                    }
                };
                let data = ev.data.trim();
                if data.is_empty() {
                    continue;
                }
                if data == "[DONE]" {
                    saw_done = true;
                    break;
                }
                let chunk: Value = match serde_json::from_str(data) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = tx.send(Err(BackendError::Decode(format!("{e}: {data}")))).await;
                        return;
                    }
                };
                match norm.push_chunk(&chunk) {
                    Ok(events) => {
                        if ttft.is_none() && norm.saw_output() {
                            ttft = Some(Instant::now());
                        }
                        for e in events {
                            if tx.send(Ok(e)).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(msg) => {
                        let _ = tx.send(Err(BackendError::Stream(msg))).await;
                        return;
                    }
                }
            }
            if !saw_done && !norm.saw_finish_reason() {
                let _ = tx.send(Err(BackendError::Stream("stream ended unexpectedly before [DONE]".into()))).await;
                return;
            }
            let end = Instant::now();
            let (events, info) = norm.finish();
            for e in events {
                if tx.send(Ok(e)).await.is_err() {
                    return;
                }
            }
            let ttft_ms = ttft.map(|t| (t - started).as_secs_f64() * 1000.0).unwrap_or(0.0);
            let total_ms = (end - started).as_secs_f64() * 1000.0;
            let timings = match &info.server_timings {
                Some(st) => Timings {
                    source: TimingSource::Server,
                    prompt_tokens: st.fresh_prompt_tokens + st.cached_tokens,
                    cached_tokens: Some(st.cached_tokens),
                    prefill_ms: st.prefill_ms,
                    decode_tokens: st.decode_tokens,
                    decode_ms: st.decode_ms,
                    ttft_ms,
                    total_ms,
                },
                None => Timings {
                    source: TimingSource::Wall,
                    prompt_tokens: info.usage.prompt_tokens,
                    cached_tokens: info.usage.cached_tokens,
                    prefill_ms: ttft_ms,
                    decode_tokens: info.usage.completion_tokens,
                    decode_ms: (total_ms - ttft_ms).max(0.0),
                    ttft_ms,
                    total_ms,
                },
            };
            let _ = tx.send(Ok(BackendEvent::Done { usage: info.usage, timings, finish_reason: info.finish_reason })).await;
        });

        Ok(futures::stream::poll_fn(move |cx| rx.poll_recv(cx)).boxed())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cut_off_arguments_are_sent_as_valid_json() {
        let raw = r#"{"code":"import re\nx = 1"#;
        let call = ToolCall { id: "c1".into(), name: "python".into(), args: Value::String(raw.into()), args_error: Some("EOF".into()) };
        let v = message_to_wire(&ChatMessage::assistant(None, vec![call]));
        assert_eq!(v["tool_calls"][0]["function"]["arguments"], "{}");
    }

    #[test]
    fn wire_format_for_tool_round_trip() {
        let call = ToolCall { id: "c1".into(), name: "fs_list".into(), args: json!({"path":"."}), args_error: None };
        let a = message_to_wire(&ChatMessage::assistant(None, vec![call]));
        assert_eq!(a["content"], Value::Null);
        assert_eq!(a["tool_calls"][0]["function"]["arguments"], json!("{\"path\":\".\"}"));
        let t = message_to_wire(&ChatMessage::tool("c1", "ok"));
        assert_eq!(t, json!({"role":"tool","content":"ok","tool_call_id":"c1"}));
    }

    #[test]
    fn body_has_tools_and_thinking_flag() {
        let b = LlamaServerBackend::new(LlamaServerConfig {
            id: "t".into(),
            base_url: "http://x/v1".into(),
            model: "m".into(),
            send_chat_template_kwargs: true,
        });
        let req = ChatRequest {
            messages: vec![ChatMessage::user("hi")],
            tools: vec![ToolSpec { name: "fs_list".into(), description: "d".into(), parameters: json!({"type":"object"}) }],
            sampling: SamplingProfile::default(),
            json_schema: Some(json!({"type": "object"})),
            no_tool_calls: true,
        };
        let body = b.build_body(&req);
        assert_eq!(body["tools"][0]["function"]["name"], "fs_list");
        assert_eq!(body["tool_choice"], "none");
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], false);
        assert_eq!(body["reasoning_effort"], "none");
        assert_eq!(body["stream"], true);
        assert_eq!(body["response_format"]["json_schema"]["schema"]["type"], "object");
    }
}
