//! Headless runner: `agent chat "<prompt>"`, `agent chat` (REPL), `agent health`.

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;

use agent_core::{AgentConfig, AgentEvent, ChannelApprover, Decision, RunStatus, Session, build_agent};
use anyhow::{Context, Result};
use backends::{Backend, Channel, LlamaServerBackend};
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
    },
    /// Check the backend, the model, the sandbox distro and the workspace.
    Health,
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
        Cmd::Chat { prompt, yes, profile, think } => {
            let profile = if think { Some("think".to_string()) } else { profile };
            chat(&cfg, prompt.join(" "), yes, profile).await
        }
    }
}

async fn health(cfg: &AgentConfig) -> Result<()> {
    println!("config     {}", cfg.source.display());
    let backend = LlamaServerBackend::new(cfg.llama_server());
    match backend.health().await {
        Ok(h) => {
            let mark = if h.model_available { format!("{GREEN}ok{RESET}") } else { format!("{YELLOW}model not listed{RESET}") };
            println!("backend    {GREEN}up{RESET} {} — model {} {mark}", cfg.backend.base_url, cfg.backend.model);
            if !h.model_available {
                println!("           available: {}", h.models.join(", "));
            }
        }
        Err(e) => println!("backend    {RED}down{RESET} {e}\n           start it with: lms server start"),
    }
    let sb = cfg.sandbox.is_available().await;
    println!("sandbox    {} WSL distro {:?}", if sb { format!("{GREEN}ok{RESET}") } else { format!("{RED}missing{RESET}") }, cfg.sandbox.distro);
    let ws = cfg.workspace.path.is_dir();
    println!("workspace  {} {}", if ws { format!("{GREEN}ok{RESET}") } else { format!("{RED}missing{RESET}") }, cfg.workspace.path.display());
    println!("traces     {}", cfg.traces_dir().display());
    Ok(())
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

async fn chat(cfg: &AgentConfig, first: String, yes: bool, profile: Option<String>) -> Result<()> {
    let approver = Arc::new(ChannelApprover::new());
    let agent = Arc::new(build_agent(cfg, approver.clone(), profile.as_deref())?);
    let interactive = first.trim().is_empty();
    let mut session = Session::new();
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
                    AgentEvent::ToolCallProposed { call_id, tool, args, .. } => {
                        let decision = if yes {
                            println!("  {YELLOW}auto-approved (--yes){RESET}");
                            Decision::Allow
                        } else {
                            let q = format!("  {YELLOW}Allow {tool} {}? [y/N] {RESET}", serde_json::to_string(&args).unwrap_or_default());
                            match tokio::task::spawn_blocking(move || ask_line(&q)).await.ok().flatten() {
                                Some(a) if a.trim().eq_ignore_ascii_case("y") || a.trim().eq_ignore_ascii_case("yes") => Decision::Allow,
                                _ => Decision::Deny { reason: None },
                            }
                        };
                        approver.resolve(&call_id, decision);
                    }
                    AgentEvent::ToolResult { ok, summary, duration_ms, .. } => {
                        let (c, m) = if ok { (GREEN, "✓") } else { (RED, "✗") };
                        println!("  {c}{m}{RESET} {summary} {DIM}({duration_ms} ms){RESET}");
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
