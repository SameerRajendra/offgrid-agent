//! A llama-server child process that the agent starts when it needs it.
//!
//! [`ManagedBackend`] calls [`ManagedServer::ensure`] before every request, so a
//! first request, a slow model load and a restart after a crash all take the same
//! path. A server already answering on the port with our model (started by the
//! app or another `agent` process) is reused and left running.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::stream::BoxStream;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::process::{Child, Command};

use crate::openai_compat::LOCAL_CONNECT;
use crate::{Backend, BackendError, BackendEvent, ChatRequest, HealthInfo, LlamaServerBackend, LlamaServerConfig};

/// `[server]` in agent.toml.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// false: talk to whatever runs at `backend.base_url` (LM Studio).
    #[serde(default = "yes")]
    pub enabled: bool,
    /// llama-server executable. Unset: the newest CUDA build bundled with LM Studio.
    #[serde(default)]
    pub exe: Option<PathBuf>,
    /// Folder with the CUDA runtime DLLs, if they are not next to the executable.
    #[serde(default)]
    pub lib_dir: Option<PathBuf>,
    pub model_path: PathBuf,
    /// Chat template to use in place of the one inside the model file.
    #[serde(default)]
    pub chat_template: Option<PathBuf>,
    /// Extra arguments. Model, alias, host, port and context come from the config.
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default = "default_start_timeout")]
    pub start_timeout_secs: u64,
    /// LM Studio's address. The server is not started while LM Studio has a model
    /// loaded: two models do not fit on the GPU and would spill into slow memory.
    #[serde(default)]
    pub lmstudio_url: Option<String>,
}

fn yes() -> bool {
    true
}
fn default_start_timeout() -> u64 {
    120
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "state", content = "message", rename_all = "snake_case")]
pub enum ServerState {
    /// Not started yet; the next request starts it.
    Stopped,
    Starting,
    Ready,
    Failed(String),
}

#[derive(Debug)]
pub struct ManagedServer {
    cfg: ServerConfig,
    backend: LlamaServerConfig,
    context_tokens: u64,
    log: PathBuf,
    client: reqwest::Client,
    child: tokio::sync::Mutex<Option<Child>>,
    state: Mutex<ServerState>,
    /// Ends the child when this process goes away for any reason, including a crash.
    #[cfg(windows)]
    job: Option<job::KillOnCloseJob>,
}

enum Probe {
    Ours,
    /// Something else answers on the port.
    Other(String),
    /// Our child, still loading the model.
    Loading,
    Down,
}

impl ManagedServer {
    pub fn new(cfg: ServerConfig, backend: LlamaServerConfig, context_tokens: u64, log: PathBuf) -> Self {
        Self {
            cfg,
            backend,
            context_tokens,
            log,
            // No proxy: every address here is on this machine.
            client: reqwest::Client::builder().no_proxy().connect_timeout(LOCAL_CONNECT).timeout(Duration::from_secs(3)).build().unwrap_or_default(),
            child: tokio::sync::Mutex::new(None),
            state: Mutex::new(ServerState::Stopped),
            #[cfg(windows)]
            job: job::KillOnCloseJob::new(),
        }
    }

    pub fn state(&self) -> ServerState {
        self.state.lock().unwrap().clone()
    }

    pub fn log_path(&self) -> &Path {
        &self.log
    }

    /// Process id of the server, if this process started it.
    pub async fn pid(&self) -> Option<u32> {
        self.child.lock().await.as_ref().and_then(Child::id)
    }

    fn set(&self, s: ServerState) {
        *self.state.lock().unwrap() = s;
    }

    /// Returns once the server answers with the model loaded, starting it if needed.
    pub async fn ensure(&self) -> Result<(), String> {
        // One caller starts the server; the others wait here for it.
        let mut child = self.child.lock().await;
        let r = self.ensure_locked(&mut child).await;
        self.set(match &r {
            Ok(()) => ServerState::Ready,
            Err(e) => ServerState::Failed(e.clone()),
        });
        r
    }

    async fn ensure_locked(&self, child: &mut Option<Child>) -> Result<(), String> {
        if let Some(c) = child
            && let Ok(Some(status)) = c.try_wait()
        {
            tracing::warn!(%status, "llama-server exited; starting it again");
            *child = None;
        }
        match self.probe().await {
            Probe::Ours => return Ok(()),
            Probe::Other(what) => return Err(format!("{} is used by another program ({what}); change backend.base_url in agent.toml", self.backend.base_url)),
            Probe::Loading | Probe::Down => {}
        }
        self.set(ServerState::Starting);
        let mut fresh = child.is_none();
        if fresh {
            self.refuse_if_lmstudio_is_loaded().await?;
            // Stored before waiting: if the caller is cancelled, the next one keeps waiting for it.
            *child = Some(self.spawn()?);
        }
        let deadline = Instant::now() + Duration::from_secs(self.cfg.start_timeout_secs);
        loop {
            let c = child.as_mut().expect("set above");
            if let Ok(Some(status)) = c.try_wait() {
                *child = None;
                if !fresh {
                    // An earlier server whose exit was only noticed now: start a new one.
                    fresh = true;
                    self.refuse_if_lmstudio_is_loaded().await?;
                    *child = Some(self.spawn()?);
                    continue;
                }
                return Err(format!("llama-server stopped while starting ({status}). {}", self.log_tail()));
            }
            match self.probe().await {
                Probe::Ours => return Ok(()),
                _ if Instant::now() >= deadline => {
                    let _ = c.kill().await;
                    *child = None;
                    return Err(format!("llama-server was not ready after {} s. {}", self.cfg.start_timeout_secs, self.log_tail()));
                }
                _ => tokio::time::sleep(Duration::from_millis(250)).await,
            }
        }
    }

    fn spawn(&self) -> Result<Child, String> {
        let (exe, lib_dir) = self.resolve_exe()?;
        if !self.cfg.model_path.is_file() {
            return Err(format!("model file {} not found (server.model_path in agent.toml)", self.cfg.model_path.display()));
        }
        let url = reqwest::Url::parse(&self.backend.base_url).map_err(|e| format!("backend.base_url: {e}"))?;
        let port = url.port_or_known_default().ok_or("backend.base_url has no port")?;
        if !matches!(url.host_str(), Some("127.0.0.1" | "localhost")) {
            return Err(format!("the managed server only listens on this machine; backend.base_url is {}", self.backend.base_url));
        }
        if let Some(d) = self.log.parent() {
            std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
        }
        let log = std::fs::File::create(&self.log).map_err(|e| format!("{}: {e}", self.log.display()))?;
        let log2 = log.try_clone().map_err(|e| e.to_string())?;
        let mut cmd = Command::new(&exe);
        cmd.arg("-m")
            .arg(&self.cfg.model_path)
            .args(["--alias", &self.backend.model, "--host", "127.0.0.1", "--port", &port.to_string(), "-c", &self.context_tokens.to_string()])
            .args(&self.cfg.args);
        if let Some(t) = &self.cfg.chat_template {
            if !t.is_file() {
                return Err(format!("chat template {} not found (server.chat_template in agent.toml)", t.display()));
            }
            cmd.arg("--chat-template-file").arg(t);
        }
        cmd.stdin(Stdio::null())
            .stdout(log)
            .stderr(log2)
            .kill_on_drop(true);
        if let Some(d) = lib_dir {
            let mut path = std::ffi::OsString::from(d);
            if let Some(p) = std::env::var_os("PATH") {
                path.push(if cfg!(windows) { ";" } else { ":" });
                path.push(p);
            }
            cmd.env("PATH", path);
        }
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let child = cmd.spawn().map_err(|e| format!("cannot start {}: {e}", exe.display()))?;
        #[cfg(windows)]
        if let (Some(job), Some(h)) = (&self.job, child.raw_handle())
            && !job.assign(h)
        {
            tracing::warn!("could not tie llama-server to this process; it may outlive a crash");
        }
        tracing::info!(exe = %exe.display(), port, "started llama-server");
        Ok(child)
    }

    fn resolve_exe(&self) -> Result<(PathBuf, Option<PathBuf>), String> {
        if let Some(e) = &self.cfg.exe {
            return if e.is_file() { Ok((e.clone(), self.cfg.lib_dir.clone())) } else { Err(format!("{} not found (server.exe in agent.toml)", e.display())) };
        }
        let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).ok_or("no home folder")?;
        let backends = PathBuf::from(home).join(".lmstudio").join("extensions").join("backends");
        find_bundled(&backends)
            .map(|(exe, lib)| (exe, self.cfg.lib_dir.clone().or(lib)))
            .ok_or_else(|| format!("no CUDA llama-server under {}; set server.exe in agent.toml", backends.display()))
    }

    async fn probe(&self) -> Probe {
        let base = self.backend.base_url.trim_end_matches('/');
        let resp = match self.client.get(format!("{base}/models")).send().await {
            Ok(r) => r,
            Err(_) => return Probe::Down,
        };
        let status = resp.status();
        // llama-server answers 503 while it loads the model.
        if status.as_u16() == 503 {
            return Probe::Loading;
        }
        let ids: Vec<String> = match resp.json::<Value>().await {
            Ok(v) => v["data"].as_array().map(|a| a.iter().filter_map(|m| m["id"].as_str().map(str::to_string)).collect()).unwrap_or_default(),
            Err(_) => return Probe::Other(format!("HTTP {status}")),
        };
        if !ids.contains(&self.backend.model) {
            return Probe::Other(format!("models: {}", ids.join(", ")));
        }
        // /v1/models can answer before the model is ready.
        let root = base.strip_suffix("/v1").unwrap_or(base);
        match self.client.get(format!("{root}/health")).send().await {
            Ok(r) if r.status().is_success() => Probe::Ours,
            Ok(_) => Probe::Loading,
            Err(_) => Probe::Down,
        }
    }

    async fn refuse_if_lmstudio_is_loaded(&self) -> Result<(), String> {
        let Some(url) = &self.cfg.lmstudio_url else { return Ok(()) };
        let Ok(r) = self.client.get(format!("{}/api/v0/models", url.trim_end_matches('/'))).send().await else { return Ok(()) };
        let Ok(v) = r.json::<Value>().await else { return Ok(()) };
        let loaded: Vec<&str> =
            v["data"].as_array().into_iter().flatten().filter(|m| m["state"] == "loaded").filter_map(|m| m["id"].as_str()).collect();
        if loaded.is_empty() {
            return Ok(());
        }
        Err(format!("LM Studio has {} loaded, and both models do not fit on the GPU. Eject it in LM Studio (or run: lms unload --all), then try again", loaded.join(", ")))
    }

    fn log_tail(&self) -> String {
        let text = std::fs::read(&self.log).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        let pick = lines.iter().rev().find(|l| l.to_lowercase().contains("error") || l.contains(" E ")).or(lines.last());
        format!("{} (log: {})", pick.map_or("", |l| l.trim()), self.log.display())
    }
}

/// The newest `llama.cpp-*-nvidia-cuda*` build with a llama-server, and LM Studio's CUDA DLL folder.
fn find_bundled(backends: &Path) -> Option<(PathBuf, Option<PathBuf>)> {
    let newest = |dir: &Path, want: &dyn Fn(&str) -> bool, file: Option<&str>| {
        std::fs::read_dir(dir)
            .ok()?
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let p = e.path();
                (want(&name) && file.is_none_or(|f| p.join(f).is_file())).then(|| (version_key(&name), p))
            })
            .max()
            .map(|(_, p)| p)
    };
    let exe = if cfg!(windows) { "llama-server.exe" } else { "llama-server" };
    let build = newest(backends, &|n| n.starts_with("llama.cpp-") && n.contains("nvidia-cuda"), Some(exe))?;
    let lib = newest(&backends.join("vendor"), &|n| n.contains("llama-cuda"), None);
    Some((build.join(exe), lib))
}

/// Numbers after the last '-' ("…-avx2-2.89.0" → [2, 89, 0]), so 2.100 sorts above 2.89.
fn version_key(name: &str) -> Vec<u64> {
    name.rsplit('-').next().unwrap_or("").split(|c: char| !c.is_ascii_digit()).filter_map(|p| p.parse().ok()).collect()
}

/// [`LlamaServerBackend`] over a [`ManagedServer`].
pub struct ManagedBackend {
    inner: LlamaServerBackend,
    server: Arc<ManagedServer>,
}

impl ManagedBackend {
    pub fn new(server: Arc<ManagedServer>) -> Self {
        Self { inner: LlamaServerBackend::new(server.backend.clone()), server }
    }
}

#[async_trait]
impl Backend for ManagedBackend {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn model_id(&self) -> &str {
        self.inner.model_id()
    }

    async fn chat_stream(&self, req: ChatRequest) -> Result<BoxStream<'static, Result<BackendEvent, BackendError>>, BackendError> {
        self.server.ensure().await.map_err(BackendError::Server)?;
        self.inner.chat_stream(req).await
    }

    async fn health(&self) -> Result<HealthInfo, BackendError> {
        self.inner.health().await
    }

    async fn loaded_context(&self) -> Option<u64> {
        // Asked at the start of a run, before a request has started the server. We
        // pass -c ourselves, so a server that is not up yet has the configured size.
        self.inner.loaded_context().await
    }

    async fn tokenize(&self, text: &str) -> Result<Option<usize>, BackendError> {
        self.inner.tokenize(text).await
    }
}

#[cfg(windows)]
mod job {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};

    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };

    /// Windows closes the handle when this process ends, however it ends, and
    /// that kills the processes in the job.
    #[derive(Debug)]
    pub struct KillOnCloseJob(OwnedHandle);

    impl KillOnCloseJob {
        pub fn new() -> Option<Self> {
            // SAFETY: null attributes and name are allowed; the handle is checked and then owned.
            unsafe {
                let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if h.is_null() {
                    return None;
                }
                let job = Self(OwnedHandle::from_raw_handle(h as RawHandle));
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(h, JobObjectExtendedLimitInformation, (&raw const info).cast(), size_of_val(&info) as u32);
                (ok != 0).then_some(job)
            }
        }

        pub fn assign(&self, process: RawHandle) -> bool {
            // SAFETY: both handles are open: the job is owned, the process belongs to a live Child.
            unsafe { AssignProcessToJobObject(self.0.as_raw_handle() as _, process as _) != 0 }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Answers every request on a free port with `body` and returns the root URL.
    async fn serve(body: &'static str) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
            }
        });
        url
    }

    fn server(root: &str, lmstudio: Option<String>, dir: &Path) -> ManagedServer {
        let cfg = ServerConfig { enabled: true, exe: Some(dir.join("missing.exe")), lib_dir: None, model_path: dir.join("m.gguf"), chat_template: None, args: vec![], start_timeout_secs: 2, lmstudio_url: lmstudio };
        let backend = LlamaServerConfig { id: "llama-server".into(), base_url: format!("{root}/v1"), model: "m".into(), send_chat_template_kwargs: true };
        ManagedServer::new(cfg, backend, 4096, dir.join("logs").join("server.log"))
    }

    #[tokio::test]
    async fn a_closed_port_is_noticed_quickly() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let root = format!("http://{}", l.local_addr().unwrap());
        drop(l);
        let s = server(&root, Some(root.clone()), &std::env::temp_dir());
        let t = Instant::now();
        assert!(matches!(s.probe().await, Probe::Down));
        s.refuse_if_lmstudio_is_loaded().await.unwrap();
        assert_eq!(LlamaServerBackend::new(s.backend.clone()).loaded_context().await, None);
        assert!(t.elapsed() < Duration::from_millis(1500), "took {:?}", t.elapsed());
    }

    #[tokio::test]
    async fn reuses_a_running_server_and_refuses_a_foreign_one() {
        let dir = std::env::temp_dir();
        let ours = server(&serve(r#"{"data":[{"id":"m"}]}"#).await, None, &dir);
        ours.ensure().await.unwrap();
        assert_eq!(ours.state(), ServerState::Ready);
        assert!(ours.child.lock().await.is_none(), "nothing was started");

        let other = server(&serve(r#"{"data":[{"id":"x"}]}"#).await, None, &dir);
        let e = other.ensure().await.unwrap_err();
        assert!(e.contains("used by another program (models: x)"), "{e}");
    }

    #[tokio::test]
    async fn does_not_start_next_to_a_loaded_lmstudio_model() {
        let dir = std::env::temp_dir();
        let lms = serve(r#"{"data":[{"id":"big","state":"loaded"},{"id":"idle","state":"not-loaded"}]}"#).await;
        let s = server("http://127.0.0.1:9", Some(lms), &dir);
        let e = s.ensure().await.unwrap_err();
        assert!(e.contains("LM Studio has big loaded"), "{e}");
        assert_eq!(s.state(), ServerState::Failed(e));

        let lms = serve(r#"{"data":[{"id":"idle","state":"not-loaded"}]}"#).await;
        let e = server("http://127.0.0.1:9", Some(lms), &dir).ensure().await.unwrap_err();
        assert!(e.contains("missing.exe not found"), "{e}");
    }

    #[test]
    fn newest_bundled_build_wins() {
        assert!(version_key("llama.cpp-win-x86_64-nvidia-cuda12-avx2-2.100.0") > version_key("llama.cpp-win-x86_64-nvidia-cuda12-avx2-2.89.0"));
        assert!(version_key("win-llama-cuda12-vendor-v3") > version_key("win-llama-cuda12-vendor-v2"));
    }
}
