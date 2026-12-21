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
use crate::context::{self, Calibration, ContextSettings};
use crate::events::{AgentEvent, RunStatus, StepMetrics};
use crate::prompt::{PromptBuilder, wrap_tool_output};
use crate::trace::{TraceRecord, TraceWriter};
use store::{StepRow, Store, ToolCallRow};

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
    pub context: ContextSettings,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub history: Vec<ChatMessage>,
    /// Write-tier calls run without asking in this session (Dangerous always asks).
    #[serde(default)]
    pub auto_approve_writes: bool,
    /// Chars-per-token measured on this session's last request.
    #[serde(skip)]
    pub calibration: Option<Calibration>,
}

impl Session {
    pub fn new() -> Self {
        Self { id: format!("s_{}", short_id()), history: Vec::new(), auto_approve_writes: false, calibration: None }
    }

    /// Loads a stored session with its history; `None` when the id is unknown.
    pub fn load(store: &Store, id: &str) -> anyhow::Result<Option<Self>> {
        let Some(row) = store.get_session(id)? else { return Ok(None) };
        let mut history = Vec::new();
        for v in store.load_messages(id)? {
            history.push(serde_json::from_value(v)?);
        }
        Ok(Some(Self { id: row.id, history, auto_approve_writes: row.auto_approve_writes, calibration: None }))
    }
}

/// How a tool call was decided, for the audit log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallDecision {
    /// Ran without asking (Read tier, or Write with auto-approve).
    Auto,
    Allow,
    /// Allowed with arguments the user edited.
    Edit,
    Deny,
    /// Never reached approval: unknown tool, unparseable call.
    Refused,
    Cancelled,
}

impl CallDecision {
    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Allow => "allow",
            Self::Edit => "edit",
            Self::Deny => "deny",
            Self::Refused => "refused",
            Self::Cancelled => "cancelled",
        }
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
    /// Sessions, runs, steps and tool calls are persisted here when set.
    pub store: Option<Arc<Store>>,
    pub roots: Arc<AllowedRoots>,
    pub sandbox: SandboxConfig,
    pub settings: LoopSettings,
}

struct CallOutcome {
    result: ToolResult,
    ms: u64,
    decision: CallDecision,
    risk: Option<RiskTier>,
    args: serde_json::Value,
}

struct StepOutput {
    answer: String,
    thinking: String,
    calls: Vec<ToolCall>,
    usage: Usage,
    timings: Timings,
    finish_reason: Option<String>,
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
    /// Set once a tool returned external content (mail) in this run.
    untrusted_seen: Arc<std::sync::atomic::AtomicBool>,
    /// Context settings for this run: the configured window, lowered to what
    /// the server actually loaded (a smaller window truncates prompts silently).
    context: ContextSettings,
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
    fn needs_approval(&self, risk: RiskTier, auto_approve_writes: bool) -> bool {
        match risk {
            RiskTier::Read => false,
            RiskTier::Write => !(self.settings.auto_approve_writes || auto_approve_writes),
            RiskTier::Dangerous => true,
        }
    }

    /// Appends to the history and persists the message.
    fn push(&self, session: &mut Session, msg: ChatMessage) {
        session.history.push(msg);
        if let Some(st) = &self.store {
            let seq = session.history.len() - 1;
            let v = serde_json::to_value(&session.history[seq]).unwrap_or_default();
            if let Err(e) = st.put_message(&session.id, seq, &v) {
                tracing::warn!("store: saving message failed: {e:#}");
            }
        }
    }

    fn store_do(&self, what: &str, f: impl FnOnce(&Store) -> anyhow::Result<()>) {
        if let Some(st) = &self.store
            && let Err(e) = f(st)
        {
            tracing::warn!("store: {what} failed: {e:#}");
        }
    }

    /// Runs one user turn to completion. Appends the user turn, assistant turns
    /// and tool results to `session.history`.
    pub async fn run(&self, session: &mut Session, user_text: &str, events: &UnboundedSender<AgentEvent>, cancel: CancellationToken) -> RunSummary {
        self.run_with_id(new_run_id(), session, user_text, events, cancel).await
    }

    /// Like [`Agent::run`], with a run id chosen by the caller (so it can cancel by id).
    pub async fn run_with_id(&self, run_id: String, session: &mut Session, user_text: &str, events: &UnboundedSender<AgentEvent>, cancel: CancellationToken) -> RunSummary {
        let mut context = self.settings.context.clone();
        if let Some(loaded) = self.backend.loaded_context().await
            && loaded < context.context_tokens
        {
            tracing::warn!(loaded, configured = context.context_tokens, "the model is loaded with a smaller context than configured; compacting within the loaded window");
            context.context_tokens = loaded;
        }
        let mut run = Run { run_id, session_id: session.id.clone(), events, state: LoopState::Idle, untrusted_seen: Arc::default(), context };
        run.emit(AgentEvent::RunStarted { run_id: run.run_id.clone(), session_id: run.session_id.clone() });
        let profile = self.settings.profile.name.clone();
        self.store_do("recording run start", |st| {
            let row = st.create_session(&session.id, &profile, session.auto_approve_writes)?;
            st.set_session_profile(&session.id, &profile)?;
            if row.title.is_empty() {
                st.set_session_title(&session.id, &session_title(user_text))?;
            }
            st.start_run(&run.run_id, &session.id, &profile, user_text)
        });
        self.push(session, ChatMessage::user(user_text));

        let mut steps = 0u32;
        let mut total_tokens = 0u64;
        // Read-only calls already made in this run, keyed by name and arguments,
        // so an exact repeat is refused instead of looping. Cleared whenever a
        // call that may change something runs.
        let mut seen_reads: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
        // Calls the user denied in this run; an identical repeat is refused without asking again.
        let mut denied: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut last_answer = String::new();
        // Steps in a row whose every call was a refused exact repeat: a model
        // stuck in a loop. The third one ends the run instead of using up the cap.
        let mut stuck_steps = 0u32;
        let request: String = user_text.chars().take(200).collect();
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

            self.maybe_compact(session, &run, &cancel).await;
            let messages = self.prompt.build(&session.history);
            let sent_chars = context::request_chars(&messages, self.prompt.tools());
            let req = ChatRequest { messages, tools: self.prompt.tools().to_vec(), sampling: self.settings.profile.clone() };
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
            if out.usage.prompt_tokens > 0 {
                session.calibration = Some(Calibration { prompt_tokens: out.usage.prompt_tokens, chars: sent_chars });
            }
            run.emit(AgentEvent::StepMetrics { run_id: run.run_id.clone(), step: steps, metrics: StepMetrics::from(&out.timings) });

            let mut answer = out.answer.trim().to_string();
            if out.calls.is_empty() && answer.is_empty() && !out.thinking.trim().is_empty() {
                // Some templates leave the final answer inside the thinking block
                // (no closing tag). Promote it so the run still ends with an answer.
                answer = out.thinking.trim().to_string();
                run.emit(AgentEvent::TokenDelta { run_id: run.run_id.clone(), channel: Channel::Answer, text: answer.clone() });
            }
            self.push(session, ChatMessage::assistant((!answer.is_empty()).then(|| answer.clone()), out.calls.clone()));
            if out.calls.is_empty() {
                last_answer = answer;
                let truncated = out.finish_reason.as_deref() == Some("length");
                self.write_trace(&run, steps, &out.timings, None, 0, if truncated { "length" } else { "answer" });
                let err = truncated.then(|| "response was cut off at max_tokens".to_string());
                break (RunStatus::Done, err);
            }

            let mut tool_ms = 0u64;
            let mut cancelled = false;
            let mut all_repeats = true;
            for call in &out.calls {
                run.to(LoopState::ToolCallParsed);
                // `ms` is execution time only; time spent waiting for approval is excluded.
                let key = format!("{}\u{0}{}", call.name, call.args);
                let CallOutcome { result, ms, decision, risk, args } = match seen_reads.get(&key) {
                    _ if denied.contains(&key) => CallOutcome {
                        result: ToolResult::err(format!(
                            "the user already denied this exact {} call in this turn; it was not asked again. Do not retry it: continue without it, or tell the user what you could not do.",
                            call.name
                        )),
                        ms: 0,
                        decision: CallDecision::Refused,
                        risk: self.tools.get(&call.name).map(|t| t.risk()),
                        args: call.args.clone(),
                    },
                    Some(&at) if self.tools.get(&call.name).is_some_and(|t| t.risk() == RiskTier::Read) => CallOutcome {
                        result: ToolResult::err(format!(
                            "you already called {} with exactly these arguments in step {at}; its result is above. Do not repeat it. The user's request is: \"{request}\". Take the next step toward it with a different tool or different arguments, or answer.",
                            call.name
                        )),
                        ms: 0,
                        decision: CallDecision::Refused,
                        risk: Some(RiskTier::Read),
                        args: call.args.clone(),
                    },
                    _ => {
                        all_repeats = false;
                        self.handle_call(call, &mut run, session.auto_approve_writes, &cancel).await
                    }
                };
                if decision == CallDecision::Deny {
                    denied.insert(key.clone());
                }
                match risk {
                    Some(RiskTier::Read) if result.ok => {
                        seen_reads.entry(key).or_insert(steps);
                    }
                    Some(RiskTier::Read) | None => {}
                    Some(_) if decision != CallDecision::Deny && decision != CallDecision::Refused => seen_reads.clear(),
                    Some(_) => {}
                }
                tool_ms += ms;
                run.to(LoopState::Appending);
                let (mut body, truncated) = truncate_head_tail(&result.content, self.settings.max_tool_output_chars);
                // The full text goes to the artifact store; the model can page through it.
                let artifact = if truncated { self.store.as_ref().and_then(|st| st.artifacts().put(&result.content).ok()) } else { None };
                if let Some(h) = &artifact {
                    body.push_str(&format!("\n[output truncated; full text: artifact {h}, read more with artifact_read]"));
                }
                self.push(session, ChatMessage::tool(&call.id, wrap_tool_output(&call.name, &call.id, result.ok, artifact.as_deref(), &body)));
                self.store_do("recording tool call", |st| {
                    st.insert_tool_call(&ToolCallRow {
                        run_id: run.run_id.clone(),
                        call_id: call.id.clone(),
                        session_id: run.session_id.clone(),
                        step: steps,
                        tool: call.name.clone(),
                        args: args.clone(),
                        risk: risk.map(|r| format!("{r:?}").to_lowercase()),
                        decision: decision.as_str().to_string(),
                        ok: result.ok,
                        summary: result.summary.clone(),
                        artifact: artifact.clone(),
                        plan_id: result.plan_id.clone(),
                        duration_ms: ms,
                        ts: Utc::now(),
                    })
                });
                run.emit(AgentEvent::ToolResult {
                    run_id: run.run_id.clone(),
                    call_id: call.id.clone(),
                    tool: call.name.clone(),
                    ok: result.ok,
                    summary: result.summary.clone(),
                    output: body,
                    truncated,
                    artifact,
                    plan_id: result.plan_id.clone(),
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
            stuck_steps = if all_repeats { stuck_steps + 1 } else { 0 };
            if stuck_steps >= 3 {
                break (RunStatus::Error, Some("stopped: the model kept repeating the same call. Try rephrasing the request.".to_string()));
            }
        };

        run.to(match status {
            RunStatus::Done | RunStatus::StepCap => LoopState::Done,
            RunStatus::Error => LoopState::Error,
            RunStatus::Cancelled => LoopState::Cancelled,
        });
        let status_str = serde_json::to_value(status).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
        self.store_do("recording run end", |st| st.finish_run(&run.run_id, &status_str, steps, total_tokens, error.as_deref()));
        run.emit(AgentEvent::RunFinished { run_id: run.run_id.clone(), status, steps, total_tokens, error: error.clone() });
        RunSummary { run_id: run.run_id, status, steps, total_tokens, answer: last_answer, error }
    }

    /// Compacts the oldest turns when the next request would pass the threshold.
    async fn maybe_compact(&self, session: &mut Session, run: &Run<'_>, cancel: &CancellationToken) {
        let cs = &run.context;
        let budget = cs.budget(self.settings.profile.max_tokens);
        let chars = context::request_chars(&self.prompt.build(&session.history), self.prompt.tools());
        let before = context::estimate_tokens(chars, session.calibration);
        if (before as f64) <= cs.compact_ratio * budget as f64 {
            return;
        }
        let cpt = session.calibration.map_or(context::DEFAULT_CHARS_PER_TOKEN, |c| c.chars_per_token());
        // The fixed prefix (system prompt and tool schemas) is always sent; size the
        // kept tail from what is left for the conversation itself.
        let prefix_chars = context::request_chars(&self.prompt.build(&[]), self.prompt.tools());
        let room_chars = (budget as f64 * cpt) as usize - prefix_chars.min((budget as f64 * cpt) as usize);
        let keep_chars = (cs.keep_ratio * room_chars as f64) as usize;
        let Some(cut) = context::choose_cut(&session.history, keep_chars) else {
            tracing::warn!(run = %run.run_id, before, budget, "context is over the threshold but nothing can be compacted");
            return;
        };
        match context::summarize(&*self.backend, &session.history[..cut], cancel).await {
            Ok(summary) => {
                session.history = context::compacted_history(&session.history, cut, &summary);
                let after = context::estimate_tokens(context::request_chars(&self.prompt.build(&session.history), self.prompt.tools()), session.calibration);
                self.store_do("saving compacted history", |st| {
                    let msgs: Vec<_> = session.history.iter().map(|m| serde_json::to_value(m).unwrap_or_default()).collect();
                    st.replace_messages(&session.id, &msgs)
                });
                tracing::info!(run = %run.run_id, cut, before, after, "compacted context");
                run.emit(AgentEvent::ContextCompacted { run_id: run.run_id.clone(), summarized_messages: cut as u32, tokens_before: before, tokens_after: after, summary });
            }
            Err(e) => tracing::warn!(run = %run.run_id, "compaction failed: {e}"),
        }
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
                Some(Ok(BackendEvent::Done { usage, timings, finish_reason })) => return Ok(StepOutput { answer, thinking, calls, usage, timings, finish_reason }),
            }
        }
    }

    fn tool_ctx(&self, run: &Run<'_>, call_id: &str, cancel: &CancellationToken) -> ToolCtx {
        ToolCtx {
            roots: self.roots.clone(),
            sandbox: self.sandbox.clone(),
            cancel: cancel.child_token(),
            store: self.store.clone(),
            session_id: run.session_id.clone(),
            run_id: run.run_id.clone(),
            call_id: call_id.to_string(),
            untrusted_seen: run.untrusted_seen.clone(),
        }
    }

    /// Checks, approves and runs one call. Returns the result, execution time,
    /// how it was decided, its tier, and the arguments it actually ran with.
    async fn handle_call(&self, call: &ToolCall, run: &mut Run<'_>, auto_writes: bool, cancel: &CancellationToken) -> CallOutcome {
        let ctx = self.tool_ctx(run, &call.id, cancel);
        match self.check_call(call, run, auto_writes, &ctx, cancel).await {
            Err((refused, decision, risk)) => CallOutcome { result: refused, ms: 0, decision, risk, args: call.args.clone() },
            Ok((tool, decision, risk, args)) => {
                run.to(LoopState::ExecutingTool);
                let started = Instant::now();
                let mut result = tool.execute(args.clone(), &ctx).await;
                let ms = started.elapsed().as_millis() as u64;
                if decision == CallDecision::Edit {
                    result.content = format!("[the user edited the arguments before it ran; it ran with: {args}]\n{}", result.content);
                }
                CallOutcome { result, ms, decision, risk, args }
            }
        }
    }

    /// Validates a call and gets approval when its tier needs it. `Err` is the
    /// result to send back to the model instead of running the tool.
    async fn check_call(
        &self,
        call: &ToolCall,
        run: &mut Run<'_>,
        auto_writes: bool,
        ctx: &ToolCtx,
        cancel: &CancellationToken,
    ) -> Result<(Arc<dyn tools::Tool>, CallDecision, Option<RiskTier>, serde_json::Value), (ToolResult, CallDecision, Option<RiskTier>)> {
        use CallDecision as D;
        if call.name.is_empty() {
            return Err((
                ToolResult::err(format!("could not parse your tool call ({}). Emit a valid tool call.", call.args_error.as_deref().unwrap_or("no tool name"))),
                D::Refused,
                None,
            ));
        }
        let Some(tool) = self.tools.get(&call.name) else {
            let have: Vec<_> = self.tools.iter().map(|t| t.name()).collect();
            return Err((ToolResult::err(format!("unknown tool {:?}; available: {}", call.name, have.join(", "))), D::Refused, None));
        };
        let risk = tool.risk_for(&call.args, ctx);
        let needs_approval = self.needs_approval(risk, auto_writes);
        run.emit(AgentEvent::ToolCallStarted {
            run_id: run.run_id.clone(),
            call_id: call.id.clone(),
            tool: call.name.clone(),
            args: call.args.clone(),
            risk,
            needs_approval,
        });
        if let Some(err) = &call.args_error {
            return Err((ToolResult::err(format!("{err}. Retry the call with a valid JSON object.")), D::Refused, Some(risk)));
        }
        if !needs_approval {
            return Ok((tool, D::Auto, Some(risk), call.args.clone()));
        }
        let preview = tool.preview(&call.args, ctx).await;
        // A call its own preview shows cannot work is not put to the user: the
        // model gets the reason at once and can correct the call (approving or
        // denying it would only fail, and a denial tells the model not to retry).
        if let Some(tools::Preview::Invalid { reason }) = &preview {
            return Err((
                ToolResult::err(format!("{reason}. The call was not run (the user was not asked); correct it and try again.")),
                D::Refused,
                Some(risk),
            ));
        }
        run.to(LoopState::AwaitingApproval);
        // A Dangerous call after the run read mail may have been steered by it.
        let untrusted_input = risk == RiskTier::Dangerous && ctx.untrusted_seen.load(std::sync::atomic::Ordering::Relaxed);
        run.emit(AgentEvent::ToolCallProposed {
            run_id: run.run_id.clone(),
            call_id: call.id.clone(),
            tool: call.name.clone(),
            args: call.args.clone(),
            risk,
            preview: preview.clone(),
            untrusted_input,
        });
        let req = ApprovalRequest { run_id: run.run_id.clone(), call_id: call.id.clone(), tool: call.name.clone(), args: call.args.clone(), risk, preview, untrusted_input };
        let decision = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                self.approver.forget(&call.id);
                return Err((ToolResult::err("cancelled by user before approval"), D::Cancelled, Some(risk)));
            }
            d = self.approver.decide(req) => d,
        };
        match decision {
            Decision::Allow => Ok((tool, D::Allow, Some(risk), call.args.clone())),
            Decision::EditArgs { args } => {
                // The edited call is judged again: it must not escape to a higher tier unseen.
                let new_risk = tool.risk_for(&args, ctx);
                if new_risk > risk {
                    return Err((ToolResult::err(format!("the edited arguments need a higher approval tier ({new_risk:?}); the call was not run")), D::Refused, Some(new_risk)));
                }
                Ok((tool, D::Edit, Some(risk), args))
            }
            Decision::Deny { reason } => {
                let why = reason.map(|r| format!(": {r}")).unwrap_or_default();
                Err((ToolResult::err(format!("the user denied this {} call{why}. Do not retry it; continue without it or ask the user.", call.name)), D::Deny, Some(risk)))
            }
        }
    }

    fn write_trace(&self, run: &Run<'_>, step: u32, t: &Timings, tool: Option<String>, tool_ms: u64, outcome: &str) {
        let rec = TraceRecord {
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
        };
        if let Some(tw) = &self.trace {
            tw.write(&rec);
        }
        self.store_do("recording step", |st| st.insert_step(&StepRow::from(&rec)));
    }
}

/// First line of the first prompt, shortened, as the session title.
fn session_title(text: &str) -> String {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    if line.chars().count() <= 60 { line.to_string() } else { format!("{}…", line.chars().take(59).collect::<String>()) }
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
        /// What `loaded_context` reports (None: the server does not say).
        loaded: Option<u64>,
    }

    impl Mock {
        fn new(steps: Vec<Vec<BackendEvent>>) -> Self {
            Self { steps: Mutex::new(steps.into_iter().map(|s| (s, false)).collect()), repeat_last: false, requests: Mutex::default(), loaded: None }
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
            Ok(HealthInfo { ok: true, models: vec![], model_available: true, loaded_context: self.loaded })
        }
        async fn loaded_context(&self) -> Option<u64> {
            self.loaded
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
            store: None,
            roots,
            sandbox: SandboxConfig::default(),
            settings: LoopSettings {
                step_cap,
                max_tool_output_chars: 4000,
                auto_approve_writes: false,
                profile: SamplingProfile::default(),
                context: ContextSettings::default(),
            },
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

    #[tokio::test]
    async fn session_persists_and_resumes() {
        let mock = Mock::new(vec![
            vec![call("c1", "fs_read", json!({"path":"README.md"})), done()],
            vec![answer("It prints hello."), done()],
            vec![answer("You asked about the README."), done()],
        ]);
        let mut f = fixture(mock, Arc::new(DenyAll), None, 8);
        let st = Arc::new(Store::open_in_memory(&f._tmp.path().join("art")).unwrap());
        f.agent.store = Some(st.clone());
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut s = Session::new();
        let r1 = f.agent.run(&mut s, "summarize the README\nplease", &tx, CancellationToken::new()).await;
        assert_eq!(r1.status, RunStatus::Done);

        // A fresh process would load the session from the store.
        let mut resumed = Session::load(&st, &s.id).unwrap().expect("stored");
        assert_eq!(resumed.history, s.history);
        f.agent.run(&mut resumed, "what did I ask?", &tx, CancellationToken::new()).await;
        // The resumed request carries the whole earlier conversation.
        let reqs = f.mock.requests.lock().unwrap();
        assert_eq!(reqs[2].messages.len(), 1 + 4 + 1);
        drop(reqs);

        let row = st.get_session(&s.id).unwrap().unwrap();
        assert_eq!(row.title, "summarize the README");
        assert_eq!(row.message_count, 6);
        let calls = st.tool_calls_for_run(&r1.run_id).unwrap();
        assert_eq!((calls[0].tool.as_str(), calls[0].decision.as_str(), calls[0].ok), ("fs_read", "auto", true));
        assert_eq!(st.steps_for_run(&r1.run_id).unwrap().len(), 2);
        let status: String = st.conn().query_row("SELECT status FROM runs WHERE id = ?1", [&r1.run_id], |r| r.get(0)).unwrap();
        assert_eq!(status, "done");
    }

    #[tokio::test]
    async fn long_output_goes_to_an_artifact_the_model_can_read() {
        let mock = Mock::new(vec![
            vec![call("c1", "fs_read", json!({"path":"big.txt"})), done()],
            vec![call("c2", "artifact_read", json!({"handle":"PLACEHOLDER"})), done()],
            vec![answer("found it"), done()],
        ]);
        let mut f = fixture(mock, Arc::new(DenyAll), None, 8);
        let ws = f.agent.roots.workspace().to_path_buf();
        let big: String = (1..=600).map(|i| format!("line {i:04} of the big file\n")).collect();
        std::fs::write(ws.join("big.txt"), &big).unwrap();
        let st = Arc::new(Store::open_in_memory(&f._tmp.path().join("art")).unwrap());
        f.agent.store = Some(st.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut s = Session::new();
        // Step 2 asks for a made-up handle: the model gets an error back, the run goes on.
        let r = f.agent.run(&mut s, "find line 0300", &tx, CancellationToken::new()).await;
        assert_eq!(r.status, RunStatus::Done);
        let first = s.history[2].content.as_deref().unwrap();
        let h = first.split("artifact=\"").nth(1).unwrap()[..10].to_string();
        assert!(first.contains("characters truncated") && first.contains("read more with artifact_read"), "{first}");
        let full = st.artifacts().get(&h).unwrap();
        assert!(full.contains("line 0300 of the big file") && full.chars().count() > 4000);
        assert!(!s.history[4].content.as_deref().unwrap().contains("ok=\"true\""), "bad handle is an error");
        let ev = drain(&mut rx);
        assert!(ev.iter().any(|e| matches!(e, AgentEvent::ToolResult { artifact: Some(a), .. } if *a == h)));
        assert_eq!(st.tool_calls_for_run(&r.run_id).unwrap()[0].artifact.as_deref(), Some(h.as_str()));
        // With a real handle artifact_read pages through it.
        let ctx = ToolCtx { store: Some(st.clone()), ..ToolCtx::new(f.agent.roots.clone(), SandboxConfig::default()) };
        let page = f.agent.tools.get("artifact_read").unwrap().execute(json!({"handle": h, "start_line": 300, "max_lines": 3}), &ctx).await;
        assert!(page.content.contains("line 0300"), "{}", page.content);
    }

    #[tokio::test]
    async fn compacts_old_turns_when_the_context_fills() {
        let mock = Mock::new(vec![
            vec![call("c1", "fs_read", json!({"path":"mid.txt"})), done()],
            vec![call("c2", "fs_read", json!({"path":"mid.txt", "max_lines": 399})), done()],
            vec![answer("The user asked to read mid.txt twice; it lists numbered rows."), done()], // summarizer
            vec![answer("finished"), done()],
        ]);
        let mut f = fixture(mock, Arc::new(DenyAll), None, 8);
        let ws = f.agent.roots.workspace().to_path_buf();
        std::fs::write(ws.join("mid.txt"), (1..=150).map(|i| format!("row {i:03} ......................\n")).collect::<String>()).unwrap();
        f.agent.settings.context = ContextSettings { context_tokens: 4096 + 1024, ..Default::default() }; // budget 1024
        let st = Arc::new(Store::open_in_memory(&f._tmp.path().join("art")).unwrap());
        f.agent.store = Some(st.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut s = Session::new();
        let r = f.agent.run(&mut s, "read mid.txt twice", &tx, CancellationToken::new()).await;
        assert_eq!(r.status, RunStatus::Done, "{:?}", r.error);
        let ev = drain(&mut rx);
        assert!(ev.iter().any(|e| matches!(e, AgentEvent::ContextCompacted { summarized_messages: 3, .. })), "{ev:#?}");
        let reqs = f.mock.requests.lock().unwrap();
        assert!(reqs[2].tools.is_empty(), "the summary call has no tools");
        let after = reqs[3].messages[1].content.as_deref().unwrap();
        assert!(after.starts_with("<conversation_summary>") && after.contains("read mid.txt twice"), "{after}");
        assert_eq!(reqs[3].messages[0], reqs[0].messages[0], "system prefix unchanged");
        drop(reqs);
        // history: summary, assistant(c2), tool, answer; the store matches it
        assert_eq!(s.history.len(), 4);
        assert_eq!(st.load_messages(&s.id).unwrap().len(), 4);
    }

    #[tokio::test]
    async fn compacts_within_the_window_the_server_actually_loaded() {
        // Configured for 32K, but the server loaded 5K: without lowering the
        // budget nothing would compact and the server would cut the prompt itself.
        let mut mock = Mock::new(vec![
            vec![call("c1", "fs_read", json!({"path":"mid.txt"})), done()],
            vec![call("c2", "fs_read", json!({"path":"mid.txt", "max_lines": 399})), done()],
            vec![answer("The user asked to read mid.txt twice."), done()], // summarizer
            vec![answer("finished"), done()],
        ]);
        mock.loaded = Some(4096 + 1024);
        let mut f = fixture(mock, Arc::new(DenyAll), None, 8);
        let ws = f.agent.roots.workspace().to_path_buf();
        std::fs::write(ws.join("mid.txt"), (1..=150).map(|i| format!("row {i:03} ......................\n")).collect::<String>()).unwrap();
        f.agent.settings.context = ContextSettings { context_tokens: 32_768, ..Default::default() };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut s = Session::new();
        let r = f.agent.run(&mut s, "read mid.txt twice", &tx, CancellationToken::new()).await;
        assert_eq!(r.status, RunStatus::Done, "{:?}", r.error);
        assert!(drain(&mut rx).iter().any(|e| matches!(e, AgentEvent::ContextCompacted { .. })), "compaction follows the loaded window");
    }

    #[tokio::test]
    async fn exact_repeat_of_a_read_call_is_refused() {
        let mock = Mock::new(vec![
            vec![call("c1", "fs_read", json!({"path":"README.md"})), done()],
            vec![call("c2", "fs_read", json!({"path":"README.md"})), done()],
            vec![answer("ok"), done()],
        ]);
        let f = fixture(mock, Arc::new(DenyAll), None, 8);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut s = Session::new();
        f.agent.run(&mut s, "x", &tx, CancellationToken::new()).await;
        assert!(s.history[2].content.as_deref().unwrap().contains("ok=\"true\""));
        let second = s.history[4].content.as_deref().unwrap();
        assert!(second.contains("already called fs_read") && second.contains("step 1"), "{second}");
    }

    #[tokio::test]
    async fn a_model_stuck_repeating_a_call_is_stopped() {
        let mut mock = Mock::new(vec![vec![call("c1", "fs_read", json!({"path":"README.md"})), done()]]);
        mock.repeat_last = true;
        let f = fixture(mock, Arc::new(DenyAll), None, 12);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut s = Session::new();
        let r = f.agent.run(&mut s, "send the lunch email", &tx, CancellationToken::new()).await;
        assert_eq!(r.status, RunStatus::Error);
        assert_eq!(r.steps, 4, "one real call, then three refused repeats");
        assert!(r.error.unwrap().contains("repeating"));
        let refusal = s.history[4].content.as_deref().unwrap();
        assert!(refusal.contains("The user's request is: \"send the lunch email\""), "{refusal}");
    }

    #[tokio::test]
    async fn a_denied_call_is_not_asked_again() {
        let args = json!({"path":"x.txt","content":"x"});
        let mock = Mock::new(vec![
            vec![call("c1", "fs_write", args.clone()), done()],
            vec![call("c2", "fs_write", args.clone()), done()],
            vec![answer("gave up"), done()],
        ]);
        let ap = Arc::new(Scripted::default());
        let f = fixture(mock, ap.clone(), None, 8);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut s = Session::new();
        f.agent.run(&mut s, "x", &tx, CancellationToken::new()).await;
        assert_eq!(ap.seen.lock().unwrap().len(), 1, "asked once");
        assert!(s.history[4].content.as_deref().unwrap().contains("already denied"));
    }

    /// Answers approvals from a script and keeps the requests.
    #[derive(Default)]
    struct Scripted {
        answers: Mutex<VecDeque<Decision>>,
        seen: Mutex<Vec<ApprovalRequest>>,
    }
    #[async_trait]
    impl Approver for Scripted {
        async fn decide(&self, req: ApprovalRequest) -> Decision {
            self.seen.lock().unwrap().push(req);
            self.answers.lock().unwrap().pop_front().unwrap_or(Decision::Deny { reason: None })
        }
    }

    #[tokio::test]
    async fn a_call_that_cannot_work_goes_back_to_the_model_unasked() {
        let mock = Mock::new(vec![
            vec![call("w1", "fs_patch", json!({"path":"README.md","old_text":"no such text","new_text":"x"})), done()],
            vec![answer("ok"), done()],
        ]);
        let ap = Arc::new(Scripted::default());
        let f = fixture(mock, ap.clone(), None, 8);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut s = Session::new();
        let r = f.agent.run(&mut s, "change the README", &tx, CancellationToken::new()).await;
        assert_eq!(r.status, RunStatus::Done);
        assert!(ap.seen.lock().unwrap().is_empty(), "the user must not be asked");
        let out = s.history[2].content.as_deref().unwrap();
        assert!(out.contains("not run") && out.contains("correct it"), "{out}");
    }

    #[tokio::test]
    async fn write_needs_approval_with_a_diff_and_edited_args_run() {
        let mock = Mock::new(vec![
            vec![call("w1", "fs_patch", json!({"path":"README.md","old_text":"It prints hello.","new_text":"It prints bye."})), done()],
            vec![answer("changed"), done()],
        ]);
        let ap = Arc::new(Scripted::default());
        ap.answers.lock().unwrap().push_back(Decision::EditArgs {
            args: json!({"path":"README.md","old_text":"It prints hello.","new_text":"It prints goodbye."}),
        });
        let mut f = fixture(mock, ap.clone(), None, 8);
        let st = Arc::new(Store::open_in_memory(&f._tmp.path().join("art")).unwrap());
        f.agent.store = Some(st.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut s = Session::new();
        let r = f.agent.run(&mut s, "change the README", &tx, CancellationToken::new()).await;
        assert_eq!(r.status, RunStatus::Done);
        let seen = ap.seen.lock().unwrap();
        assert_eq!(seen[0].risk, RiskTier::Write);
        match &seen[0].preview {
            Some(tools::Preview::Diff { diff, added: 1, removed: 1, .. }) => assert!(diff.contains("+It prints bye.") && diff.contains("-It prints hello."), "{diff}"),
            other => panic!("expected a diff preview, got {other:?}"),
        }
        drop(seen);
        let readme = std::fs::read_to_string(f.agent.roots.workspace().join("README.md")).unwrap();
        assert!(readme.contains("It prints goodbye."), "the edited args ran: {readme}");
        assert!(s.history[2].content.as_deref().unwrap().contains("the user edited the arguments"));
        let call = &st.tool_calls_for_run(&r.run_id).unwrap()[0];
        assert_eq!(call.decision, "edit");
        assert_eq!(call.args["new_text"], "It prints goodbye.");
        let plan = call.plan_id.clone().expect("journaled");
        let ev = drain(&mut rx);
        assert!(ev.iter().any(|e| matches!(e, AgentEvent::ToolResult { plan_id: Some(p), .. } if *p == plan)));
        // undo restores the file
        tools::journal::undo_plan(&st, &f.agent.roots, &plan).unwrap();
        assert!(std::fs::read_to_string(f.agent.roots.workspace().join("README.md")).unwrap().contains("It prints hello."));
    }

    #[tokio::test]
    async fn session_auto_approve_runs_writes_but_not_dangerous_calls() {
        let ran = Arc::new(AtomicBool::new(false));
        let mock = Mock::new(vec![
            vec![call("w1", "fs_write", json!({"path":"notes.txt","content":"hi\n"})), call("d1", "danger", json!({})), done()],
            vec![answer("ok"), done()],
        ]);
        let ap = Arc::new(Scripted::default());
        let f = fixture(mock, ap.clone(), Some(Arc::new(Danger(ran.clone()))), 8);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut s = Session { auto_approve_writes: true, ..Session::new() };
        f.agent.run(&mut s, "x", &tx, CancellationToken::new()).await;
        assert!(f.agent.roots.workspace().join("notes.txt").exists(), "write ran without asking");
        let seen = ap.seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "only the dangerous call asked");
        assert_eq!(seen[0].tool, "danger");
        assert!(!ran.load(Ordering::SeqCst), "denied by the script");
    }

    #[tokio::test]
    async fn truncated_reply_reports_length_error() {
        let mock = Mock::new(vec![vec![
            answer("partial answer"),
            BackendEvent::Done { usage: Usage::default(), timings: Timings::default(), finish_reason: Some("length".into()) },
        ]]);
        let f = fixture(mock, Arc::new(AutoApprove), None, 4);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut s = Session::new();
        let sum = f.agent.run(&mut s, "hi", &tx, CancellationToken::new()).await;
        assert_eq!(sum.status, RunStatus::Done);
        assert_eq!(sum.answer, "partial answer");
        assert!(sum.error.as_deref().unwrap_or("").contains("max_tokens"), "{:?}", sum.error);
        let rows = trace_lines(&f.traces);
        assert_eq!(rows[0]["outcome"], "length");
    }
}
