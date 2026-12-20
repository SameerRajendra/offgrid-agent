//! The agent loop: a state machine
//! `Idle → Generating → ToolCallParsed → AwaitingApproval → ExecutingTool → Appending → Generating …`
//! ending in `Done`, `Error` or `Cancelled`, bounded by a step cap and a cancellation token.

use std::sync::Arc;
use std::time::Instant;

use backends::{Backend, BackendEvent, Channel, ChatMessage, ChatRequest, SamplingProfile, Timings, ToolCall, Usage};
use chrono::Utc;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;
use tools::util::truncate_head_tail;
use tools::{AllowedRoots, RiskTier, SandboxConfig, ToolCtx, ToolRegistry, ToolResult};

use crate::approver::{ApprovalRequest, Approver, Decision};
use crate::events::{AgentEvent, RunStatus, StepMetrics};
use crate::prompt::{PromptBuilder, wrap_tool_output};
use crate::trace::{TraceRecord, TraceWriter};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LoopState {
    Idle,
    Generating,
    ToolCallParsed,
    AwaitingApproval,
    ExecutingTool,
    Appending,
    Done,
    Error,
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct LoopSettings {
    pub step_cap: u32,
    pub max_tool_output_chars: usize,
    pub auto_approve_writes: bool,
    pub profile: SamplingProfile,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub history: Vec<ChatMessage>,
}

impl Session {
    pub fn new() -> Self {
        Self { id: format!("s_{}", short_id()), history: Vec::new() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSummary {
    pub run_id: String,
    pub status: RunStatus,
    pub steps: u32,
    pub total_tokens: u64,
    pub answer: String,
    pub error: Option<String>,
}

pub fn new_run_id() -> String {
    format!("r_{}", short_id())
}

pub fn short_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_string()
}

pub struct Agent {
    pub backend: Arc<dyn Backend>,
    pub tools: Arc<ToolRegistry>,
    pub prompt: Arc<PromptBuilder>,
    pub approver: Arc<dyn Approver>,
    pub trace: Option<Arc<TraceWriter>>,
    pub roots: Arc<AllowedRoots>,
    pub sandbox: SandboxConfig,
    pub settings: LoopSettings,
}

struct StepOutput {
    answer: String,
    thinking: String,
    calls: Vec<ToolCall>,
    usage: Usage,
    timings: Timings,
}

enum StepError {
    Cancelled,
    Backend(String),
}

struct Run<'a> {
    run_id: String,
    session_id: String,
    events: &'a UnboundedSender<AgentEvent>,
    state: LoopState,
}

impl Run<'_> {
    fn emit(&self, e: AgentEvent) {
        let _ = self.events.send(e);
    }
    fn to(&mut self, s: LoopState) {
        tracing::trace!(run = %self.run_id, from = ?self.state, to = ?s, "state");
        self.state = s;
    }
}

impl Agent {
    fn needs_approval(&self, risk: RiskTier) -> bool {
        match risk {
            RiskTier::Read => false,
            RiskTier::Write => !self.settings.auto_approve_writes,
            RiskTier::Dangerous => true,
        }
    }

    /// Runs one user turn to completion. Appends the user turn, assistant turns
    /// and tool results to `session.history`.
    pub async fn run(&self, session: &mut Session, user_text: &str, events: &UnboundedSender<AgentEvent>, cancel: CancellationToken) -> RunSummary {
        self.run_with_id(new_run_id(), session, user_text, events, cancel).await
    }

    /// Like [`Agent::run`], with a run id chosen by the caller (so it can cancel by id).
    pub async fn run_with_id(&self, run_id: String, session: &mut Session, user_text: &str, events: &UnboundedSender<AgentEvent>, cancel: CancellationToken) -> RunSummary {
        let mut run = Run { run_id, session_id: session.id.clone(), events, state: LoopState::Idle };
        run.emit(AgentEvent::RunStarted { run_id: run.run_id.clone(), session_id: run.session_id.clone() });
        session.history.push(ChatMessage::user(user_text));

        let mut steps = 0u32;
        let mut total_tokens = 0u64;
        let mut last_answer = String::new();
        let (status, error) = loop {
            if cancel.is_cancelled() {
                break (RunStatus::Cancelled, None);
            }
            if steps >= self.settings.step_cap {
                break (RunStatus::StepCap, Some(format!("stopped after {steps} steps (step cap)")));
            }
            steps += 1;
            run.to(LoopState::Generating);
            run.emit(AgentEvent::StepStarted { run_id: run.run_id.clone(), step: steps });

            let req = ChatRequest { messages: self.prompt.build(&session.history), tools: self.prompt.tools().to_vec(), sampling: self.settings.profile.clone() };
            let out = match self.generate(req, &run, &cancel).await {
                Ok(o) => o,
                Err(StepError::Cancelled) => {
                    self.write_trace(&run, steps, &Timings::default(), None, 0, "cancelled");
                    break (RunStatus::Cancelled, None);
                }
                Err(StepError::Backend(msg)) => {
                    self.write_trace(&run, steps, &Timings::default(), None, 0, "error");
                    break (RunStatus::Error, Some(msg));
                }
            };
            total_tokens += out.usage.prompt_tokens + out.usage.completion_tokens;
            run.emit(AgentEvent::StepMetrics { run_id: run.run_id.clone(), step: steps, metrics: StepMetrics::from(&out.timings) });

            let mut answer = out.answer.trim().to_string();
            if out.calls.is_empty() && answer.is_empty() && !out.thinking.trim().is_empty() {
                // Some templates leave the final answer inside the thinking block
                // (no closing tag). Promote it so the run still ends with an answer.
                answer = out.thinking.trim().to_string();
                run.emit(AgentEvent::TokenDelta { run_id: run.run_id.clone(), channel: Channel::Answer, text: answer.clone() });
            }
            session.history.push(ChatMessage::assistant((!answer.is_empty()).then(|| answer.clone()), out.calls.clone()));
            if out.calls.is_empty() {
                last_answer = answer;
                self.write_trace(&run, steps, &out.timings, None, 0, "answer");
                break (RunStatus::Done, None);
            }

            let mut tool_ms = 0u64;
            let mut cancelled = false;
            for call in &out.calls {
                run.to(LoopState::ToolCallParsed);
                // `ms` is execution time only; time spent waiting for approval is excluded.
                let (result, ms) = self.handle_call(call, &mut run, &cancel).await;
                tool_ms += ms;
                run.to(LoopState::Appending);
                let (body, truncated) = truncate_head_tail(&result.content, self.settings.max_tool_output_chars);
                session.history.push(ChatMessage::tool(&call.id, wrap_tool_output(&call.name, &call.id, result.ok, &body)));
                run.emit(AgentEvent::ToolResult {
                    run_id: run.run_id.clone(),
                    call_id: call.id.clone(),
                    tool: call.name.clone(),
                    ok: result.ok,
                    summary: result.summary.clone(),
                    output: body,
                    truncated,
                    duration_ms: ms,
                });
                if cancel.is_cancelled() {
                    cancelled = true;
                    break;
                }
            }
            let names = out.calls.iter().map(|c| c.name.as_str()).collect::<Vec<_>>().join(",");
            self.write_trace(&run, steps, &out.timings, Some(names), tool_ms, if cancelled { "cancelled" } else { "tool_calls" });
            if cancelled {
                break (RunStatus::Cancelled, None);
            }
        };

        run.to(match status {
            RunStatus::Done | RunStatus::StepCap => LoopState::Done,
            RunStatus::Error => LoopState::Error,
            RunStatus::Cancelled => LoopState::Cancelled,
        });
        run.emit(AgentEvent::RunFinished { run_id: run.run_id.clone(), status, steps, total_tokens, error: error.clone() });
        RunSummary { run_id: run.run_id, status, steps, total_tokens, answer: last_answer, error }
    }

    async fn generate(&self, req: ChatRequest, run: &Run<'_>, cancel: &CancellationToken) -> Result<StepOutput, StepError> {
        let mut stream = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(StepError::Cancelled),
            s = self.backend.chat_stream(req) => s.map_err(|e| StepError::Backend(e.to_string()))?,
        };
        let mut answer = String::new();
        let mut thinking = String::new();
        let mut calls = Vec::new();
        loop {
            let item = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(StepError::Cancelled),
                item = stream.next() => item,
            };
            match item {
                None => return Err(StepError::Backend("stream ended without a final event".into())),
                Some(Err(e)) => return Err(StepError::Backend(e.to_string())),
                Some(Ok(BackendEvent::Delta { channel, text })) => {
                    match channel {
                        Channel::Answer => answer.push_str(&text),
                        Channel::Thinking => thinking.push_str(&text),
                    }
                    run.emit(AgentEvent::TokenDelta { run_id: run.run_id.clone(), channel, text });
                }
                Some(Ok(BackendEvent::ToolCall(c))) => calls.push(c),
                Some(Ok(BackendEvent::Done { usage, timings, .. })) => return Ok(StepOutput { answer, thinking, calls, usage, timings }),
            }
        }
    }

    async fn handle_call(&self, call: &ToolCall, run: &mut Run<'_>, cancel: &CancellationToken) -> (ToolResult, u64) {
        match self.check_call(call, run, cancel).await {
            Err(refused) => (refused, 0),
            Ok(tool) => {
                run.to(LoopState::ExecutingTool);
                let ctx = ToolCtx { roots: self.roots.clone(), sandbox: self.sandbox.clone(), cancel: cancel.child_token() };
                let started = Instant::now();
                let result = tool.execute(call.args.clone(), &ctx).await;
                (result, started.elapsed().as_millis() as u64)
            }
        }
    }

    /// Validates a call and gets approval when its tier needs it. `Err` is the
    /// result to send back to the model instead of running the tool.
    async fn check_call(&self, call: &ToolCall, run: &mut Run<'_>, cancel: &CancellationToken) -> Result<Arc<dyn tools::Tool>, ToolResult> {
        if call.name.is_empty() {
            return Err(ToolResult::err(format!(
                "could not parse your tool call ({}). Emit a valid tool call.",
                call.args_error.as_deref().unwrap_or("no tool name")
            )));
        }
        let Some(tool) = self.tools.get(&call.name) else {
            let have: Vec<_> = self.tools.iter().map(|t| t.name()).collect();
            return Err(ToolResult::err(format!("unknown tool {:?}; available: {}", call.name, have.join(", "))));
        };
        let risk = tool.risk();
        let needs_approval = self.needs_approval(risk);
        run.emit(AgentEvent::ToolCallStarted {
            run_id: run.run_id.clone(),
            call_id: call.id.clone(),
            tool: call.name.clone(),
            args: call.args.clone(),
            risk,
            needs_approval,
        });
        if let Some(err) = &call.args_error {
            return Err(ToolResult::err(format!("{err}. Retry the call with a valid JSON object.")));
        }
        if needs_approval {
            run.to(LoopState::AwaitingApproval);
            run.emit(AgentEvent::ToolCallProposed { run_id: run.run_id.clone(), call_id: call.id.clone(), tool: call.name.clone(), args: call.args.clone(), risk });
            let req = ApprovalRequest { run_id: run.run_id.clone(), call_id: call.id.clone(), tool: call.name.clone(), args: call.args.clone(), risk };
            let decision = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    self.approver.forget(&call.id);
                    return Err(ToolResult::err("cancelled by user before approval"));
                }
                d = self.approver.decide(req) => d,
            };
            if let Decision::Deny { reason } = decision {
                let why = reason.map(|r| format!(": {r}")).unwrap_or_default();
                return Err(ToolResult::err(format!("the user denied this {} call{why}. Do not retry it; continue without it or ask the user.", call.name)));
            }
        }
        Ok(tool)
    }

    fn write_trace(&self, run: &Run<'_>, step: u32, t: &Timings, tool: Option<String>, tool_ms: u64, outcome: &str) {
        let Some(tw) = &self.trace else { return };
        tw.write(&TraceRecord {
            ts: Utc::now(),
            run_id: run.run_id.clone(),
            session_id: run.session_id.clone(),
            step,
            backend: self.backend.id().to_string(),
            model: self.backend.model_id().to_string(),
            profile: self.settings.profile.name.clone(),
            thinking: self.settings.profile.thinking,
            prompt_tokens: t.prompt_tokens,
            cached_tokens: t.cached_tokens,
            prefill_ms: round1(t.prefill_ms),
            ttft_ms: round1(t.ttft_ms),
            decode_tokens: t.decode_tokens,
            decode_ms: round1(t.decode_ms),
            timing_source: t.source,
            tool,
            tool_ms,
            outcome: outcome.to_string(),
        });
    }
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approver::{AutoApprove, DenyAll};
    use async_trait::async_trait;
    use backends::{BackendError, HealthInfo};
    use futures::stream::BoxStream;
    use serde_json::{Value, json};
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::mpsc;
    use tools::Tool;

    /// Replays scripted steps; a step with `hang` yields its events then never finishes.
    struct Mock {
        steps: Mutex<VecDeque<(Vec<BackendEvent>, bool)>>,
        repeat_last: bool,
        requests: Mutex<Vec<ChatRequest>>,
    }

    impl Mock {
        fn new(steps: Vec<Vec<BackendEvent>>) -> Self {
            Self { steps: Mutex::new(steps.into_iter().map(|s| (s, false)).collect()), repeat_last: false, requests: Mutex::default() }
        }
    }

    fn done() -> BackendEvent {
        BackendEvent::Done {
            usage: Usage { prompt_tokens: 100, completion_tokens: 10, cached_tokens: Some(80) },
            timings: Timings { prompt_tokens: 100, cached_tokens: Some(80), prefill_ms: 20.0, decode_tokens: 10, decode_ms: 250.0, ..Default::default() },
            finish_reason: None,
        }
    }
    fn answer(t: &str) -> BackendEvent {
        BackendEvent::Delta { channel: Channel::Answer, text: t.into() }
    }
    fn call(id: &str, name: &str, args: Value) -> BackendEvent {
        BackendEvent::ToolCall(ToolCall { id: id.into(), name: name.into(), args, args_error: None })
    }

    #[async_trait]
    impl Backend for Mock {
        fn id(&self) -> &str {
            "mock"
        }
        fn model_id(&self) -> &str {
            "mock-model"
        }
        async fn chat_stream(&self, req: ChatRequest) -> Result<BoxStream<'static, Result<BackendEvent, BackendError>>, BackendError> {
            self.requests.lock().unwrap().push(req);
            let mut q = self.steps.lock().unwrap();
            let (evs, hang) = if self.repeat_last && q.len() == 1 { q.front().cloned().unwrap() } else { q.pop_front().expect("script exhausted") };
            let s = futures::stream::iter(evs.into_iter().map(Ok));
            Ok(if hang { s.chain(futures::stream::pending()).boxed() } else { s.boxed() })
        }
        async fn health(&self) -> Result<HealthInfo, BackendError> {
            Ok(HealthInfo { ok: true, models: vec![], model_available: true })
        }
    }

    struct Danger(Arc<AtomicBool>);
    #[async_trait]
    impl Tool for Danger {
        fn name(&self) -> &'static str {
            "danger"
        }
        fn description(&self) -> &'static str {
            "test"
        }
        fn parameters(&self) -> Value {
            json!({"type":"object"})
        }
        fn risk(&self) -> RiskTier {
            RiskTier::Dangerous
        }
        async fn execute(&self, _args: Value, _ctx: &ToolCtx) -> ToolResult {
            self.0.store(true, Ordering::SeqCst);
            ToolResult::ok("ran", "ran")
        }
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        traces: std::path::PathBuf,
        agent: Agent,
        mock: Arc<Mock>,
    }

    fn fixture(mock: Mock, approver: Arc<dyn Approver>, extra: Option<Arc<dyn Tool>>, step_cap: u32) -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("README.md"), "# Demo project\nIt prints hello.\n").unwrap();
        let mut reg = ToolRegistry::with_builtins();
        if let Some(t) = extra {
            reg.register(t);
        }
        let roots = Arc::new(AllowedRoots::new(&ws, &[], "/workspace").unwrap());
        let prompt = Arc::new(PromptBuilder::new("You are a test agent in {{workspace}}.", &[("workspace", "WS".into())], &reg));
        let traces = tmp.path().join("traces");
        let mock = Arc::new(mock);
        let agent = Agent {
            backend: mock.clone(),
            tools: Arc::new(reg),
            prompt,
            approver,
            trace: Some(Arc::new(TraceWriter::new(&traces).unwrap())),
            roots,
            sandbox: SandboxConfig::default(),
            settings: LoopSettings { step_cap, max_tool_output_chars: 4000, auto_approve_writes: false, profile: SamplingProfile::default() },
        };
        Fixture { _tmp: tmp, traces, agent, mock }
    }

    fn drain(rx: &mut mpsc::UnboundedReceiver<AgentEvent>) -> Vec<AgentEvent> {
        let mut v = vec![];
        while let Ok(e) = rx.try_recv() {
            v.push(e);
        }
        v
    }

    fn trace_lines(dir: &std::path::Path) -> Vec<Value> {
        let mut out = vec![];
        for f in std::fs::read_dir(dir).unwrap().flatten() {
            for l in std::fs::read_to_string(f.path()).unwrap().lines() {
                out.push(serde_json::from_str(l).unwrap());
            }
        }
        out
    }

    #[tokio::test]
    async fn tool_round_trip_then_answer() {
        let mock = Mock::new(vec![
            vec![answer("Looking."), call("c1", "fs_read", json!({"path":"README.md"})), done()],
            vec![answer("It is a demo that prints hello."), done()],
        ]);
        let f = fixture(mock, Arc::new(DenyAll), None, 8);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut s = Session::new();
        let r = f.agent.run(&mut s, "summarize the README", &tx, CancellationToken::new()).await;
        assert_eq!(r.status, RunStatus::Done);
        assert_eq!(r.steps, 2);
        assert_eq!(r.answer, "It is a demo that prints hello.");
        assert_eq!(r.total_tokens, 220);
        // history: user, assistant(tool call), tool, assistant(answer)
        assert_eq!(s.history.len(), 4);
        let tool_msg = s.history[2].content.as_deref().unwrap();
        assert!(tool_msg.starts_with("<tool_output tool=\"fs_read\""), "{tool_msg}");
        assert!(tool_msg.contains("# Demo project"));
        // second request carries the tool result after the stable prefix
        let reqs = f.mock.requests.lock().unwrap();
        assert_eq!(reqs[1].messages[0], reqs[0].messages[0]);
        assert_eq!(reqs[1].tools, reqs[0].tools);
        assert_eq!(reqs[1].messages.len(), 4);
        drop(reqs);
        let ev = drain(&mut rx);
        assert!(ev.iter().any(|e| matches!(e, AgentEvent::ToolResult { ok: true, tool, .. } if tool == "fs_read")));
        assert!(matches!(ev.last(), Some(AgentEvent::RunFinished { status: RunStatus::Done, .. })));
        let tr = trace_lines(&f.traces);
        assert_eq!(tr.len(), 2);
        assert_eq!(tr[0]["tool"], "fs_read");
        assert_eq!(tr[0]["outcome"], "tool_calls");
        assert_eq!(tr[0]["cached_tokens"], 80);
        assert_eq!(tr[1]["outcome"], "answer");
    }

    #[tokio::test]
    async fn answer_left_in_thinking_is_promoted() {
        let mock = Mock::new(vec![vec![BackendEvent::Delta { channel: Channel::Thinking, text: "The README says hi.".into() }, done()]]);
        let f = fixture(mock, Arc::new(DenyAll), None, 8);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut s = Session::new();
        let r = f.agent.run(&mut s, "x", &tx, CancellationToken::new()).await;
        assert_eq!(r.answer, "The README says hi.");
        assert_eq!(s.history[1].content.as_deref(), Some("The README says hi."));
        assert!(drain(&mut rx).iter().any(|e| matches!(e, AgentEvent::TokenDelta { channel: Channel::Answer, .. })));
    }

    #[tokio::test]
    async fn step_cap_stops_runaway_loops() {
        let mut mock = Mock::new(vec![vec![call("c", "fs_list", json!({})), done()]]);
        mock.repeat_last = true;
        let f = fixture(mock, Arc::new(DenyAll), None, 3);
        let (tx, _rx) = mpsc::unbounded_channel();
        let r = f.agent.run(&mut Session::new(), "loop", &tx, CancellationToken::new()).await;
        assert_eq!(r.status, RunStatus::StepCap);
        assert_eq!(r.steps, 3);
    }

    #[tokio::test]
    async fn cancel_mid_stream() {
        let mock = Mock::new(vec![]);
        mock.steps.lock().unwrap().push_back((vec![answer("partial")], true));
        let f = fixture(mock, Arc::new(DenyAll), None, 8);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            c2.cancel();
        });
        let r = tokio::time::timeout(std::time::Duration::from_secs(5), f.agent.run(&mut Session::new(), "hi", &tx, cancel)).await.expect("cancel must end the run");
        assert_eq!(r.status, RunStatus::Cancelled);
        let ev = drain(&mut rx);
        assert!(ev.iter().any(|e| matches!(e, AgentEvent::TokenDelta { text, .. } if text == "partial")));
        assert_eq!(trace_lines(&f.traces)[0]["outcome"], "cancelled");
    }

    #[tokio::test]
    async fn denied_dangerous_call_never_runs() {
        let ran = Arc::new(AtomicBool::new(false));
        let mock = Mock::new(vec![vec![call("d1", "danger", json!({})), done()], vec![answer("ok, skipped"), done()]]);
        let f = fixture(mock, Arc::new(DenyAll), Some(Arc::new(Danger(ran.clone()))), 8);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut s = Session::new();
        let r = f.agent.run(&mut s, "do it", &tx, CancellationToken::new()).await;
        assert_eq!(r.status, RunStatus::Done);
        assert!(!ran.load(Ordering::SeqCst));
        assert!(s.history[2].content.as_deref().unwrap().contains("denied"));
        let ev = drain(&mut rx);
        assert!(ev.iter().any(|e| matches!(e, AgentEvent::ToolCallProposed { call_id, .. } if call_id == "d1")));
    }

    #[tokio::test]
    async fn approved_dangerous_call_runs() {
        let ran = Arc::new(AtomicBool::new(false));
        let mock = Mock::new(vec![vec![call("d1", "danger", json!({})), done()], vec![answer("done"), done()]]);
        let f = fixture(mock, Arc::new(AutoApprove), Some(Arc::new(Danger(ran.clone()))), 8);
        let (tx, _rx) = mpsc::unbounded_channel();
        f.agent.run(&mut Session::new(), "do it", &tx, CancellationToken::new()).await;
        assert!(ran.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn bad_calls_are_reported_back_to_the_model() {
        let bad_json = BackendEvent::ToolCall(ToolCall { id: "b".into(), name: "fs_read".into(), args: json!("{oops"), args_error: Some("not JSON".into()) });
        let mock = Mock::new(vec![vec![call("u", "no_such_tool", json!({})), bad_json, done()], vec![answer("sorry"), done()]]);
        let f = fixture(mock, Arc::new(DenyAll), None, 8);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut s = Session::new();
        let r = f.agent.run(&mut s, "x", &tx, CancellationToken::new()).await;
        assert_eq!(r.status, RunStatus::Done);
        assert!(s.history[2].content.as_deref().unwrap().contains("unknown tool"));
        assert!(s.history[3].content.as_deref().unwrap().contains("not JSON"));
    }
}
