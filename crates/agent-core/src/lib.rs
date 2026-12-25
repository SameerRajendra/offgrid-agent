//! Agent core: session, loop state machine, prompt builder, approvals, traces.
//! Talks to engines only through `backends::Backend` and to tools only
//! through `tools::Tool`.

pub mod agent_loop;
pub mod approver;
pub mod config;
pub mod context;
pub mod events;
pub mod prompt;
pub mod trace;

use std::sync::Arc;

use anyhow::{Context, Result};
use tools::{AllowedRoots, ToolRegistry};

pub use agent_loop::{Agent, LoopSettings, LoopState, RunSummary, Session, new_run_id};
pub use approver::{ApprovalRequest, Approver, AutoApprove, ChannelApprover, Decision, DenyAll};
pub use config::{AgentConfig, AllowedRootEntry};
pub use events::{AgentEvent, RunStatus, StepMetrics};
pub use prompt::PromptBuilder;
pub use store::{TriagedMail, SessionRow, Store};
pub use trace::{TraceRecord, TraceWriter};

/// Wires an `Agent` from config: LM Studio / llama-server backend, built-in
/// tools plus `extra` (MCP tools from `AgentConfig::connect_mcp`), allowed roots,
/// system prompt, trace writer and (optionally) the store. Agents for several
/// profiles should share one `Store` and one MCP hub.
pub fn build_agent(
    cfg: &AgentConfig,
    approver: Arc<dyn Approver>,
    profile: Option<&str>,
    store: Option<Arc<Store>>,
    extra: &[Arc<dyn tools::Tool>],
) -> Result<Agent> {
    let backend = cfg.build_backend();
    let mut tools = ToolRegistry::with_builtins();
    for t in extra {
        tools.register(t.clone());
    }
    // The local mail copy is searchable once the background sync has filled it.
    if cfg.mail.enabled && store.as_ref().is_some_and(|s| s.mail_count().unwrap_or(0) > 0) {
        tools.register(Arc::new(tools::mail::MailLocalSearch));
    }
    // Likewise the document and calendar index.
    if let Some(r) = cfg.rag_service.as_ref().filter(|r| !r.index.is_empty()) {
        tools.register(Arc::new(rag::KnowledgeSearch(r.clone())));
    }
    let extra_roots = cfg.effective_extra_roots(store.as_deref());
    let sandbox_mounts = cfg.effective_sandbox_mounts(store.as_deref());
    let mount_aliases = sandbox_mounts
        .iter()
        .map(|m| (format!("{}/{}", tools::shell::SANDBOX_MOUNTS_DIR, m.mount_name), std::path::PathBuf::from(&m.host_path)))
        .collect();
    let roots = AllowedRoots::new(&cfg.workspace.path, &extra_roots, &cfg.sandbox.mount)
        .with_context(|| format!("workspace {} must exist", cfg.workspace.path.display()))?
        .with_extra_mounts(mount_aliases)
        .with_allow_all(cfg.workspace.allow_all_folders);
    let template = std::fs::read_to_string(&cfg.agent.system_prompt).with_context(|| format!("reading {}", cfg.agent.system_prompt.display()))?;
    let roots_list = if cfg.workspace.allow_all_folders {
        // Without the path the model guesses where "my Downloads" is.
        let home = std::env::var_os("USERPROFILE").map(std::path::PathBuf::from).filter(|h| h.is_dir());
        let home = home.map(|h| format!("; the user's Downloads, Documents, Desktop and Pictures are in {}", h.display())).unwrap_or_default();
        format!("all local folders (workspace: {}{home}; writes outside the workspace always ask for approval)", roots.workspace().display())
    } else {
        roots.roots().iter().map(|r| r.display().to_string()).collect::<Vec<_>>().join(", ")
    };
    let sandbox_mounts_list = if cfg.sandbox.mount_windows_drives {
        let mut parts = vec!["all Windows drives under /mnt/<drive> (e.g. /mnt/c, /mnt/d) read-write".to_string()];
        for m in &sandbox_mounts {
            parts.push(format!("{}/{} ({}) <- {}", tools::shell::SANDBOX_MOUNTS_DIR, m.mount_name, if m.readonly { "read-only" } else { "read-write" }, m.host_path));
        }
        parts.join(", ")
    } else if sandbox_mounts.is_empty() {
        "none (only the workspace is visible in shell/python)".to_string()
    } else {
        sandbox_mounts
            .iter()
            .map(|m| format!("{}/{} ({}) <- {}", tools::shell::SANDBOX_MOUNTS_DIR, m.mount_name, if m.readonly { "read-only" } else { "read-write" }, m.host_path))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let prompt = PromptBuilder::new(
        &template,
        &[
            ("workspace", roots.workspace().display().to_string()),
            ("sandbox_mount", cfg.sandbox.mount.clone()),
            ("allowed_roots", roots_list),
            ("sandbox_mounts", sandbox_mounts_list),
        ],
        &tools,
    );
    let trace = TraceWriter::new(cfg.traces_dir()).with_context(|| format!("creating {}", cfg.traces_dir().display()))?;
    Ok(Agent {
        backend,
        tools: Arc::new(tools),
        prompt: Arc::new(prompt),
        approver,
        trace: Some(Arc::new(trace)),
        store,
        roots: Arc::new(roots),
        sandbox: cfg.sandbox.clone(),
        settings: LoopSettings {
            step_cap: cfg.agent.step_cap,
            max_tool_output_chars: cfg.agent.max_tool_output_chars,
            auto_approve_writes: cfg.agent.auto_approve_writes,
            profile: cfg.profile(profile)?,
            context: context::ContextSettings { context_tokens: cfg.backend.context_tokens, compact_ratio: cfg.agent.compact_ratio, ..Default::default() },
        },
    })
}
