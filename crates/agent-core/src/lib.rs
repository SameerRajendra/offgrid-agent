//! Agent core: session, loop state machine, prompt builder, approvals, traces.
//! Talks to engines only through `backends::Backend` and to tools only
//! through `tools::Tool`.

pub mod agent_loop;
pub mod approver;
pub mod config;
pub mod events;
pub mod prompt;
pub mod trace;

use std::sync::Arc;

use anyhow::{Context, Result};
use backends::{Backend, LlamaServerBackend};
use tools::{AllowedRoots, ToolRegistry};

pub use agent_loop::{Agent, LoopSettings, LoopState, RunSummary, Session, new_run_id};
pub use approver::{ApprovalRequest, Approver, AutoApprove, ChannelApprover, Decision, DenyAll};
pub use config::AgentConfig;
pub use events::{AgentEvent, RunStatus, StepMetrics};
pub use prompt::PromptBuilder;
pub use trace::{TraceRecord, TraceWriter};

/// Wires an `Agent` from config: LM Studio / llama-server backend, built-in
/// tools, allowed roots, system prompt and trace writer.
pub fn build_agent(cfg: &AgentConfig, approver: Arc<dyn Approver>, profile: Option<&str>) -> Result<Agent> {
    let backend: Arc<dyn Backend> = Arc::new(LlamaServerBackend::new(cfg.llama_server()));
    let tools = ToolRegistry::with_builtins();
    let roots = AllowedRoots::new(&cfg.workspace.path, &cfg.workspace.extra_roots, &cfg.sandbox.mount)
        .with_context(|| format!("workspace {} must exist", cfg.workspace.path.display()))?;
    let template = std::fs::read_to_string(&cfg.agent.system_prompt).with_context(|| format!("reading {}", cfg.agent.system_prompt.display()))?;
    let roots_list = roots.roots().iter().map(|r| r.display().to_string()).collect::<Vec<_>>().join(", ");
    let prompt = PromptBuilder::new(
        &template,
        &[("workspace", roots.workspace().display().to_string()), ("sandbox_mount", cfg.sandbox.mount.clone()), ("allowed_roots", roots_list)],
        &tools,
    );
    let trace = TraceWriter::new(cfg.traces_dir()).with_context(|| format!("creating {}", cfg.traces_dir().display()))?;
    Ok(Agent {
        backend,
        tools: Arc::new(tools),
        prompt: Arc::new(prompt),
        approver,
        trace: Some(Arc::new(trace)),
        roots: Arc::new(roots),
        sandbox: cfg.sandbox.clone(),
        settings: LoopSettings {
            step_cap: cfg.agent.step_cap,
            max_tool_output_chars: cfg.agent.max_tool_output_chars,
            auto_approve_writes: cfg.agent.auto_approve_writes,
            profile: cfg.profile(profile)?,
        },
    })
}
