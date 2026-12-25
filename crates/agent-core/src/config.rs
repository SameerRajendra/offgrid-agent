//! `configs/agent.toml`: backend, sampling profiles, workspace, sandbox, data dir.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use backends::{Backend, LlamaServerBackend, LlamaServerConfig, ManagedBackend, ManagedServer, SamplingProfile, ServerConfig};
use serde::{Deserialize, Serialize};
use tools::SandboxConfig;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AllowedRootEntry {
    pub path: String,
    /// "config" (from agent.toml) or "user" (added at runtime in SQLite).
    pub source: String,
    pub is_workspace: bool,
    pub exists: bool,
    /// Where this folder is mounted inside the WSL sandbox (e.g. `/mounts/downloads`), if enabled.
    #[serde(default)]
    pub sandbox_mount: Option<String>,
    #[serde(default)]
    pub sandbox_readonly: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BackendConfig {
    pub id: String,
    pub base_url: String,
    pub model: String,
    #[serde(default = "yes")]
    pub send_chat_template_kwargs: bool,
    /// The server's context window (LM Studio: the `-c` the model was loaded with).
    #[serde(default = "default_ctx")]
    pub context_tokens: u64,
}

fn default_ctx() -> u64 {
    32_768
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct AgentSettings {
    #[serde(default = "default_step_cap")]
    pub step_cap: u32,
    pub system_prompt: PathBuf,
    #[serde(default = "default_tool_chars")]
    pub max_tool_output_chars: usize,
    #[serde(default)]
    pub auto_approve_writes: bool,
    /// Name of the default sampling profile.
    pub profile: String,
    /// Compact the context when the prompt passes this share of the budget.
    #[serde(default = "default_compact")]
    pub compact_ratio: f64,
    /// MCP servers (`mcp.toml`, with `mcp-tiers.toml` next to it). A missing file means none.
    #[serde(default = "default_mcp")]
    pub mcp_config: PathBuf,
}

fn default_mcp() -> PathBuf {
    PathBuf::from("mcp.toml")
}

fn default_compact() -> f64 {
    0.85
}

fn default_step_cap() -> u32 {
    12
}
fn default_tool_chars() -> usize {
    12_000
}

#[derive(Debug, Clone, Deserialize)]
pub struct WorkspaceConfig {
    pub path: PathBuf,
    #[serde(default)]
    pub extra_roots: Vec<PathBuf>,
    /// When true, native file tools can read/write any local path (writes outside
    /// the workspace are still `Dangerous` and always ask for approval).
    #[serde(default)]
    pub allow_all_folders: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DataConfig {
    pub dir: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AgentConfig {
    pub backend: BackendConfig,
    /// The llama-server this agent runs itself. Missing or disabled: `backend`
    /// is a server someone else runs (LM Studio).
    #[serde(default)]
    pub server: Option<ServerConfig>,
    /// Built from `server` on load; shared by every clone of this config.
    #[serde(skip)]
    pub managed: Option<Arc<ManagedServer>>,
    pub agent: AgentSettings,
    pub profiles: BTreeMap<String, SamplingProfile>,
    pub workspace: WorkspaceConfig,
    #[serde(default)]
    pub sandbox: SandboxConfig,
    pub data: DataConfig,
    /// Background sync of the local mail cache (M2b).
    #[serde(default)]
    pub mail: tools::mail::MailConfig,
    /// Index of documents and the calendar (docs/rag.md).
    #[serde(default)]
    pub rag: rag::RagConfig,
    /// Opened from `rag` on load when it is enabled; shared by every clone of this config.
    #[serde(skip)]
    pub rag_service: Option<Arc<rag::RagService>>,
    /// File this config was loaded from.
    #[serde(skip)]
    pub source: PathBuf,
}

impl AgentConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let mut cfg: AgentConfig = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        let base = path.parent().unwrap_or(Path::new("."));
        if cfg.agent.system_prompt.is_relative() {
            cfg.agent.system_prompt = base.join(&cfg.agent.system_prompt);
        }
        if cfg.agent.mcp_config.is_relative() {
            cfg.agent.mcp_config = base.join(&cfg.agent.mcp_config);
        }
        if cfg.mail.triage.is_relative() {
            cfg.mail.triage = base.join(&cfg.mail.triage);
        }
        if let Some(t) = cfg.server.as_mut().and_then(|s| s.chat_template.as_mut())
            && t.is_relative()
        {
            *t = base.join(&*t);
        }
        for (name, p) in cfg.profiles.iter_mut() {
            p.name = name.clone();
        }
        if !cfg.profiles.contains_key(&cfg.agent.profile) {
            bail!("agent.profile = {:?} is not defined under [profiles]", cfg.agent.profile);
        }
        cfg.source = path.to_path_buf();
        cfg.managed = cfg.server.clone().filter(|s| s.enabled).map(|s| {
            let log = cfg.data.dir.join("logs").join("llama-server.log");
            Arc::new(ManagedServer::new(s, cfg.llama_server(), cfg.backend.context_tokens, log))
        });
        if cfg.rag.enabled {
            // Without its index the agent still works, so this is not fatal.
            match rag::RagService::open(&cfg.rag, &cfg.data.dir) {
                Ok(s) => cfg.rag_service = Some(Arc::new(s)),
                Err(e) => tracing::warn!("the document index is unavailable: {e:#}"),
            }
        }
        Ok(cfg)
    }

    /// Starts the configured MCP servers. Failures are in the hub's status, not errors.
    pub async fn connect_mcp(&self) -> Result<tools::mcp::McpHub> {
        let cfg = tools::mcp::McpConfig::load(&self.agent.mcp_config)?;
        Ok(tools::mcp::McpHub::connect(&cfg).await)
    }

    /// `AGENT_CONFIG`, else `configs/agent.toml` in the current folder or any
    /// ancestor of it or of the executable.
    pub fn find_default() -> Option<PathBuf> {
        if let Ok(p) = std::env::var("AGENT_CONFIG") {
            return Some(PathBuf::from(p));
        }
        let starts = [std::env::current_dir().ok(), std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf))];
        for start in starts.into_iter().flatten() {
            for dir in start.ancestors() {
                let c = dir.join("configs").join("agent.toml");
                if c.is_file() {
                    return Some(c);
                }
            }
        }
        None
    }

    pub fn profile(&self, name: Option<&str>) -> Result<SamplingProfile> {
        let n = name.unwrap_or(&self.agent.profile);
        self.profiles.get(n).cloned().with_context(|| format!("unknown profile {n:?}; have {:?}", self.profiles.keys().collect::<Vec<_>>()))
    }

    /// The model backend: over our own llama-server when `[server]` is on.
    pub fn build_backend(&self) -> Arc<dyn Backend> {
        match &self.managed {
            Some(m) => Arc::new(ManagedBackend::new(m.clone())),
            None => Arc::new(LlamaServerBackend::new(self.llama_server())),
        }
    }

    pub fn llama_server(&self) -> LlamaServerConfig {
        LlamaServerConfig {
            id: self.backend.id.clone(),
            base_url: self.backend.base_url.clone(),
            model: self.backend.model.clone(),
            send_chat_template_kwargs: self.backend.send_chat_template_kwargs,
        }
    }

    pub fn traces_dir(&self) -> PathBuf {
        self.data.dir.join("traces")
    }

    /// Opens `<data>/agent.db` and the artifact store.
    pub fn open_store(&self) -> Result<store::Store> {
        store::Store::open(&self.data.dir)
    }

    /// Merges `workspace.extra_roots` from config with folders added at runtime
    /// in SQLite. Missing extra folders are logged and skipped so startup does
    /// not fail if an external drive is unplugged.
    pub fn effective_extra_roots(&self, store: Option<&store::Store>) -> Vec<PathBuf> {
        let mut raw: Vec<PathBuf> = self.workspace.extra_roots.clone();
        if let Some(st) = store
            && let Ok(saved) = st.list_allowed_roots()
        {
            raw.extend(saved.into_iter().map(PathBuf::from));
        }
        let ws = dunce::canonicalize(&self.workspace.path).ok();
        let mut out = Vec::new();
        for p in raw {
            match dunce::canonicalize(&p) {
                Ok(c) if c.is_dir() => {
                    if ws.as_ref() != Some(&c) && !out.contains(&c) {
                        out.push(c);
                    }
                }
                Ok(_) => tracing::warn!(path = %p.display(), "allowed folder is not a directory; skipping"),
                Err(e) => tracing::warn!(path = %p.display(), "allowed folder unavailable ({e}); skipping"),
            }
        }
        out
    }

    /// Full list of roots for UI/CLI display, including missing entries so the
    /// user can remove them.
    pub fn allowed_root_entries(&self, store: &store::Store) -> Result<Vec<AllowedRootEntry>> {
        let mounts = store.list_sandbox_mounts().unwrap_or_default();
        let mount_for = |p: &Path, is_ws: bool| -> (Option<String>, bool) {
            if is_ws {
                return (Some(self.sandbox.mount.clone()), false);
            }
            let c = dunce::canonicalize(p).ok();
            for m in &mounts {
                let mc = dunce::canonicalize(&m.path).ok();
                if m.path == p.display().to_string() || (c.is_some() && c == mc) {
                    return (Some(format!("{}/{}", tools::shell::SANDBOX_MOUNTS_DIR, m.mount_name)), m.readonly);
                }
            }
            (None, false)
        };
        let mut out = Vec::new();
        let ws_canon = dunce::canonicalize(&self.workspace.path).ok();
        let mut seen: Vec<PathBuf> = Vec::new();
        let (ws_m, ws_ro) = mount_for(&self.workspace.path, true);
        out.push(AllowedRootEntry {
            path: ws_canon.as_deref().unwrap_or(&self.workspace.path).display().to_string(),
            source: "config".into(),
            is_workspace: true,
            exists: self.workspace.path.is_dir(),
            sandbox_mount: ws_m,
            sandbox_readonly: ws_ro,
        });
        if let Some(c) = &ws_canon {
            seen.push(c.clone());
        }
        for p in &self.workspace.extra_roots {
            let c = dunce::canonicalize(p).ok();
            if let Some(cc) = &c
                && seen.contains(cc)
            {
                continue;
            }
            if let Some(cc) = &c {
                seen.push(cc.clone());
            }
            let shown = c.as_deref().unwrap_or(p);
            let (sm, sro) = mount_for(shown, false);
            out.push(AllowedRootEntry {
                path: shown.display().to_string(),
                source: "config".into(),
                is_workspace: false,
                exists: p.is_dir(),
                sandbox_mount: sm,
                sandbox_readonly: sro,
            });
        }
        for s in store.list_allowed_roots()? {
            let p = PathBuf::from(&s);
            let c = dunce::canonicalize(&p).ok();
            if let Some(cc) = &c
                && seen.contains(cc)
            {
                continue;
            }
            if let Some(cc) = &c {
                seen.push(cc.clone());
            }
            let shown = c.as_deref().unwrap_or(&p);
            let (sm, sro) = mount_for(shown, false);
            out.push(AllowedRootEntry {
                path: shown.display().to_string(),
                source: "user".into(),
                is_workspace: false,
                exists: p.is_dir(),
                sandbox_mount: sm,
                sandbox_readonly: sro,
            });
        }
        Ok(out)
    }

    /// Extra allowed folders that are enabled for WSL sandbox mounting (existing dirs only).
    pub fn effective_sandbox_mounts(&self, store: Option<&store::Store>) -> Vec<tools::shell::SandboxMount> {
        let Some(st) = store else { return Vec::new() };
        let allowed = self.effective_extra_roots(Some(st));
        let Ok(rows) = st.list_sandbox_mounts() else { return Vec::new() };
        let mut out = Vec::new();
        for r in rows {
            let Ok(c) = dunce::canonicalize(&r.path) else {
                tracing::warn!(path = %r.path, "sandbox mount folder unavailable; skipping");
                continue;
            };
            if allowed.contains(&c) {
                out.push(tools::shell::SandboxMount { host_path: c.display().to_string(), mount_name: r.mount_name, readonly: r.readonly });
            }
        }
        out
    }

    /// Mounts (`Some(readonly)`), updates ro/rw mode, or unmounts (`None`) an extra
    /// allowed folder in the WSL sandbox (`agent-sandbox`).
    pub async fn set_sandbox_mount(&self, store: &store::Store, input: &str, readonly: Option<bool>) -> Result<()> {
        let trimmed = input.trim();
        let canon = dunce::canonicalize(trimmed).unwrap_or_else(|_| PathBuf::from(trimmed));
        let key = canon.display().to_string();
        let prev = store.list_sandbox_mounts()?;
        let prev_row = prev.iter().find(|r| r.path == key || r.path == trimmed).cloned();
        match readonly {
            None => {
                if let Some(ref r) = prev_row {
                    store.remove_sandbox_mount(&r.path)?;
                } else {
                    store.remove_sandbox_mount(&key)?;
                }
            }
            Some(ro) => {
                if !canon.is_dir() {
                    bail!("folder does not exist: {key}");
                }
                if !self.effective_extra_roots(Some(store)).contains(&canon) {
                    bail!("{key} must be an extra allowed folder before mounting it in the sandbox");
                }
                let name = match &prev_row {
                    Some(r) => r.mount_name.clone(),
                    None => unique_mount_name(&canon, &prev),
                };
                store.upsert_sandbox_mount(&key, &name, ro)?;
            }
        }
        let active = self.effective_sandbox_mounts(Some(store));
        if let Err(e) = tools::shell::sync_sandbox_mounts(&self.sandbox, &active).await {
            // Roll back SQLite so it stays in sync with /etc/fstab.
            match prev_row {
                Some(r) => {
                    let _ = store.upsert_sandbox_mount(&r.path, &r.mount_name, r.readonly);
                }
                None => {
                    let _ = store.remove_sandbox_mount(&key);
                }
            }
            bail!("{e}");
        }
        Ok(())
    }

    /// Validates, canonicalizes and saves a user-added allowed folder.
    /// Returns the canonical path string.
    pub fn add_allowed_root(&self, store: &store::Store, input: &str) -> Result<String> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            bail!("folder path is empty");
        }
        let canon = dunce::canonicalize(trimmed).with_context(|| format!("folder does not exist: {trimmed}"))?;
        if !canon.is_dir() {
            bail!("not a directory: {}", canon.display());
        }
        if let Ok(ws) = dunce::canonicalize(&self.workspace.path)
            && ws == canon
        {
            bail!("{} is already the workspace", canon.display());
        }
        for p in &self.workspace.extra_roots {
            if dunce::canonicalize(p).ok().as_ref() == Some(&canon) {
                bail!("{} is already configured in agent.toml", canon.display());
            }
        }
        let s = canon.display().to_string();
        if !store.add_allowed_root(&s)? {
            bail!("{s} is already in allowed folders");
        }
        Ok(s)
    }
}

fn unique_mount_name(path: &Path, existing: &[store::SandboxMountRow]) -> String {
    let base = tools::shell::slugify_mount_name(path);
    if !existing.iter().any(|r| r.mount_name == base) {
        return base;
    }
    for n in 2..=999 {
        let cand = format!("{base}-{n}");
        if !existing.iter().any(|r| r.mount_name == cand) {
            return cand;
        }
    }
    format!("m-{}", crate::agent_loop::short_id())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manages_extra_roots_and_skips_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let docs = tmp.path().join("docs");
        let gone = tmp.path().join("gone");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&docs).unwrap();
        let cfg = AgentConfig {
            backend: BackendConfig { id: "m".into(), base_url: "http://x".into(), model: "m".into(), send_chat_template_kwargs: false, context_tokens: 4096 },
            server: None,
            managed: None,
            agent: AgentSettings { step_cap: 4, system_prompt: "s".into(), max_tool_output_chars: 1000, auto_approve_writes: false, profile: "fast".into(), compact_ratio: 0.75, mcp_config: "m".into() },
            profiles: BTreeMap::new(),
            workspace: WorkspaceConfig { path: ws.clone(), extra_roots: vec![], allow_all_folders: false },
            sandbox: SandboxConfig::default(),
            data: DataConfig { dir: tmp.path().join("data") },
            rag: Default::default(),
            rag_service: None,
            mail: Default::default(),
            source: PathBuf::new(),
        };
        let st = store::Store::open_in_memory(&tmp.path().join("art")).unwrap();
        let added = cfg.add_allowed_root(&st, docs.to_str().unwrap()).unwrap();
        assert!(cfg.add_allowed_root(&st, docs.to_str().unwrap()).is_err(), "duplicate rejected");
        assert!(cfg.add_allowed_root(&st, ws.to_str().unwrap()).is_err(), "workspace rejected");
        assert!(cfg.add_allowed_root(&st, gone.to_str().unwrap()).is_err(), "missing rejected");
        st.add_allowed_root(gone.to_str().unwrap()).unwrap();

        let effective = cfg.effective_extra_roots(Some(&st));
        assert_eq!(effective, vec![dunce::canonicalize(&docs).unwrap()]);
        let entries = cfg.allowed_root_entries(&st).unwrap();
        assert_eq!(entries.len(), 3);
        assert!(entries[0].is_workspace);
        assert_eq!(entries[1].path, added);
        assert!(entries[1].exists);
        assert!(!entries[2].exists);
    }
}
