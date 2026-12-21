//! `configs/agent.toml`: backend, sampling profiles, workspace, sandbox, data dir.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use backends::{LlamaServerConfig, SamplingProfile};
use serde::{Deserialize, Serialize};
use tools::SandboxConfig;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AllowedRootEntry {
    pub path: String,
    /// "config" (from agent.toml) or "user" (added at runtime in SQLite).
    pub source: String,
    pub is_workspace: bool,
    pub exists: bool,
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
    0.75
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
}

#[derive(Debug, Clone, Deserialize)]
pub struct DataConfig {
    pub dir: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AgentConfig {
    pub backend: BackendConfig,
    pub agent: AgentSettings,
    pub profiles: BTreeMap<String, SamplingProfile>,
    pub workspace: WorkspaceConfig,
    #[serde(default)]
    pub sandbox: SandboxConfig,
    pub data: DataConfig,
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
        for (name, p) in cfg.profiles.iter_mut() {
            p.name = name.clone();
        }
        if !cfg.profiles.contains_key(&cfg.agent.profile) {
            bail!("agent.profile = {:?} is not defined under [profiles]", cfg.agent.profile);
        }
        cfg.source = path.to_path_buf();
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
        let mut out = Vec::new();
        let ws_canon = dunce::canonicalize(&self.workspace.path).ok();
        let mut seen: Vec<PathBuf> = Vec::new();
        out.push(AllowedRootEntry {
            path: ws_canon.as_deref().unwrap_or(&self.workspace.path).display().to_string(),
            source: "config".into(),
            is_workspace: true,
            exists: self.workspace.path.is_dir(),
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
            out.push(AllowedRootEntry {
                path: c.as_deref().unwrap_or(p).display().to_string(),
                source: "config".into(),
                is_workspace: false,
                exists: p.is_dir(),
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
            out.push(AllowedRootEntry {
                path: c.as_deref().unwrap_or(&p).display().to_string(),
                source: "user".into(),
                is_workspace: false,
                exists: p.is_dir(),
            });
        }
        Ok(out)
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
            agent: AgentSettings { step_cap: 4, system_prompt: "s".into(), max_tool_output_chars: 1000, auto_approve_writes: false, profile: "fast".into(), compact_ratio: 0.75, mcp_config: "m".into() },
            profiles: BTreeMap::new(),
            workspace: WorkspaceConfig { path: ws.clone(), extra_roots: vec![] },
            sandbox: SandboxConfig::default(),
            data: DataConfig { dir: tmp.path().join("data") },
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
