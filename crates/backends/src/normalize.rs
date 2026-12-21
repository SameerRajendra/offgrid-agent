//! Turns OpenAI-compatible streaming chunks into [`BackendEvent`]s.
//!
//! Handles the shapes local servers actually send:
//! * reasoning in `delta.reasoning_content` or `delta.reasoning` (LM Studio, llama-server),
//! * reasoning inline as `<think>…</think>` inside `delta.content`,
//! * tool calls streamed as `delta.tool_calls` fragments, accumulated by index,
//! * tool calls the server did not parse, left in the content as
//!   `<tool_call>{json}</tool_call>` or `<tool_call><function=…><parameter=…>…</tool_call>`,
//! * a final `usage` chunk and llama-server's `timings` object.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::types::{BackendEvent, Channel, ToolCall, Usage};

const TAG_THINK_OPEN: &str = "<think>";
const TAG_THINK_CLOSE: &str = "</think>";
const TAG_TOOL_OPEN: &str = "<tool_call>";
const TAG_TOOL_CLOSE: &str = "</tool_call>";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Answer,
    Think,
    ToolRaw,
}

#[derive(Debug, PartialEq)]
pub enum Piece {
    Text(Channel, String),
    RawToolCall(String),
}

/// Streaming splitter for `delta.content`: separates inline thinking and raw tool
/// calls from answer text, holding back a possible partial tag at a chunk boundary.
#[derive(Debug)]
pub struct ContentSplitter {
    mode: Mode,
    buf: String,
    raw: String,
}

impl Default for ContentSplitter {
    fn default() -> Self {
        Self { mode: Mode::Answer, buf: String::new(), raw: String::new() }
    }
}

impl ContentSplitter {
    fn tags(&self) -> &'static [&'static str] {
        match self.mode {
            Mode::Answer => &[TAG_THINK_OPEN, TAG_THINK_CLOSE, TAG_TOOL_OPEN],
            Mode::Think => &[TAG_THINK_CLOSE],
            Mode::ToolRaw => &[TAG_TOOL_CLOSE],
        }
    }

    fn emit(&mut self, text: &str, out: &mut Vec<Piece>) {
        if text.is_empty() {
            return;
        }
        match self.mode {
            Mode::Answer => push_text(out, Channel::Answer, text),
            Mode::Think => push_text(out, Channel::Thinking, text),
            Mode::ToolRaw => self.raw.push_str(text),
        }
    }

    pub fn push(&mut self, s: &str) -> Vec<Piece> {
        self.buf.push_str(s);
        let mut out = Vec::new();
        loop {
            let tags = self.tags();
            let found = tags
                .iter()
                .filter_map(|t| self.buf.find(t).map(|p| (p, *t)))
                .min_by_key(|(p, _)| *p);
            if let Some((pos, tag)) = found {
                let before = self.buf[..pos].to_string();
                self.emit(&before, &mut out);
                self.buf.drain(..pos + tag.len());
                match (self.mode, tag) {
                    (Mode::Answer, TAG_THINK_OPEN) => self.mode = Mode::Think,
                    (Mode::Answer, TAG_TOOL_OPEN) => self.mode = Mode::ToolRaw,
                    (Mode::Think, TAG_THINK_CLOSE) => self.mode = Mode::Answer,
                    (Mode::ToolRaw, TAG_TOOL_CLOSE) => {
                        if inside_json_string(&self.raw) {
                            self.raw.push_str(tag);
                        } else {
                            out.push(Piece::RawToolCall(std::mem::take(&mut self.raw)));
                            self.mode = Mode::Answer;
                        }
                    }
                    // A stray `</think>` in answer mode (template opened the block): drop it.
                    _ => {}
                }
                continue;
            }
            let keep = partial_tag_suffix(&self.buf, tags);
            let cut = self.buf.len() - keep;
            let emit_now = self.buf[..cut].to_string();
            self.emit(&emit_now, &mut out);
            self.buf.drain(..cut);
            break;
        }
        out
    }

    pub fn finish(&mut self) -> Vec<Piece> {
        let mut out = Vec::new();
        let rest = std::mem::take(&mut self.buf);
        self.emit(&rest, &mut out);
        if self.mode == Mode::ToolRaw && !self.raw.trim().is_empty() {
            out.push(Piece::RawToolCall(std::mem::take(&mut self.raw)));
        }
        self.mode = Mode::Answer;
        out
    }
}

/// True when `raw` looks like a JSON object whose quotes are currently inside
/// a string literal (so a `</tool_call>` appearing there is data, not a closing tag).
fn inside_json_string(raw: &str) -> bool {
    let trimmed = raw.trim_start();
    if !trimmed.starts_with('{') {
        return false;
    }
    let mut in_str = false;
    let mut esc = false;
    for ch in trimmed.chars() {
        if in_str {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_str = false;
            }
        } else if ch == '"' {
            in_str = true;
        }
    }
    in_str
}

fn push_text(out: &mut Vec<Piece>, ch: Channel, text: &str) {
    if let Some(Piece::Text(last_ch, last)) = out.last_mut()
        && *last_ch == ch {
            last.push_str(text);
            return;
        }
    out.push(Piece::Text(ch, text.to_string()));
}

/// Length of the longest suffix of `buf` that is a proper prefix of one of `tags`.
fn partial_tag_suffix(buf: &str, tags: &[&str]) -> usize {
    let max = tags.iter().map(|t| t.len() - 1).max().unwrap_or(0).min(buf.len());
    (1..=max)
        .rev()
        .find(|&k| {
            let start = buf.len() - k;
            buf.is_char_boundary(start) && tags.iter().any(|t| t.starts_with(&buf[start..]))
        })
        .unwrap_or(0)
}

/// Parses a tool call the server left in the text. Accepts Hermes-style JSON
/// (`{"name": …, "arguments": {…}}`) and Qwen XML-style
/// (`<function=name><parameter=key>value</parameter></function>`).
pub fn parse_raw_tool_call(raw: &str) -> Option<(String, Value)> {
    let raw = raw.trim();
    if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw) {
        let name = obj.get("name")?.as_str()?.to_string();
        let args = obj.get("arguments").or_else(|| obj.get("parameters")).cloned().unwrap_or(Value::Object(Map::new()));
        let args = match args {
            Value::String(s) => serde_json::from_str(&s).unwrap_or(Value::String(s)),
            other => other,
        };
        return Some((name, args));
    }
    let start = raw.find("<function=")? + "<function=".len();
    let end = start + raw[start..].find('>')?;
    let name = raw[start..end].trim().to_string();
    let mut args = Map::new();
    let mut rest = &raw[end + 1..];
    while let Some(p) = rest.find("<parameter=") {
        let ks = p + "<parameter=".len();
        let Some(ke) = rest[ks..].find('>').map(|i| ks + i) else { break };
        let key = rest[ks..ke].trim().to_string();
        let vs = ke + 1;
        let ve = rest[vs..].find("</parameter>").map(|i| vs + i).unwrap_or(rest.len());
        let val = rest[vs..ve].strip_prefix('\n').unwrap_or(&rest[vs..ve]);
        let val = val.strip_suffix('\n').unwrap_or(val);
        args.insert(key, coerce_param(val));
        rest = &rest[(ve + "</parameter>".len()).min(rest.len())..];
    }
    (!name.is_empty()).then_some((name, Value::Object(args)))
}

fn coerce_param(v: &str) -> Value {
    let t = v.trim();
    let looks_json = t.starts_with('{') || t.starts_with('[') || t == "true" || t == "false" || t == "null" || t.parse::<f64>().is_ok();
    if looks_json
        && let Ok(parsed) = serde_json::from_str(t) {
            return parsed;
        }
    Value::String(v.to_string())
}

/// Parses tool-call argument text; never fails, records the error instead.
pub fn parse_args(text: &str) -> (Value, Option<String>) {
    if text.trim().is_empty() {
        return (Value::Object(Map::new()), None);
    }
    match serde_json::from_str::<Value>(text) {
        Ok(v @ Value::Object(_)) => (v, None),
        Ok(other) => (other, Some("arguments must be a JSON object".into())),
        Err(e) => (Value::String(text.to_string()), Some(format!("arguments are not valid JSON: {e}"))),
    }
}

#[derive(Debug, Default)]
struct PartialCall {
    id: Option<String>,
    name: String,
    args: String,
}

/// llama-server's per-request timings, mapped to neutral names.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ServerTimings {
    pub fresh_prompt_tokens: u64,
    pub cached_tokens: u64,
    pub prefill_ms: f64,
    pub decode_tokens: u64,
    pub decode_ms: f64,
}

impl ServerTimings {
    fn from_value(v: &Value) -> Option<Self> {
        let f = |k: &str| v.get(k).and_then(Value::as_f64);
        let prefill_ms = f("prompt_ms")?;
        Some(Self {
            fresh_prompt_tokens: f("prompt_n").unwrap_or(0.0) as u64,
            cached_tokens: f("cache_n").unwrap_or(0.0) as u64,
            prefill_ms,
            decode_tokens: f("predicted_n").unwrap_or(0.0) as u64,
            decode_ms: f("predicted_ms").unwrap_or(0.0),
        })
    }
}

#[derive(Debug, Default)]
pub struct FinishInfo {
    pub usage: Usage,
    pub server_timings: Option<ServerTimings>,
    pub finish_reason: Option<String>,
}

#[derive(Debug, Default)]
pub struct StreamNormalizer {
    splitter: ContentSplitter,
    calls: BTreeMap<u64, PartialCall>,
    raw_calls: usize,
    usage: Option<Usage>,
    timings: Option<ServerTimings>,
    finish_reason: Option<String>,
    saw_output: bool,
}

impl StreamNormalizer {
    pub fn new() -> Self {
        Self::default()
    }

    /// True once any model output (text, thinking or a tool-call fragment) arrived.
    pub fn saw_output(&self) -> bool {
        self.saw_output
    }

    /// True once the server sent a `finish_reason`.
    pub fn saw_finish_reason(&self) -> bool {
        self.finish_reason.is_some()
    }

    fn pieces_to_events(&mut self, pieces: Vec<Piece>, out: &mut Vec<BackendEvent>) {
        for p in pieces {
            match p {
                Piece::Text(channel, text) => out.push(BackendEvent::Delta { channel, text }),
                Piece::RawToolCall(raw) => {
                    self.raw_calls += 1;
                    let id = format!("call_raw_{}", self.raw_calls);
                    let call = match parse_raw_tool_call(&raw) {
                        Some((name, args)) => ToolCall { id, name, args, args_error: None },
                        None => ToolCall {
                            id,
                            name: String::new(),
                            args: Value::String(raw),
                            args_error: Some("could not parse <tool_call> block".into()),
                        },
                    };
                    out.push(BackendEvent::ToolCall(call));
                }
            }
        }
    }

    pub fn push_chunk(&mut self, v: &Value) -> Result<Vec<BackendEvent>, String> {
        if let Some(err) = v.get("error") {
            let msg = err.get("message").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| err.to_string());
            return Err(msg);
        }
        let mut out = Vec::new();
        if let Some(choice) = v.get("choices").and_then(Value::as_array).and_then(|c| c.first()) {
            if let Some(delta) = choice.get("delta") {
                for key in ["reasoning_content", "reasoning"] {
                    if let Some(t) = delta.get(key).and_then(Value::as_str)
                        && !t.is_empty() {
                            self.saw_output = true;
                            out.push(BackendEvent::Delta { channel: Channel::Thinking, text: t.to_string() });
                        }
                }
                if let Some(t) = delta.get("content").and_then(Value::as_str)
                    && !t.is_empty() {
                        self.saw_output = true;
                        let pieces = self.splitter.push(t);
                        self.pieces_to_events(pieces, &mut out);
                    }
                if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                    self.saw_output = true;
                    for (pos, c) in calls.iter().enumerate() {
                        let idx = c.get("index").and_then(Value::as_u64).unwrap_or(pos as u64);
                        let entry = self.calls.entry(idx).or_default();
                        if let Some(id) = c.get("id").and_then(Value::as_str)
                            && !id.is_empty() {
                                entry.id = Some(id.to_string());
                            }
                        if let Some(f) = c.get("function") {
                            if let Some(n) = f.get("name").and_then(Value::as_str) {
                                entry.name.push_str(n);
                            }
                            if let Some(a) = f.get("arguments").and_then(Value::as_str) {
                                entry.args.push_str(a);
                            }
                        }
                    }
                }
            }
            if let Some(fr) = choice.get("finish_reason").and_then(Value::as_str) {
                self.finish_reason = Some(fr.to_string());
            }
        }
        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
            let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
            self.usage = Some(Usage {
                prompt_tokens: n("prompt_tokens"),
                completion_tokens: n("completion_tokens"),
                cached_tokens: u.pointer("/prompt_tokens_details/cached_tokens").and_then(Value::as_u64),
            });
        }
        if let Some(t) = v.get("timings").and_then(ServerTimings::from_value) {
            self.timings = Some(t);
        }
        Ok(out)
    }

    /// Flushes held-back text and emits the accumulated tool calls.
    pub fn finish(&mut self) -> (Vec<BackendEvent>, FinishInfo) {
        let mut out = Vec::new();
        let pieces = self.splitter.finish();
        self.pieces_to_events(pieces, &mut out);
        for (idx, pc) in std::mem::take(&mut self.calls) {
            let (args, args_error) = parse_args(&pc.args);
            out.push(BackendEvent::ToolCall(ToolCall {
                id: pc.id.unwrap_or_else(|| format!("call_{idx}")),
                name: pc.name,
                args,
                args_error,
            }));
        }
        let mut usage = self.usage.take().unwrap_or_default();
        if let Some(t) = &self.timings
            && usage.cached_tokens.is_none() {
                usage.cached_tokens = Some(t.cached_tokens);
            }
        (out, FinishInfo { usage, server_timings: self.timings.take(), finish_reason: self.finish_reason.take() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn text_of(events: &[BackendEvent], ch: Channel) -> String {
        events
            .iter()
            .filter_map(|e| match e {
                BackendEvent::Delta { channel, text } if *channel == ch => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn run(chunks: &[Value]) -> (Vec<BackendEvent>, FinishInfo) {
        let mut n = StreamNormalizer::new();
        let mut ev = Vec::new();
        for c in chunks {
            ev.extend(n.push_chunk(c).unwrap());
        }
        let (rest, info) = n.finish();
        ev.extend(rest);
        (ev, info)
    }

    fn content(t: &str) -> Value {
        json!({"choices":[{"index":0,"delta":{"content":t},"finish_reason":null}]})
    }

    #[test]
    fn plain_answer_and_usage() {
        let (ev, info) = run(&[
            content("Hello"),
            content(" world"),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}}),
        ]);
        assert_eq!(text_of(&ev, Channel::Answer), "Hello world");
        assert_eq!(info.usage.prompt_tokens, 10);
        assert_eq!(info.finish_reason.as_deref(), Some("stop"));
    }

    #[test]
    fn reasoning_field_goes_to_thinking() {
        let (ev, _) = run(&[
            json!({"choices":[{"delta":{"reasoning_content":"let me think"}}]}),
            json!({"choices":[{"delta":{"reasoning":" more"}}]}),
            content("answer"),
        ]);
        assert_eq!(text_of(&ev, Channel::Thinking), "let me think more");
        assert_eq!(text_of(&ev, Channel::Answer), "answer");
    }

    #[test]
    fn inline_think_tags_split_across_chunks() {
        let (ev, _) = run(&[content("<thi"), content("nk>plan it</th"), content("ink>\n\nDone <"), content("b>")]);
        assert_eq!(text_of(&ev, Channel::Thinking), "plan it");
        assert_eq!(text_of(&ev, Channel::Answer), "\n\nDone <b>");
    }

    #[test]
    fn fragmented_tool_calls_by_index() {
        let tc = |v: Value| json!({"choices":[{"delta":{"tool_calls":[v]}}]});
        let (ev, info) = run(&[
            tc(json!({"index":0,"id":"call_a","type":"function","function":{"name":"fs_list","arguments":""}})),
            tc(json!({"index":0,"function":{"arguments":"{\"path\":"}})),
            tc(json!({"index":1,"id":"call_b","function":{"name":"fs_read","arguments":"{\"path\":\"README.md\"}"}})),
            tc(json!({"index":0,"function":{"arguments":"\".\"}"}})),
            json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
        ]);
        let calls: Vec<_> = ev.iter().filter_map(|e| if let BackendEvent::ToolCall(c) = e { Some(c) } else { None }).collect();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "call_a");
        assert_eq!(calls[0].name, "fs_list");
        assert_eq!(calls[0].args, json!({"path":"."}));
        assert_eq!(calls[1].args, json!({"path":"README.md"}));
        assert_eq!(info.finish_reason.as_deref(), Some("tool_calls"));
    }

    #[test]
    fn bad_tool_args_are_reported_not_dropped() {
        let (ev, _) = run(&[json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"x","function":{"name":"fs_read","arguments":"{path: oops"}}]}}]})]);
        let BackendEvent::ToolCall(c) = &ev[0] else { panic!() };
        assert!(c.args_error.is_some());
    }

    #[test]
    fn raw_json_tool_call_fallback() {
        let (ev, _) = run(&[
            content("Let me look.\n<tool_"),
            content("call>\n{\"name\": \"fs_list\", \"arguments\": {\"path\": \".\"}}\n</tool_call>"),
        ]);
        assert_eq!(text_of(&ev, Channel::Answer), "Let me look.\n");
        let BackendEvent::ToolCall(c) = ev.last().unwrap() else { panic!() };
        assert_eq!(c.name, "fs_list");
        assert_eq!(c.args, json!({"path":"."}));
        assert!(c.id.starts_with("call_raw_"));
    }

    #[test]
    fn raw_json_tool_call_with_embedded_close_tag() {
        let (ev, _) = run(&[content(r#"<tool_call>{"name":"fs_write","arguments":{"path":"a.md","content":"example </tool_call> end"}}</tool_call>"#)]);
        let BackendEvent::ToolCall(c) = ev.last().unwrap() else { panic!() };
        assert_eq!(c.name, "fs_write");
        assert_eq!(c.args["content"], "example </tool_call> end");
    }

    #[test]
    fn raw_xml_tool_call_fallback() {
        let raw = "<tool_call>\n<function=fs_read>\n<parameter=path>\nREADME.md\n</parameter>\n<parameter=max_lines>\n50\n</parameter>\n</function>\n</tool_call>";
        let (ev, _) = run(&[content(raw)]);
        let BackendEvent::ToolCall(c) = ev.last().unwrap() else { panic!() };
        assert_eq!(c.name, "fs_read");
        assert_eq!(c.args, json!({"path":"README.md","max_lines":50}));
    }

    #[test]
    fn llama_server_timings_mapped() {
        let (_, info) = run(&[json!({"choices":[{"delta":{},"finish_reason":"stop"}],
            "timings":{"cache_n":900,"prompt_n":100,"prompt_ms":50.0,"predicted_n":40,"predicted_ms":1000.0}})]);
        let t = info.server_timings.unwrap();
        assert_eq!(t.cached_tokens, 900);
        assert_eq!(t.decode_tokens, 40);
        assert_eq!(info.usage.cached_tokens, Some(900));
    }

    #[test]
    fn server_error_chunk_is_an_error() {
        let mut n = StreamNormalizer::new();
        assert!(n.push_chunk(&json!({"error":{"message":"model not loaded"}})).is_err());
    }
}
