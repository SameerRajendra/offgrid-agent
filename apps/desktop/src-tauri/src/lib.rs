//! Tauri shell: hosts the agent core in-process and bridges it to the React UI.
//! Commands: start_session, send_message, approve_tool, cancel_run, set_backend, get_status.
//! Every `AgentEvent` is emitted on the `agent-event` channel, tagged by `type`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agent_core::{Agent, AgentConfig, AgentEvent, ChannelApprover, Decision, Session, build_agent, new_run_id};
use backends::{Backend, LlamaServerBackend};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

struct Core {
    cfg: AgentConfig,
    /// One agent per sampling profile (fast, think, …); they share the approver.
    agents: HashMap<String, Arc<Agent>>,
    approver: Arc<ChannelApprover>,
}

struct SessionEntry {
    profile: String,
    session: Arc<AsyncMutex<Session>>,
}

struct AppState {
    core: Result<Core, String>,
    sessions: Mutex<HashMap<String, SessionEntry>>,
    runs: Mutex<HashMap<String, CancellationToken>>,
}

impl AppState {
    fn core(&self) -> Result<&Core, String> {
        self.core.as_ref().map_err(|e| format!("agent not configured: {e}"))
    }
}

fn init_core() -> Result<Core, String> {
    let path = AgentConfig::find_default().ok_or("configs/agent.toml not found (set AGENT_CONFIG)")?;
    let cfg = AgentConfig::load(&path).map_err(|e| format!("{e:#}"))?;
    let approver = Arc::new(ChannelApprover::new());
    let mut agents = HashMap::new();
    for name in cfg.profiles.keys() {
        let agent = build_agent(&cfg, approver.clone(), Some(name)).map_err(|e| format!("{e:#}"))?;
        agents.insert(name.clone(), Arc::new(agent));
    }
    Ok(Core { cfg, agents, approver })
}

#[derive(Serialize)]
struct SessionInfo {
    session_id: String,
    profile: String,
    model: String,
    backend: String,
    workspace: String,
}

#[tauri::command]
fn start_session(state: State<'_, AppState>, profile: Option<String>) -> Result<SessionInfo, String> {
    let core = state.core()?;
    let profile = profile.unwrap_or_else(|| core.cfg.agent.profile.clone());
    if !core.agents.contains_key(&profile) {
        return Err(format!("unknown profile {profile:?}"));
    }
    let session = Session::new();
    let info = SessionInfo {
        session_id: session.id.clone(),
        profile: profile.clone(),
        model: core.cfg.backend.model.clone(),
        backend: core.cfg.backend.id.clone(),
        workspace: core.cfg.workspace.path.display().to_string(),
    };
    state.sessions.lock().unwrap().insert(session.id.clone(), SessionEntry { profile, session: Arc::new(AsyncMutex::new(session)) });
    Ok(info)
}

/// Starts a run and returns its id at once; progress arrives as `agent-event`s.
#[tauri::command]
fn send_message(app: AppHandle, state: State<'_, AppState>, session_id: String, text: String, profile: Option<String>) -> Result<String, String> {
    let core = state.core()?;
    let (session, session_profile) = {
        let sessions = state.sessions.lock().unwrap();
        let e = sessions.get(&session_id).ok_or_else(|| format!("no session {session_id}"))?;
        (e.session.clone(), e.profile.clone())
    };
    let profile = profile.unwrap_or(session_profile);
    let agent = core.agents.get(&profile).cloned().ok_or_else(|| format!("unknown profile {profile:?}"))?;
    let run_id = new_run_id();
    let cancel = CancellationToken::new();
    state.runs.lock().unwrap().insert(run_id.clone(), cancel.clone());

    let rid = run_id.clone();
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
            agent.run_with_id(rid.clone(), &mut s, &text, &tx, cancel).await;
        }
        drop(tx);
        let _ = forward.await;
        app.state::<AppState>().runs.lock().unwrap().remove(&rid);
    });
    Ok(run_id)
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum UiDecision {
    Allow,
    Deny,
}

#[tauri::command]
fn approve_tool(state: State<'_, AppState>, call_id: String, decision: UiDecision, reason: Option<String>) -> Result<bool, String> {
    let core = state.core()?;
    let d = match decision {
        UiDecision::Allow => Decision::Allow,
        UiDecision::Deny => Decision::Deny { reason },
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
fn set_backend(_backend_id: String) -> Result<(), String> {
    Err("M1 has a single backend (configs/agent.toml); switching lands with the server manager in M3".into())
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
            });
        }
    };
    let backend = LlamaServerBackend::new(core.cfg.llama_server());
    let (backend_up, model_available, error) = match backend.health().await {
        Ok(h) => (true, h.model_available, None),
        Err(e) => (false, false, Some(e.to_string())),
    };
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
    })
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let _ = tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).try_init();
    let core = init_core();
    if let Err(e) = &core {
        tracing::error!("agent init failed: {e}");
    }
    tauri::Builder::default()
        .manage(AppState { core, sessions: Mutex::default(), runs: Mutex::default() })
        .invoke_handler(tauri::generate_handler![start_session, send_message, approve_tool, cancel_run, set_backend, get_status])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
