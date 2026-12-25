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
    /// The index of your documents and calendar (knowledge_search).
    Index {
        #[command(subcommand)]
        action: Option<IndexCmd>,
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
enum IndexCmd {
    /// Index new and changed documents and events (default). Can be stopped and continued.
    Sync {
        /// Leave out the calendar (Thunderbird is closed).
        #[arg(long)]
        no_calendar: bool,
        /// Make everything findable by words, and add the meaning later.
        #[arg(long)]
        no_vectors: bool,
    },
    /// Search the index the way the agent does.
    Search {
        query: Vec<String>,
        /// "files" or "calendar".
        #[arg(long)]
        source: Option<String>,
        /// Only paths that contain this.
        #[arg(long)]
        folder: Option<String>,
        /// First and last date, YYYY-MM-DD: of the event, or when the file was modified.
        #[arg(long)]
        after: Option<String>,
        #[arg(long)]
        before: Option<String>,
        #[arg(long, default_value_t = 6)]
        limit: usize,
    },
    /// What is indexed; with --failed, the documents that could not be read.
    Status {
        #[arg(long)]
        failed: bool,
    },
}

#[derive(Subcommand)]
enum MailCmd {
    /// Sync now (read-only calls to Thunderbird), until every body is fetched.
    Sync {
        /// Reach this many days back (default: [mail] in agent.toml).
        #[arg(long)]
        days: Option<u32>,
    },
    /// Sort recent mail with the rules and the local model.
    Triage {
        /// Local days to cover, today included.
        #[arg(long)]
        days: Option<u32>,
    },
    /// Important mail of the last days.
    Digest {
        #[arg(long, default_value_t = 1)]
        days: u32,
    },
    /// Compare the triage of a week with your labels (set in the app).
    Score {
        /// Any day of the week, YYYY-MM-DD.
        #[arg(long)]
        week: chrono::NaiveDate,
        /// Also write the numbers (no mail contents) to this Markdown file.
        #[arg(long)]
        report: Option<std::path::PathBuf>,
    },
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
    /// Count a whole folder by type and sender, as the agent does.
    Overview {
        /// Part of the account's address, e.g. gmail.
        #[arg(long)]
        account: Option<String>,
        /// Folder name (default: Inbox).
        #[arg(long)]
        folder: Option<String>,
        /// Only the total and the biggest senders.
        #[arg(long)]
        totals: bool,
        #[arg(long)]
        unread: bool,
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        until: Option<String>,
    },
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
        Cmd::Index { action } => index_cmd(&cfg, action.unwrap_or(IndexCmd::Sync { no_calendar: false, no_vectors: false })).await,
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

async fn index_cmd(cfg: &AgentConfig, action: IndexCmd) -> Result<()> {
    let svc = cfg.rag_service.clone().context("the index is off or cannot be opened (see [rag] in agent.toml)")?;
    match action {
        IndexCmd::Sync { no_calendar, no_vectors } => {
            let lock = svc.lock()?;
            let t = std::time::Instant::now();
            let r = svc.sync_files(&lock, Arc::default(), |done, all| if done % 10 == 0 || done == all { eprint!("\r{done} of {all} documents   ") }).await?;
            eprintln!();
            println!("{GREEN}✓{RESET} documents: {} found, {} indexed, {} could not be read, {} removed ({:.0} s)", r.found, r.indexed, r.failed, r.removed, t.elapsed().as_secs_f64());
            println!("  {DIM}skipped: {} online-only, {} too big, {} named like passwords or keys{RESET}", r.online_only, r.too_big, r.secret);
            for m in &r.missing_roots {
                println!("  {YELLOW}{} is not there; its documents were kept{RESET}", m.display());
            }
            if !no_calendar {
                let hub = cfg.connect_mcp().await?;
                match hub.servers.iter().find(|s| s.name == cfg.rag.calendar_server) {
                    None => println!("{RED}✗{RESET} calendar: no MCP server named {:?} is connected", cfg.rag.calendar_server),
                    Some(s) => match svc.sync_calendar(&lock, s).await {
                        Ok(c) => {
                            println!("{GREEN}✓{RESET} calendar: {} events in {} calendars, {} new or changed, {} removed", c.events, c.calendars, c.changed, c.removed);
                            c.errors.iter().for_each(|e| println!("  {RED}{e}{RESET}"));
                        }
                        Err(e) => println!("{RED}✗{RESET} calendar: {e:#}"),
                    },
                }
            }
            if !no_vectors {
                let (t, all) = (std::time::Instant::now(), svc.index.stats()?.pending);
                let n = svc.embed_pending(&lock, || false, |n| eprint!("\r{n} of {all} passages   ")).await?;
                eprintln!();
                println!("{GREEN}✓{RESET} {n} passages embedded ({:.0} s)", t.elapsed().as_secs_f64());
            }
        }
        IndexCmd::Search { query, source, folder, after, before, limit } => {
            let source = match source.as_deref() {
                None => None,
                Some("files") => Some(rag::Source::File),
                Some("calendar") => Some(rag::Source::Calendar),
                Some(o) => anyhow::bail!("--source is files or calendar, not {o:?}"),
            };
            let t = std::time::Instant::now();
            let (hits, note) = svc.search(&query.join(" "), &rag::SearchOpts { source, folder: folder.as_deref(), after: after.as_deref(), before: before.as_deref(), limit }).await?;
            for (i, h) in hits.iter().enumerate() {
                let n = |x: Option<f32>| x.map_or("-".into(), |x| format!("{x:.2}"));
                let how = format!("relevance {}, similarity {}{}", n(h.relevance), n(h.cosine), if h.keyword { ", words" } else { "" });
                println!("{CYAN}{how}{RESET} {}\n", rag::tool::show(i + 1, h));
            }
            println!("{DIM}{} passages in {:.2} s{RESET}", hits.len(), t.elapsed().as_secs_f64());
            note.iter().for_each(|n| println!("{YELLOW}{n}{RESET}"));
        }
        IndexCmd::Status { failed } => {
            let s = svc.index.stats()?;
            println!("{} documents and {} events, {} passages ({} not embedded yet)", s.files, s.events, s.chunks, s.pending);
            println!("{} could not be read, {} longer than the limit of {} passages", s.failed, s.cut, cfg.rag.max_passages);
            if failed {
                svc.index.failures()?.iter().for_each(|(k, why)| println!("  {k}: {why}"));
            }
        }
    }
    Ok(())
}

async fn mail_cmd(cfg: &AgentConfig, action: MailCmd) -> Result<()> {
    let store = cfg.open_store()?;
    match action {
        MailCmd::Sync { days } => {
            anyhow::ensure!(cfg.mail.enabled, "mail caching is off ([mail] enabled = false in agent.toml), so nothing was copied");
            let mut mail = cfg.mail.clone();
            if let Some(d) = days {
                (mail.initial_days, mail.window_days) = (d, d);
            }
            let hub = cfg.connect_mcp().await?;
            let server = hub.servers.iter().find(|s| s.name == cfg.mail.server).ok_or_else(|| anyhow::anyhow!("no MCP server named {:?} is connected (see mcp.toml)", cfg.mail.server))?;
            for pass in 1..=50 {
                let r = personal::sync_mail(server, &store, &mail).await?;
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
        MailCmd::Overview { account, folder, totals, unread, since, until } => {
            let hub = cfg.connect_mcp().await?;
            let tool = personal::MailOverview::from_servers(&hub.servers, &cfg.mail.server, cfg.build_backend()).with_context(|| format!("no MCP server named {:?} is connected (see mcp.toml)", cfg.mail.server))?;
            let roots = Arc::new(tools::AllowedRoots::new(&cfg.workspace.path, &[], &cfg.sandbox.mount)?);
            let started = std::time::Instant::now();
            let r = tool.execute(serde_json::json!({"account": account, "folder": folder, "unread_only": unread, "since": since, "until": until, "totals_only": totals}), &tools::ToolCtx::new(roots, cfg.sandbox.clone())).await;
            println!("{}\n{DIM}{:.1} s{RESET}", r.content, started.elapsed().as_secs_f64());
        }
        MailCmd::Triage { days } => {
            let tc = personal::TriageConfig::load(&cfg.mail.triage)?;
            let (since, until) = personal::last_days(days.unwrap_or(tc.days));
            triage(cfg, &store, &tc, &since, &until).await?;
        }
        MailCmd::Digest { days } => {
            let (since, until) = personal::last_days(days);
            personal::apply_rules(&store, &personal::TriageConfig::load(&cfg.mail.triage)?, &since, &until)?;
            let rows = store.triaged_mail(&since, &until)?;
            let open = rows.iter().filter(|m| m.important().is_none()).count();
            for m in rows.iter().filter(|m| m.important() == Some(true)) {
                print_triaged(m);
            }
            println!("{DIM}{} messages{}{RESET}", rows.len(), if open > 0 { format!(", {open} not sorted yet: agent mail triage --days {days}") } else { String::new() });
        }
        MailCmd::Score { week, report } => {
            let tc = personal::TriageConfig::load(&cfg.mail.triage)?;
            let (monday, since, until) = personal::week_of(week);
            if personal::score_week(&store, week)?.labeled == 0 {
                anyhow::bail!("no labels in the week of {monday}; set them in the app (Mail, then Label)");
            }
            triage(cfg, &store, &tc, &since, &until).await?;
            let s = personal::score_week(&store, week)?;
            let md = s.markdown(&cfg.backend.model);
            println!("\n{md}");
            for (title, list) in [("Missed", &s.missed), ("Wrong picks", &s.wrong)] {
                if !list.is_empty() {
                    println!("{title}:");
                    list.iter().for_each(print_triaged);
                }
            }
            if let Some(p) = report {
                if let Some(d) = p.parent() {
                    std::fs::create_dir_all(d)?;
                }
                std::fs::write(&p, md)?;
                println!("numbers written to {}", p.display());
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

async fn triage(cfg: &AgentConfig, store: &agent_core::Store, tc: &personal::TriageConfig, since: &str, until: &str) -> Result<()> {
    let backend = cfg.build_backend();
    let t = std::time::Instant::now();
    let rep = personal::run_triage(store, &*backend, tc, since, until, || false, |r| {
        eprint!("\r{} sorted by the model, {} to go   ", r.classified, r.pending);
    })
    .await?;
    eprintln!();
    println!("{} messages; the model judged {} in {:.0} s, {} unusable answers", rep.messages, rep.classified, t.elapsed().as_secs_f64(), rep.failed);
    Ok(())
}

fn print_triaged(m: &agent_core::TriagedMail) {
    let model = m.model.as_ref().filter(|_| m.rule.as_ref().is_none_or(|r| r.verdict.is_empty()));
    let reason = model.map(|r| r.reason.as_str()).or(m.rule.as_ref().map(|r| r.reason.as_str())).unwrap_or("");
    let action = if model.is_some_and(|r| r.action_needed) { format!(" {YELLOW}[action]{RESET}") } else { String::new() };
    let due = model.and_then(|r| r.deadline.as_ref()).map(|d| format!(" {YELLOW}[{d}]{RESET}")).unwrap_or_default();
    println!("  {}  {}  {}{action}{due}\n    {DIM}{reason}{RESET}", m.date.get(..16).unwrap_or(&m.date).replace('T', " "), m.author, m.subject);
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
    let mut extra = hub.tools.clone();
    extra.extend(personal::MailOverview::from_servers(&hub.servers, &cfg.mail.server, cfg.build_backend()));
    let agent = Arc::new(build_agent(cfg, approver.clone(), profile.as_deref(), Some(store.clone()), &extra)?);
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
    let mut last: Option<agent_core::RunSummary> = None;
    loop {
        let prompt = match next.take() {
            Some(p) => p,
            None => {
                // A long chat is compacted while the user reads and types.
                let stop = CancellationToken::new();
                let (tx, mut rx) = mpsc::unbounded_channel();
                let idle = {
                    let (agent, stop, last) = (agent.clone(), stop.clone(), last.take());
                    tokio::spawn(async move {
                        if let Some(r) = last {
                            agent.compact_idle(&mut session, &r, &tx, &stop).await;
                        }
                        session
                    })
                };
                let line = tokio::task::spawn_blocking(|| ask_line("\n> ")).await?;
                stop.cancel();
                session = idle.await?;
                while let Ok(ev) = rx.try_recv() {
                    print_compacted(&ev);
                }
                match line {
                    Some(l) if !l.trim().is_empty() => l,
                    _ => break,
                }
            }
        };
        let r;
        (session, r) = run_once(agent.clone(), approver.clone(), session, prompt, yes).await?;
        last = Some(r);
        if !interactive {
            break;
        }
    }
    Ok(())
}

fn print_compacted(ev: &AgentEvent) {
    if let AgentEvent::ContextCompacted { summarized_messages, tokens_before, tokens_after, ms, .. } = ev {
        println!("{RESET}\n{YELLOW}⟲ context compacted:{RESET} {DIM}{summarized_messages} messages summarized, ~{tokens_before} → ~{tokens_after} tokens ({:.1} s){RESET}", *ms as f64 / 1000.0);
    }
    if let AgentEvent::ToolResultsCleared { results, tokens_before, tokens_after, .. } = ev {
        println!("{RESET}\n{YELLOW}⟲ old tool results removed:{RESET} {DIM}{results} results, ~{tokens_before} → ~{tokens_after} tokens{RESET}");
    }
}

async fn run_once(agent: Arc<agent_core::Agent>, approver: Arc<ChannelApprover>, mut session: Session, prompt: String, yes: bool) -> Result<(Session, agent_core::RunSummary)> {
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
                    ev @ (AgentEvent::ContextCompacted { .. } | AgentEvent::ToolResultsCleared { .. }) => print_compacted(&ev),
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
    let (session, summary) = task.await?;
    Ok((session, summary))
}
