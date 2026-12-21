//! Headless runner: `agent chat "<prompt>"`, `agent chat` (REPL), `agent sessions`, `agent health`.

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;

use agent_core::{AgentConfig, AgentEvent, ChannelApprover, Decision, RunStatus, Session, build_agent};
use anyhow::{Context, Result};
use backends::Channel;
use clap::{Parser, Subcommand};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const DIM: &str = "\x1b[2m";
const CYAN: &str = "\x1b[36m";
const GREEN: &str = "\x1b[32m";
const RED: &str = "\x1b[31m";
const YELLOW: &str = "\x1b[33m";
const RESET: &str = "\x1b[0m";

#[derive(Parser)]
#[command(name = "agent", about = "Local AI agent (headless)")]
struct Cli {
    /// Path to agent.toml (default: AGENT_CONFIG or configs/agent.toml found upward).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run one prompt, or start an interactive session when no prompt is given.
    Chat {
        prompt: Vec<String>,
        /// Approve every tool call without asking.
        #[arg(long)]
        yes: bool,
        /// Sampling profile from agent.toml (e.g. fast, think).
        #[arg(long)]
        profile: Option<String>,
        /// Shortcut for --profile think.
        #[arg(long)]
        think: bool,
        /// Resume a stored session (see `agent sessions`).
        #[arg(long)]
        session: Option<String>,
    },
    /// Revert a plan (an organize batch or a file edit) by its id.
    Undo { plan_id: String },
    /// List stored sessions, most recent first.
    Sessions {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Manage folders the native file tools may access (and optional WSL mounts).
    Roots {
        #[command(subcommand)]
        action: Option<RootsCmd>,
    },
    /// Check the backend, the model, the sandbox distro and the workspace.
    Health,
    /// The local mail copy synced from Thunderbird.
    Mail {
        #[command(subcommand)]
        action: MailCmd,
    },
    /// Run the offline eval suite (evals/tasks) headless, every call approved.
    Eval {
        /// Only tasks whose id matches this glob, e.g. "code-*".
        #[arg(long)]
        tasks: Option<String>,
        #[arg(long)]
        profile: Option<String>,
        /// Attempts per task.
        #[arg(long, default_value_t = 1)]
        repeat: u32,
        /// Folder with tasks/ and fixtures/ (default: evals/ next to configs/).
        #[arg(long)]
        suite: Option<PathBuf>,
        /// Also copy the report here (e.g. docs/benchmarks/m2-baseline.md).
        #[arg(long)]
        baseline: Option<PathBuf>,
        /// Run only the checks on untouched fixtures (each task should fail).
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum MailCmd {
    /// Sync now (read-only calls to Thunderbird), until every body is fetched.
    Sync,
    /// Search the local copy: words (prefix match), from:, subject:, body:.
    Search {
        query: Vec<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        unread: bool,
    },
    /// Folders synced, message counts and the last sync.
    Status,
}

#[derive(Subcommand)]
enum RootsCmd {
    /// List the workspace and extra allowed folders.
    List,
    /// Allow native file tools to access an additional folder.
    Add { path: String },
    /// Remove a previously added folder (config roots are edited in agent.toml).
    Remove { path: String },
    /// Mount an extra allowed folder into the WSL sandbox at /mounts/<name>.
    Mount {
        path: String,
        /// Mount read-write instead of read-only.
        #[arg(long)]
        rw: bool,
    },
    /// Unmount an extra folder from the WSL sandbox.
    Unmount { path: String },
}

fn load_config(path: Option<PathBuf>) -> Result<AgentConfig> {
    let p = path.or_else(AgentConfig::find_default).context("no config: pass --config or set AGENT_CONFIG")?;
    AgentConfig::load(&p)
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).with_writer(std::io::stderr).init();
    let cli = Cli::parse();
    let cfg = load_config(cli.config)?;
    match cli.cmd {
        Cmd::Health => health(&cfg).await,
        Cmd::Mail { action } => mail_cmd(&cfg, action).await,
        Cmd::Chat { prompt, yes, profile, think, session } => {
            let profile = if think { Some("think".to_string()) } else { profile };
            chat(&cfg, prompt.join(" "), yes, profile, session).await
        }
        Cmd::Sessions { limit } => sessions(&cfg, limit),
        Cmd::Roots { action } => roots_cmd(&cfg, action.unwrap_or(RootsCmd::List)).await,
        Cmd::Eval { tasks, profile, repeat, suite, baseline, dry_run } => {
            let suite = suite.unwrap_or_else(|| cfg.source.parent().and_then(|p| p.parent()).unwrap_or(std::path::Path::new(".")).join("evals"));
            let opts = evals::EvalOptions { tasks_dir: suite.join("tasks"), fixtures_dir: suite.join("fixtures"), mcp_fixtures_dir: suite.join("fixtures-mcp"), filter: tasks, profile, repeat, dry_run };
            let report = evals::run_evals(&cfg, &opts, |line| {
                let (head, rest) = line.split_once(' ').unwrap_or((line, ""));
                let c = if head == "PASS" { GREEN } else { RED };
                println!("{c}{head}{RESET} {rest}");
            })
            .await?;
            let passed = report.results.iter().filter(|r| r.passed).count();
            println!("\n{} passed of {} · report {}", passed, report.results.len(), report.path.display());
            if let Some(b) = baseline {
                if let Some(d) = b.parent() {
                    std::fs::create_dir_all(d)?;
                }
                std::fs::write(&b, &report.markdown)?;
                println!("baseline written to {}", b.display());
            }
            Ok(())
        }
        Cmd::Undo { plan_id } => {
            let store = cfg.open_store()?;
            let extra = cfg.effective_extra_roots(Some(&store));
            let roots = tools::AllowedRoots::new(&cfg.workspace.path, &extra, &cfg.sandbox.mount)?.with_allow_all(cfg.workspace.allow_all_folders);
            match tools::journal::undo_plan(&store, &roots, &plan_id) {
                Ok(msg) => {
                    println!("{GREEN}✓{RESET} {msg}");
                    Ok(())
                }
                Err(e) => {
                    println!("{RED}✗{RESET} {e}");
                    anyhow::bail!("{e}")
                }
            }
        }
    }
}

async fn roots_cmd(cfg: &AgentConfig, action: RootsCmd) -> Result<()> {
    let store = cfg.open_store()?;
    match action {
        RootsCmd::List => {
            for r in cfg.allowed_root_entries(&store)? {
                let kind = if r.is_workspace { "workspace" } else if r.source == "config" { "config" } else { "added" };
                let missing = if r.exists { "" } else { " (missing)" };
                let wsl = match (&r.sandbox_mount, r.sandbox_readonly) {
                    (Some(m), true) => format!("  {DIM}[sandbox: {m} ro]{RESET}"),
                    (Some(m), false) => format!("  {DIM}[sandbox: {m} rw]{RESET}"),
                    (None, _) => String::new(),
                };
                let c = if r.exists { GREEN } else { RED };
                println!("{c}{kind:<10}{RESET} {}{RED}{missing}{RESET}{wsl}", r.path);
            }
            Ok(())
        }
        RootsCmd::Add { path } => {
            let canon = cfg.add_allowed_root(&store, &path)?;
            println!("{GREEN}✓{RESET} added {canon} (reads are auto; writes outside the workspace always ask; run `agent roots mount` to expose in WSL)");
            Ok(())
        }
        RootsCmd::Remove { path } => {
            let key = dunce::canonicalize(path.trim()).map(|p| p.display().to_string()).unwrap_or_else(|_| path.trim().to_string());
            let had_mount = store.list_sandbox_mounts()?.iter().any(|m| m.path == key || m.path == path.trim());
            if store.remove_allowed_root(&key)? || store.remove_allowed_root(path.trim())? {
                if had_mount {
                    let active = cfg.effective_sandbox_mounts(Some(&store));
                    if let Err(e) = tools::shell::sync_sandbox_mounts(&cfg.sandbox, &active).await {
                        println!("{YELLOW}warning:{RESET} could not update WSL mounts: {e}");
                    }
                }
                println!("{GREEN}✓{RESET} removed {key}");
                Ok(())
            } else {
                println!("{RED}✗{RESET} {key} is not a user-added folder (config roots are edited in agent.toml)");
                anyhow::bail!("{key} not found in user-added folders")
            }
        }
        RootsCmd::Mount { path, rw } => {
            cfg.set_sandbox_mount(&store, &path, Some(!rw)).await?;
            let mode = if rw { "read-write" } else { "read-only" };
            println!("{GREEN}✓{RESET} mounted in WSL sandbox ({mode})");
            Ok(())
        }
        RootsCmd::Unmount { path } => {
            cfg.set_sandbox_mount(&store, &path, None).await?;
            println!("{GREEN}✓{RESET} unmounted from WSL sandbox");
            Ok(())
        }
    }
}

fn sessions(cfg: &AgentConfig, limit: usize) -> Result<()> {
    let store = cfg.open_store()?;
    let rows = store.list_sessions(limit)?;
    if rows.is_empty() {
        println!("no sessions yet");
    }
    for r in rows {
        let when = r.updated_at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M");
        println!("{CYAN}{}{RESET}  {DIM}{when} · {} msgs · {}{RESET}  {}", r.id, r.message_count, r.profile, r.title);
    }
    Ok(())
}

async fn health(cfg: &AgentConfig) -> Result<()> {
    println!("config     {}", cfg.source.display());
    let backend = cfg.build_backend();
    match backend.health().await {
        Ok(h) => {
            let mark = if h.model_available { format!("{GREEN}ok{RESET}") } else { format!("{YELLOW}model not listed{RESET}") };
            println!("backend    {GREEN}up{RESET} {} — model {} {mark}", cfg.backend.base_url, cfg.backend.model);
            if !h.model_available {
                println!("           available: {}", h.models.join(", "));
            }
            match h.loaded_context {
                Some(n) if n < cfg.backend.context_tokens && cfg.managed.is_some() => {
                    println!("context    {YELLOW}{n} tokens loaded{RESET}, {} configured: the running llama-server was started with other settings; close it", cfg.backend.context_tokens)
                }
                Some(n) if n < cfg.backend.context_tokens => println!(
                    "context    {YELLOW}{n} tokens loaded{RESET}, {} configured: long chats compact often. Reload with:\n           lms unload {m} && lms load {m} --context-length {}",
                    cfg.backend.context_tokens,
                    cfg.backend.context_tokens,
                    m = cfg.backend.model
                ),
                Some(n) => println!("context    {GREEN}ok{RESET} {n} tokens loaded"),
                None => {}
            }
        }
        Err(_) if cfg.managed.is_some() => println!("backend    {DIM}not running{RESET} {} — llama-server starts with the first request", cfg.backend.base_url),
        Err(e) => println!("backend    {RED}down{RESET} {e}\n           start it with: lms server start"),
    }
    let sb = cfg.sandbox.is_available().await;
    println!("sandbox    {} WSL distro {:?}", if sb { format!("{GREEN}ok{RESET}") } else { format!("{RED}missing{RESET}") }, cfg.sandbox.distro);
    let ws = cfg.workspace.path.is_dir();
    println!("workspace  {} {}", if ws { format!("{GREEN}ok{RESET}") } else { format!("{RED}missing{RESET}") }, cfg.workspace.path.display());
    if cfg.workspace.allow_all_folders {
        println!("folders    {YELLOW}all local folders{RESET} (writes outside workspace always ask)");
    }
    if cfg.sandbox.mount_windows_drives {
        println!("wsl drives {YELLOW}enabled{RESET} (/mnt/<drive> read-write; interop off)");
    }
    println!("traces     {}", cfg.traces_dir().display());
    match cfg.open_store() {
        Ok(st) => {
            let extra = cfg.effective_extra_roots(Some(&st));
            if !extra.is_empty() {
                println!("extra      {} allowed folder(s)", extra.len());
            }
            println!("store      {GREEN}ok{RESET} {} ({} sessions)", cfg.data.dir.join("agent.db").display(), st.list_sessions(10_000)?.len());
        }
        Err(e) => println!("store      {RED}error{RESET} {e:#}"),
    }
    match cfg.connect_mcp().await {
        Ok(hub) if hub.status.is_empty() => println!("mcp        none configured ({})", cfg.agent.mcp_config.display()),
        Ok(hub) => {
            for s in &hub.status {
                match &s.error {
                    None => println!("mcp        {GREEN}ok{RESET} {} ({} tools: {})", s.name, s.tools.len(), s.tools.join(", ")),
                    Some(e) => println!("mcp        {RED}down{RESET} {}: {e}", s.name),
                }
            }
        }
        Err(e) => println!("mcp        {RED}error{RESET} {e:#}"),
    }
    Ok(())
}

async fn mail_cmd(cfg: &AgentConfig, action: MailCmd) -> Result<()> {
    let store = cfg.open_store()?;
    match action {
        MailCmd::Sync => {
            let hub = cfg.connect_mcp().await?;
            let server = hub.servers.iter().find(|s| s.name == cfg.mail.server).ok_or_else(|| anyhow::anyhow!("no MCP server named {:?} is connected (see mcp.toml)", cfg.mail.server))?;
            for pass in 1..=50 {
                let r = personal::sync_mail(server, &store, &cfg.mail).await?;
                for f in &r.folders {
                    match &f.error {
                        None => println!("{GREEN}✓{RESET} {} — {} new, {} updated, {} bodies, {} removed", f.name, f.new, f.updated, f.bodies, f.pruned),
                        Some(e) => println!("{RED}✗{RESET} {} — {e}", f.name),
                    }
                }
                if !r.folders.iter().any(|f| f.bodies_pending) {
                    println!("{} messages cached", r.cached);
                    break;
                }
                println!("pass {pass}: more bodies to fetch…");
            }
        }
        MailCmd::Search { query, limit, unread } => {
            let text = query.join(" ");
            let hits = store.search_mail(&store::MailQuery { text: &text, unread_only: unread, limit, ..Default::default() })?;
            if hits.is_empty() {
                println!("no match ({} messages cached)", store.mail_count()?);
            }
            for h in hits {
                let mark = if h.read { " " } else { "●" };
                println!("{mark} {}  {}  {}", h.date.get(..16).unwrap_or(&h.date).replace('T', " "), h.author, h.subject);
                if !h.excerpt.is_empty() {
                    println!("    {}", h.excerpt.split_whitespace().collect::<Vec<_>>().join(" "));
                }
            }
        }
        MailCmd::Status => {
            let states = store.mail_sync_states()?;
            if states.is_empty() {
                println!("not synced yet; run: agent mail sync");
            }
            for s in states {
                let err = s.last_error.map(|e| format!(" {RED}last error:{RESET} {e}")).unwrap_or_default();
                println!("{} ({}) — {} messages, last sync {}{err}", s.name, s.account, s.messages, s.last_sync.as_deref().unwrap_or("never"));
            }
        }
    }
    Ok(())
}

fn print_preview(p: Option<&tools::Preview>) {
    match p {
        Some(tools::Preview::Diff { diff, .. }) => {
            for l in diff.lines().take(80) {
                let c = if l.starts_with('+') && !l.starts_with("+++") {
                    GREEN
                } else if l.starts_with('-') && !l.starts_with("---") {
                    RED
                } else {
                    DIM
                };
                println!("    {c}{l}{RESET}");
            }
        }
        Some(tools::Preview::Command { text, .. }) => {
            for l in text.lines().take(40) {
                println!("    {DIM}{l}{RESET}");
            }
        }
        Some(tools::Preview::Tree { before, after, ops }) => {
            println!("    {DIM}before:{RESET}\n{}", indent(before));
            println!("    {DIM}after:{RESET}\n{}", indent(after));
            for o in ops {
                println!("    {CYAN}{o}{RESET}");
            }
        }
        Some(tools::Preview::Invalid { reason }) => println!("    {RED}{reason}{RESET}"),
        Some(tools::Preview::Card { title, rows, body, warnings }) => {
            println!("    {CYAN}{title}{RESET}");
            for r in rows {
                let note = r.note.as_ref().map(|n| format!("  {YELLOW}({n}){RESET}")).unwrap_or_default();
                println!("    {DIM}{}:{RESET} {}{note}", r.label, r.value.replace('\n', "\n      "));
            }
            if let Some(b) = body {
                for l in b.lines().take(30) {
                    println!("    {DIM}│{RESET} {l}");
                }
            }
            for w in warnings {
                println!("    {YELLOW}! {w}{RESET}");
            }
        }
        None => {}
    }
}

fn indent(s: &str) -> String {
    s.lines().map(|l| format!("      {l}")).collect::<Vec<_>>().join("\n")
}

fn ask_line(prompt: &str) -> Option<String> {
    print!("{prompt}");
    std::io::stdout().flush().ok();
    let mut s = String::new();
    match std::io::stdin().lock().read_line(&mut s) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(s.trim_end_matches(['\r', '\n']).to_string()),
    }
}

async fn chat(cfg: &AgentConfig, first: String, yes: bool, profile: Option<String>, resume: Option<String>) -> Result<()> {
    let approver = Arc::new(ChannelApprover::new());
    let store = Arc::new(cfg.open_store()?);
    let hub = cfg.connect_mcp().await?;
    for s in hub.status.iter().filter(|s| !s.ok) {
        println!("{YELLOW}MCP server {} is unavailable: {}{RESET}", s.name, s.error.as_deref().unwrap_or("?"));
    }
    let agent = Arc::new(build_agent(cfg, approver.clone(), profile.as_deref(), Some(store.clone()), &hub.tools)?);
    let interactive = first.trim().is_empty();
    let mut session = match resume {
        Some(id) => {
            let s = Session::load(&store, &id)?.with_context(|| format!("no session {id}; see `agent sessions`"))?;
            println!("{DIM}resumed {} ({} messages){RESET}", s.id, s.history.len());
            s
        }
        None => Session { auto_approve_writes: cfg.agent.auto_approve_writes, ..Session::new() },
    };
    let mut next = if interactive { None } else { Some(first) };
    if interactive {
        println!("{DIM}session {} · profile {} · Ctrl-C cancels a run · empty line or Ctrl-Z quits{RESET}", session.id, agent.settings.profile.name);
    }
    loop {
        let prompt = match next.take() {
            Some(p) => p,
            None => match tokio::task::spawn_blocking(|| ask_line("\n> ")).await? {
                Some(l) if !l.trim().is_empty() => l,
                _ => break,
            },
        };
        session = run_once(agent.clone(), approver.clone(), session, prompt, yes).await?;
        if !interactive {
            break;
        }
    }
    Ok(())
}

async fn run_once(agent: Arc<agent_core::Agent>, approver: Arc<ChannelApprover>, mut session: Session, prompt: String, yes: bool) -> Result<Session> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let task = {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let s = agent.run(&mut session, &prompt, &tx, cancel).await;
            (session, s)
        })
    };
    let mut channel: Option<Channel> = None;
    let mut trace_hint = String::new();
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                println!("\n{YELLOW}cancelling…{RESET}");
                cancel.cancel();
            }
            ev = rx.recv() => {
                let Some(ev) = ev else { break };
                match ev {
                    AgentEvent::RunStarted { run_id, .. } => trace_hint = run_id,
                    AgentEvent::StepStarted { .. } => channel = None,
                    AgentEvent::TokenDelta { channel: ch, text, .. } => {
                        if channel != Some(ch) {
                            match ch {
                                Channel::Thinking => print!("\n{DIM}[thinking] "),
                                Channel::Answer => println!("{RESET}"),
                            }
                            channel = Some(ch);
                        }
                        print!("{text}");
                        std::io::stdout().flush().ok();
                    }
                    AgentEvent::ToolCallStarted { tool, args, risk, .. } => {
                        channel = None;
                        println!("{RESET}\n{CYAN}→ {tool}{RESET} {DIM}{} [{risk:?}]{RESET}", serde_json::to_string(&args).unwrap_or_default());
                    }
                    AgentEvent::ToolCallProposed { call_id, tool, args, preview, untrusted_input, .. } => {
                        print_preview(preview.as_ref());
                        if untrusted_input {
                            println!("  {YELLOW}! This task read email. Make sure this action is what you asked for.{RESET}");
                        }
                        let decision = if yes {
                            println!("  {YELLOW}auto-approved (--yes){RESET}");
                            Decision::Allow
                        } else {
                            let q = format!("  {YELLOW}Allow {tool}? [y]es / [N]o / [e]dit args {RESET}");
                            let answer = tokio::select! {
                                _ = tokio::signal::ctrl_c() => {
                                    println!("\n{YELLOW}cancelling…{RESET}");
                                    cancel.cancel();
                                    None
                                }
                                a = tokio::task::spawn_blocking(move || ask_line(&q)) => a.ok().flatten().map(|a| a.trim().to_lowercase()),
                            };
                            if cancel.is_cancelled() {
                                Decision::Deny { reason: Some("cancelled by user".into()) }
                            } else {
                                match answer {
                                    Some(a) if a == "y" || a == "yes" => Decision::Allow,
                                    Some(a) if a == "e" || a == "edit" => {
                                        let current = serde_json::to_string(&args).unwrap_or_default();
                                        let q = format!("  current: {current}\n  new args (JSON on one line, empty keeps them): ");
                                        match tokio::task::spawn_blocking(move || ask_line(&q)).await.ok().flatten() {
                                            Some(l) if !l.trim().is_empty() => match serde_json::from_str::<serde_json::Value>(&l) {
                                                Ok(v) if v.is_object() => Decision::EditArgs { args: v },
                                                Ok(_) => {
                                                    println!("  {RED}arguments must be a JSON object; denied{RESET}");
                                                    Decision::Deny { reason: Some("the user's edit was not a JSON object".into()) }
                                                }
                                                Err(e) => {
                                                    println!("  {RED}not JSON ({e}); denied{RESET}");
                                                    Decision::Deny { reason: Some("the user's edit was not valid JSON".into()) }
                                                }
                                            },
                                            _ => Decision::Allow,
                                        }
                                    }
                                    _ => Decision::Deny { reason: None },
                                }
                            }
                        };
                        approver.resolve(&call_id, decision);
                    }
                    AgentEvent::ToolResult { ok, summary, duration_ms, artifact, plan_id, .. } => {
                        let (c, m) = if ok { (GREEN, "✓") } else { (RED, "✗") };
                        let mut art = artifact.map(|h| format!(" · full output {h}")).unwrap_or_default();
                        if let Some(p) = plan_id {
                            art.push_str(&format!(" · undo: agent undo {p}"));
                        }
                        println!("  {c}{m}{RESET} {summary} {DIM}({duration_ms} ms{art}){RESET}");
                    }
                    AgentEvent::ContextCompacted { summarized_messages, tokens_before, tokens_after, .. } => {
                        println!("{RESET}\n{YELLOW}⟲ context compacted:{RESET} {DIM}{summarized_messages} messages summarized, ~{tokens_before} → ~{tokens_after} tokens{RESET}");
                    }
                    AgentEvent::StepMetrics { step, metrics: m, .. } => {
                        let cached = m.cached_tokens.map(|c| format!(", cached {c}")).unwrap_or_default();
                        let tps = m.decode_tps.map(|t| format!(" @ {t:.1} tok/s")).unwrap_or_default();
                        println!(
                            "{RESET}\n{DIM}[step {step}: prompt {} tok{cached}, ttft {:.0} ms, decode {} tok in {:.0} ms{tps} ({:?} timings)]{RESET}",
                            m.prompt_tokens, m.ttft_ms, m.decode_tokens, m.decode_ms, m.timing_source
                        );
                    }
                    AgentEvent::RunFinished { status, steps, total_tokens, error, .. } => {
                        let c = match status { RunStatus::Done => GREEN, RunStatus::Cancelled | RunStatus::StepCap => YELLOW, RunStatus::Error => RED };
                        println!("{c}■ {status:?}{RESET} {DIM}· {steps} steps · {total_tokens} tokens · run {trace_hint}{RESET}");
                        if let Some(e) = error {
                            println!("{RED}{e}{RESET}");
                        }
                    }
                }
            }
        }
    }
    let (session, _summary) = task.await?;
    Ok(session)
}
