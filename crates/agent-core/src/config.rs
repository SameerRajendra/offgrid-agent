//! `configs/agent.toml`: backend, sampling profiles, workspace, sandbox, data dir.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use backends::{LlamaServerConfig, SamplingProfile};
use serde::Deserialize;
use tools::SandboxConfig;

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
}
