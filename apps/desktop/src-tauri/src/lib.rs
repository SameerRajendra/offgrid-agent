//! Tauri shell: hosts the agent core in-process and bridges it to the React UI.
//! Commands: start_session, send_message, approve_tool, cancel_run, set_backend, get_status,
//! list_sessions, load_session, delete_session, set_auto_approve.
//! Every `AgentEvent` is emitted on the `agent-event` channel, tagged by `type`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agent_core::{Agent, AgentConfig, AgentEvent, AllowedRootEntry, ChannelApprover, Decision, Session, SessionRow, Store, build_agent, new_run_id};
use backends::ChatMessage;
use backends::{Backend, LlamaServerBackend};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

struct Core {
    cfg: AgentConfig,
    /// One agent per sampling profile (fast, think, …); rebuilt when MCP connects or roots change.
    agents: Mutex<HashMap<String, Arc<Agent>>>,
    approver: Arc<ChannelApprover>,
    store: Arc<Store>,
    mcp: Mutex<Vec<tools::mcp::McpServerStatus>>,
    mcp_tools: Mutex<Vec<Arc<dyn tools::Tool>>>,
    mcp_servers: Mutex<Vec<Arc<tools::mcp::McpServer>>>,
    mcp_connecting: Mutex<bool>,
    /// Background mail sync (None until it first runs, or when `[mail]` is off).
    mail: Mutex<Option<MailStatus>>,
}

#[derive(Clone, Serialize)]
struct MailStatus {
    cached: i64,
    last_sync: Option<String>,
    error: Option<String>,
    summary: Option<String>,
}

impl Core {
    fn rebuild_agents(&self) -> Result<(), String> {
        let extra = self.mcp_tools.lock().unwrap().clone();
        let new_agents = build_agents(&self.cfg, &self.approver, &self.store, &extra)?;
        *self.agents.lock().unwrap() = new_agents;
        Ok(())
    }
}

struct SessionEntry {
    profile: String,
    session: Arc<AsyncMutex<Session>>,
}

struct AppState {
    core: Result<Arc<Core>, String>,
    sessions: Mutex<HashMap<String, SessionEntry>>,
    runs: Mutex<HashMap<String, CancellationToken>>,
}

impl AppState {
    fn core(&self) -> Result<&Arc<Core>, String> {
        self.core.as_ref().map_err(|e| format!("agent not configured: {e}"))
    }

    /// Changing sandbox mounts restarts the WSL distro, which kills any command
    /// a run has in flight there, so it waits until no run is active.
    fn ensure_no_runs(&self) -> Result<(), String> {
        if self.runs.lock().unwrap().is_empty() {
            Ok(())
        } else {
            Err("A task is running. Changing sandbox folders restarts the sandbox, so wait for it to finish or stop it first.".into())
        }
    }
}

fn build_agents(
    cfg: &AgentConfig,
    approver: &Arc<ChannelApprover>,
    store: &Arc<Store>,
    extra: &[Arc<dyn tools::Tool>],
) -> Result<HashMap<String, Arc<Agent>>, String> {
    let mut agents = HashMap::new();
    for name in cfg.profiles.keys() {
        let agent = build_agent(cfg, approver.clone(), Some(name), Some(store.clone()), extra).map_err(|e| format!("{e:#}"))?;
        agents.insert(name.clone(), Arc::new(agent));
    }
    Ok(agents)
}

fn init_core() -> Result<Arc<Core>, String> {
    let path = AgentConfig::find_default().ok_or("configs/agent.toml not found (set AGENT_CONFIG)")?;
    let cfg = AgentConfig::load(&path).map_err(|e| format!("{e:#}"))?;
    let approver = Arc::new(ChannelApprover::new());
    let store = Arc::new(cfg.open_store().map_err(|e| format!("{e:#}"))?);
    // Start with built-in tools immediately; MCP servers connect in the background
    // so a slow or hanging server never delays window startup.
    let agents = build_agents(&cfg, &approver, &store, &[])?;
    Ok(Arc::new(Core {
        cfg,
        agents: Mutex::new(agents),
        approver,
        store,
        mcp: Mutex::new(Vec::new()),
        mcp_tools: Mutex::new(Vec::new()),
        mcp_servers: Mutex::new(Vec::new()),
        mcp_connecting: Mutex::new(true),
        mail: Mutex::new(None),
    }))
}

#[derive(Serialize)]
struct SessionInfo {
    session_id: String,
    profile: String,
    model: String,
    backend: String,
    workspace: String,
    auto_approve_writes: bool,
}

impl Core {
    fn info(&self, id: &str, profile: &str, auto_approve_writes: bool) -> SessionInfo {
        SessionInfo {
            session_id: id.to_string(),
            profile: profile.to_string(),
            model: self.cfg.backend.model.clone(),
            backend: self.cfg.backend.id.clone(),
            workspace: self.cfg.workspace.path.display().to_string(),
            auto_approve_writes,
        }
    }
}

#[tauri::command]
fn start_session(state: State<'_, AppState>, profile: Option<String>) -> Result<SessionInfo, String> {
    let core = state.core()?;
    let profile = profile.unwrap_or_else(|| core.cfg.agent.profile.clone());
    if !core.agents.lock().unwrap().contains_key(&profile) {
        return Err(format!("unknown profile {profile:?}"));
    }
    let session = Session { auto_approve_writes: core.cfg.agent.auto_approve_writes, ..Session::new() };
    let info = core.info(&session.id, &profile, session.auto_approve_writes);
    state.sessions.lock().unwrap().insert(session.id.clone(), SessionEntry { profile, session: Arc::new(AsyncMutex::new(session)) });
    Ok(info)
}

/// Starts a run and returns its id at once; progress arrives as `agent-event`s.
#[tauri::command]
fn send_message(app: AppHandle, state: State<'_, AppState>, session_id: String, text: String, profile: Option<String>) -> Result<String, String> {
    let core = state.core()?;
    let (session, session_profile) = entry(&state, core, &session_id)?;
    let profile = profile.unwrap_or(session_profile);
    let agent = core.agents.lock().unwrap().get(&profile).cloned().ok_or_else(|| format!("unknown profile {profile:?}"))?;
    let run_id = new_run_id();
    let cancel = CancellationToken::new();
    state.runs.lock().unwrap().insert(run_id.clone(), cancel.clone());

    let rid = run_id.clone();
    let store = core.store.clone();
    tauri::async_runtime::spawn(async move {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
        let forward = {
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                while let Some(ev) = rx.recv().await {
                    let _ = app.emit("agent-event", &ev);
                }
            })
        };
        {
            let mut s = session.lock().await;
            // The toggle may have changed while another run held the lock.
            if let Some(row) = store.get_session(&s.id).ok().flatten() {
                s.auto_approve_writes = row.auto_approve_writes;
            }
            agent.run_with_id(rid.clone(), &mut s, &text, &tx, cancel).await;
        }
        drop(tx);
        let _ = forward.await;
        app.state::<AppState>().runs.lock().unwrap().remove(&rid);
    });
    Ok(run_id)
}

/// The in-memory session, loading it from the store on first use.
fn entry(state: &AppState, core: &Core, session_id: &str) -> Result<(Arc<AsyncMutex<Session>>, String), String> {
    let mut sessions = state.sessions.lock().unwrap();
    if let Some(e) = sessions.get(session_id) {
        return Ok((e.session.clone(), e.profile.clone()));
    }
    let row = core.store.get_session(session_id).map_err(|e| format!("{e:#}"))?.ok_or_else(|| format!("no session {session_id}"))?;
    let session = Session::load(&core.store, session_id).map_err(|e| format!("{e:#}"))?.ok_or_else(|| format!("no session {session_id}"))?;
    let profile = if core.agents.lock().unwrap().contains_key(&row.profile) { row.profile } else { core.cfg.agent.profile.clone() };
    let e = SessionEntry { profile: profile.clone(), session: Arc::new(AsyncMutex::new(session)) };
    let s = e.session.clone();
    sessions.insert(session_id.to_string(), e);
    Ok((s, profile))
}

#[tauri::command]
fn list_sessions(state: State<'_, AppState>, limit: Option<usize>) -> Result<Vec<SessionRow>, String> {
    let core = state.core()?;
    core.store.list_sessions(limit.unwrap_or(100)).map_err(|e| format!("{e:#}"))
}

#[derive(Serialize)]
struct LoadedSession {
    info: SessionInfo,
    title: String,
    messages: Vec<ChatMessage>,
    tool_calls: Vec<store::ToolCallRow>,
    plans: Vec<store::PlanRow>,
}

#[tauri::command]
async fn load_session(state: State<'_, AppState>, session_id: String) -> Result<LoadedSession, String> {
    let core = state.core()?;
    let (session, profile) = entry(&state, core, &session_id)?;
    let s = session.lock().await;
    let title = core.store.get_session(&session_id).ok().flatten().map(|r| r.title).unwrap_or_default();
    let tool_calls = core.store.tool_calls_for_session(&session_id).unwrap_or_default();
    let plans = core.store.plans_for_session(&session_id).unwrap_or_default();
    Ok(LoadedSession { info: core.info(&s.id, &profile, s.auto_approve_writes), title, messages: s.history.clone(), tool_calls, plans })
}

#[tauri::command]
fn delete_session(state: State<'_, AppState>, session_id: String) -> Result<bool, String> {
    let core = state.core()?;
    state.sessions.lock().unwrap().remove(&session_id);
    core.store.delete_session(&session_id).map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn set_auto_approve(state: State<'_, AppState>, session_id: String, on: bool) -> Result<(), String> {
    let core = state.core()?;
    if let Some(s) = state.sessions.lock().unwrap().get(&session_id).map(|e| e.session.clone()) {
        // try_lock: a running session picks the flag up on its next run.
        if let Ok(mut g) = s.try_lock() {
            g.auto_approve_writes = on;
        }
    }
    core.store.set_auto_approve_writes(&session_id, on).map_err(|e| format!("{e:#}"))
}

/// Reverts an organize plan or a file edit. Returns what was done.
#[tauri::command]
async fn undo_plan(state: State<'_, AppState>, plan_id: String) -> Result<String, String> {
    let core = state.core()?;
    let store = core.store.clone();
    let roots = core.agents.lock().unwrap().values().next().ok_or("no agent")?.roots.clone();
    tauri::async_runtime::spawn_blocking(move || tools::journal::undo_plan(&store, &roots, &plan_id))
        .await
        .map_err(|e| e.to_string())?
}

/// Undoable plans of a session, newest first.
#[tauri::command]
fn list_plans(state: State<'_, AppState>, session_id: String) -> Result<Vec<store::PlanRow>, String> {
    state.core()?.store.plans_for_session(&session_id).map_err(|e| format!("{e:#}"))
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum UiDecision {
    Allow,
    Deny,
    Edit,
}

#[tauri::command]
fn approve_tool(
    state: State<'_, AppState>,
    call_id: String,
    decision: UiDecision,
    reason: Option<String>,
    args: Option<serde_json::Value>,
) -> Result<bool, String> {
    let core = state.core()?;
    let d = match decision {
        UiDecision::Allow => Decision::Allow,
        UiDecision::Deny => Decision::Deny { reason },
        UiDecision::Edit => match args {
            Some(a) if a.is_object() => Decision::EditArgs { args: a },
            _ => return Err("edited arguments must be a JSON object".into()),
        },
    };
    Ok(core.approver.resolve(&call_id, d))
}

#[tauri::command]
fn cancel_run(state: State<'_, AppState>, run_id: String) -> bool {
    match state.runs.lock().unwrap().get(&run_id) {
        Some(c) => {
            c.cancel();
            true
        }
        None => false,
    }
}

#[tauri::command]
fn list_allowed_roots(state: State<'_, AppState>) -> Result<Vec<AllowedRootEntry>, String> {
    let core = state.core()?;
    core.cfg.allowed_root_entries(&core.store).map_err(|e| format!("{e:#}"))
}

#[tauri::command]
fn add_allowed_root(app: AppHandle, state: State<'_, AppState>, path: String) -> Result<Vec<AllowedRootEntry>, String> {
    let core = state.core()?;
    core.cfg.add_allowed_root(&core.store, &path).map_err(|e| format!("{e:#}"))?;
    core.rebuild_agents()?;
    let _ = app.emit("status-updated", ());
    core.cfg.allowed_root_entries(&core.store).map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn remove_allowed_root(app: AppHandle, state: State<'_, AppState>, path: String) -> Result<Vec<AllowedRootEntry>, String> {
    let core = state.core()?.clone();
    let key = dunce::canonicalize(path.trim()).map(|p| p.display().to_string()).unwrap_or_else(|_| path.trim().to_string());
    let had_mount = core
        .store
        .list_sandbox_mounts()
        .map(|ms| ms.iter().any(|m| m.path == key || m.path == path.trim()))
        .unwrap_or(false);
    if had_mount {
        state.ensure_no_runs()?;
    }
    let removed = core.store.remove_allowed_root(&key).map_err(|e| format!("{e:#}"))?
        || core.store.remove_allowed_root(path.trim()).map_err(|e| format!("{e:#}"))?;
    if !removed {
        return Err(format!("{key} is not a user-added folder (config roots are edited in agent.toml)"));
    }
    if had_mount {
        let active = core.cfg.effective_sandbox_mounts(Some(&core.store));
        if let Err(e) = tools::shell::sync_sandbox_mounts(&core.cfg.sandbox, &active).await {
            tracing::warn!("could not update WSL mounts after removing root: {e}");
        }
    }
    core.rebuild_agents()?;
    let _ = app.emit("status-updated", ());
    core.cfg.allowed_root_entries(&core.store).map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn set_sandbox_mount(app: AppHandle, state: State<'_, AppState>, path: String, mode: String) -> Result<Vec<AllowedRootEntry>, String> {
    let core = state.core()?.clone();
    let ro = match mode.as_str() {
        "off" => None,
        "ro" => Some(true),
        "rw" => Some(false),
        other => return Err(format!("invalid sandbox mount mode {other:?} (use off, ro or rw)")),
    };
    state.ensure_no_runs()?;
    core.cfg.set_sandbox_mount(&core.store, &path, ro).await.map_err(|e| format!("{e:#}"))?;
    core.rebuild_agents()?;
    let _ = app.emit("status-updated", ());
    core.cfg.allowed_root_entries(&core.store).map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn pick_folder() -> Result<Option<String>, String> {
    #[cfg(windows)]
    {
        let mut cmd = tokio::process::Command::new("powershell.exe");
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-STA",
            "-Command",
            "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; Add-Type -AssemblyName System.Windows.Forms; $d = New-Object System.Windows.Forms.FolderBrowserDialog; $d.Description = 'Select a folder the agent may access (reads auto, edits always ask)'; $d.ShowNewFolderButton = $false; if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { Write-Output $d.SelectedPath }",
        ]);
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let out = cmd.output().await.map_err(|e| format!("cannot open folder picker: {e}"))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Ok((!path.is_empty()).then_some(path))
    }
    #[cfg(not(windows))]
    {
        Err("native folder picker is only implemented on Windows; type the path directly".into())
    }
}

#[tauri::command]
fn set_backend(_backend_id: String) -> Result<(), String> {
    Err("switching backends is not supported yet (configured in configs/agent.toml); planned with the server manager in M3".into())
}

#[derive(Serialize)]
struct Status {
    configured: bool,
    error: Option<String>,
    backend_url: Option<String>,
    backend_up: bool,
    model: Option<String>,
    model_available: bool,
    sandbox_ok: bool,
    workspace: Option<String>,
    profiles: Vec<String>,
    default_profile: Option<String>,
    mcp: Vec<tools::mcp::McpServerStatus>,
    mcp_connecting: bool,
    mail: Option<MailStatus>,
    /// Context the model is loaded with, and the configured one.
    loaded_context: Option<u64>,
    context_tokens: u64,
    /// The llama-server we run ourselves; None when the backend is LM Studio.
    server: Option<backends::ServerState>,
    allowed_roots: Vec<AllowedRootEntry>,
    allow_all_folders: bool,
    mount_windows_drives: bool,
}

#[tauri::command]
async fn get_status(state: State<'_, AppState>) -> Result<Status, String> {
    let core = match state.core() {
        Ok(c) => c,
        Err(e) => {
            return Ok(Status {
                configured: false,
                error: Some(e),
                backend_url: None,
                backend_up: false,
                model: None,
                model_available: false,
                sandbox_ok: false,
                workspace: None,
                profiles: vec![],
                default_profile: None,
                mcp: vec![],
                mcp_connecting: false,
                mail: None,
                loaded_context: None,
                context_tokens: 0,
                server: None,
                allowed_roots: vec![],
                allow_all_folders: false,
                mount_windows_drives: false,
            });
        }
    };
    let backend = LlamaServerBackend::new(core.cfg.llama_server());
    let (backend_up, model_available, loaded_context, error) = match backend.health().await {
        Ok(h) => (true, h.model_available, h.loaded_context, None),
        Err(e) => (false, false, None, Some(e.to_string())),
    };
    let allowed_roots = core.cfg.allowed_root_entries(&core.store).unwrap_or_default();
    Ok(Status {
        configured: true,
        error,
        backend_url: Some(core.cfg.backend.base_url.clone()),
        backend_up,
        model: Some(core.cfg.backend.model.clone()),
        model_available,
        sandbox_ok: core.cfg.sandbox.is_available().await,
        workspace: Some(core.cfg.workspace.path.display().to_string()),
        profiles: core.cfg.profiles.keys().cloned().collect(),
        default_profile: Some(core.cfg.agent.profile.clone()),
        mcp: core.mcp.lock().unwrap().clone(),
        mcp_connecting: *core.mcp_connecting.lock().unwrap(),
        mail: core.mail.lock().unwrap().clone(),
        loaded_context,
        context_tokens: core.cfg.backend.context_tokens,
        server: core.cfg.managed.as_ref().map(|m| m.state()),
        allowed_roots,
        allow_all_folders: core.cfg.workspace.allow_all_folders,
        mount_windows_drives: core.cfg.sandbox.mount_windows_drives,
    })
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let _ = tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).try_init();
    let core = init_core();
    let core_bg = core.as_ref().ok().cloned();
    if let Err(e) = &core {
        tracing::error!("agent init failed: {e}");
    }
    tauri::Builder::default()
        .manage(AppState { core, sessions: Mutex::default(), runs: Mutex::default() })
        .setup(move |app| {
            if let Some(core) = core_bg {
                let handle = app.handle().clone();
                // Load the model now, so the first message does not wait for it.
                if let Some(server) = core.cfg.managed.clone() {
                    let h = handle.clone();
                    tauri::async_runtime::spawn(async move {
                        if let Err(e) = server.ensure().await {
                            tracing::error!("llama-server: {e}");
                        }
                        let _ = h.emit("status-updated", ());
                    });
                }
                tauri::async_runtime::spawn(async move {
                    // First, before MCP's slower start: this may restart the
                    // distro, which would kill a run started in the meantime.
                    let mounts = core.cfg.effective_sandbox_mounts(Some(&core.store));
                    if let Err(e) = tools::shell::ensure_sandbox_automount(&core.cfg.sandbox, &mounts).await {
                        tracing::warn!("could not sync WSL automount setting: {e}");
                    }
                    match core.cfg.connect_mcp().await {
                        Ok(hub) => {
                            *core.mcp_tools.lock().unwrap() = hub.tools;
                            if let Err(e) = core.rebuild_agents() {
                                tracing::error!("failed to rebuild agents with MCP tools: {e}");
                            }
                            *core.mcp.lock().unwrap() = hub.status;
                            *core.mcp_servers.lock().unwrap() = hub.servers;
                        }
                        Err(e) => tracing::warn!("MCP connect failed: {e:#}"),
                    }
                    *core.mcp_connecting.lock().unwrap() = false;
                    let _ = handle.emit("status-updated", ());
                    // A server whose app can close (Thunderbird) is checked every
                    // minute, so the status shows "offline" and recovers by itself.
                    let servers = core.mcp_servers.lock().unwrap().clone();
                    // Local mail copy: read-only sync in the background.
                    if core.cfg.mail.enabled
                        && let Some(server) = servers.iter().find(|s| s.name == core.cfg.mail.server).cloned()
                    {
                        let (c, h) = (core.clone(), handle.clone());
                        tauri::async_runtime::spawn(async move {
                            let had_mail = c.store.mail_count().unwrap_or(0) > 0;
                            let first = std::sync::atomic::AtomicBool::new(!had_mail);
                            personal::run_sync_loop(server, c.store.clone(), c.cfg.mail.clone(), |res| {
                                let cached = c.store.mail_count().unwrap_or(0);
                                let last_sync = c.store.mail_sync_states().ok().and_then(|st| st.iter().filter_map(|s| s.last_sync.clone()).max());
                                let (error, summary) = match res {
                                    Ok(r) => (r.folders.iter().find_map(|f| f.error.clone()), Some(r.summary())),
                                    Err(e) => (Some(format!("{e:#}")), None),
                                };
                                *c.mail.lock().unwrap() = Some(MailStatus { cached, last_sync, error, summary });
                                // The local search tool appears once the copy has mail.
                                if cached > 0 && first.swap(false, std::sync::atomic::Ordering::Relaxed)
                                    && let Err(e) = c.rebuild_agents()
                                {
                                    tracing::error!("failed to rebuild agents after the first mail sync: {e}");
                                }
                                let _ = h.emit("status-updated", ());
                            })
                            .await;
                        });
                    }
                    if !servers.is_empty() {
                        loop {
                            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                            let mut status = core.mcp.lock().unwrap().clone();
                            let before: Vec<bool> = status.iter().map(|s| s.ok).collect();
                            tools::mcp::McpHub::health(&servers, &mut status).await;
                            let changed = status.iter().map(|s| s.ok).collect::<Vec<_>>() != before;
                            *core.mcp.lock().unwrap() = status;
                            if changed {
                                let _ = handle.emit("status-updated", ());
                            }
                        }
                    }
                });
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![start_session,
            send_message,
            approve_tool,
            cancel_run,
            set_backend,
            get_status,
            list_sessions,
            load_session,
            delete_session,
            set_auto_approve,
            undo_plan,
            list_plans,
            list_allowed_roots,
            add_allowed_root,
            remove_allowed_root,
            set_sandbox_mount,
            pick_folder
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
