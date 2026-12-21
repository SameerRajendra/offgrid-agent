//! MCP client: starts the stdio servers listed in `configs/mcp.toml` and
//! exposes their tools as `<server>__<tool>`.
//!
//! Tier of each tool: an entry in `configs/mcp-tiers.toml` wins; otherwise a
//! `readOnlyHint` makes it Read; anything else is Dangerous.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use rmcp::model::{CallToolRequestParams, ContentBlock};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::TokioChildProcess;
use rmcp::transport::child_process::process_wrap::tokio::{CommandWrap, KillOnDrop};
#[cfg(windows)]
use rmcp::transport::child_process::process_wrap::tokio::CreationFlags;
use rmcp::ServiceExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{RiskTier, Tool, ToolCtx, ToolResult};

#[derive(Debug, Clone, Deserialize)]
pub struct McpServerConfig {
    /// Prefix of the server's tools; letters, digits, `-` and `_`.
    pub name: String,
    pub command: PathBuf,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Per-call timeout.
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
}

fn yes() -> bool {
    true
}
fn default_timeout() -> u64 {
    60
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct McpConfig {
    #[serde(default)]
    pub servers: Vec<McpServerConfig>,
    /// server → tool → "read" | "write" | "dangerous"
    #[serde(skip)]
    pub tiers: HashMap<String, HashMap<String, String>>,
}

impl McpConfig {
    /// Reads `mcp.toml` and, next to it, `mcp-tiers.toml`. A missing file means no servers.
    /// Relative commands are resolved against the config's folder.
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let mut cfg: McpConfig = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        let base = path.parent().unwrap_or(Path::new("."));
        for s in &mut cfg.servers {
            if s.command.is_relative() && (s.command.components().count() > 1 || base.join(&s.command).exists()) {
                s.command = base.join(&s.command);
            }
        }
        let tiers = base.join("mcp-tiers.toml");
        if tiers.exists() {
            let t = std::fs::read_to_string(&tiers).with_context(|| format!("reading {}", tiers.display()))?;
            cfg.tiers = toml::from_str(&t).with_context(|| format!("parsing {}", tiers.display()))?;
        }
        Ok(cfg)
    }
}

/// How one server came up, for `agent health` and the UI.
#[derive(Debug, Clone, Serialize)]
pub struct McpServerStatus {
    pub name: String,
    pub ok: bool,
    pub tools: Vec<String>,
    pub error: Option<String>,
}

type Client = RunningService<RoleClient, ()>;

/// The connected servers. Dropping it (and every tool) stops them.
#[derive(Default)]
pub struct McpHub {
    pub tools: Vec<Arc<dyn Tool>>,
    pub status: Vec<McpServerStatus>,
}

impl McpHub {
    /// Starts every enabled server; one that fails is reported, not fatal.
    pub async fn connect(cfg: &McpConfig) -> Self {
        let mut hub = Self::default();
        for s in cfg.servers.iter().filter(|s| s.enabled) {
            match connect_one(s, cfg.tiers.get(&s.name)).await {
                Ok(tools) => {
                    hub.status.push(McpServerStatus { name: s.name.clone(), ok: true, tools: tools.iter().map(|t| t.name().to_string()).collect(), error: None });
                    hub.tools.extend(tools);
                }
                Err(e) => {
                    tracing::warn!("MCP server {}: {e:#}", s.name);
                    hub.status.push(McpServerStatus { name: s.name.clone(), ok: false, tools: vec![], error: Some(format!("{e:#}")) });
                }
            }
        }
        hub
    }
}

fn valid_name(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

async fn connect_one(s: &McpServerConfig, tiers: Option<&HashMap<String, String>>) -> Result<Vec<Arc<dyn Tool>>> {
    anyhow::ensure!(valid_name(&s.name) && !s.name.contains("__"), "server name {:?} must be letters, digits, - or _ (no __)", s.name);
    // Flags go through process-wrap's shims, not the Command itself: rmcp adds a Windows
    // JobObject wrapper that rebuilds the creation flags from these shims, so a plain
    // `.creation_flags(CREATE_NO_WINDOW)` was dropped and a console window opened.
    let mut cmd = CommandWrap::with_new(&s.command, |c| {
        c.args(&s.args).envs(&s.env);
    });
    cmd.wrap(KillOnDrop);
    #[cfg(windows)]
    cmd.wrap(CreationFlags(0x0800_0000)); // CREATE_NO_WINDOW
    let (transport, stderr) = TokioChildProcess::builder(cmd).stderr(Stdio::piped()).spawn().with_context(|| format!("starting {}", s.command.display()))?;
    // Drain stderr into a bounded buffer so a chatty server cannot block on the pipe,
    // and keep the tail for diagnostics if handshake fails.
    let stderr_tail: Arc<std::sync::Mutex<Vec<u8>>> = Arc::default();
    if let Some(mut err_pipe) = stderr {
        let buf = stderr_tail.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            const MAX_STDERR: usize = 4096;
            let mut chunk = [0u8; 1024];
            while let Ok(n) = err_pipe.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                let mut g = buf.lock().unwrap();
                g.extend_from_slice(&chunk[..n]);
                if g.len() > MAX_STDERR {
                    let excess = g.len() - MAX_STDERR;
                    g.drain(..excess);
                }
            }
        });
    }
    let with_stderr = |ctx: &str| {
        let tail = String::from_utf8_lossy(&stderr_tail.lock().unwrap()).trim().to_string();
        if tail.is_empty() { ctx.to_string() } else { format!("{ctx} (stderr: {tail})") }
    };
    let client: Client = tokio::time::timeout(Duration::from_secs(20), ().serve(transport))
        .await
        .map_err(|_| anyhow::anyhow!(with_stderr("no handshake within 20 s")))?
        .map_err(|e| anyhow::anyhow!(with_stderr(&format!("{e:#}"))))?;
    let list = tokio::time::timeout(Duration::from_secs(20), client.list_all_tools())
        .await
        .map_err(|_| anyhow::anyhow!(with_stderr("tools/list timed out")))?
        .map_err(|e| anyhow::anyhow!(with_stderr(&format!("{e:#}"))))?;
    let client = Arc::new(client);
    let mut out: Vec<Arc<dyn Tool>> = Vec::new();
    for t in list {
        let remote = t.name.to_string();
        let name = format!("{}__{}", s.name, remote.replace(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'), "_"));
        if name.len() > 64 {
            tracing::warn!("MCP tool {name} skipped: name longer than 64 characters");
            continue;
        }
        let ann = t.annotations.as_ref();
        let tier = match tiers.and_then(|m| m.get(&remote)).map(|v| v.to_ascii_lowercase()) {
            Some(v) if v == "read" => RiskTier::Read,
            Some(v) if v == "write" => RiskTier::Write,
            Some(v) if v == "dangerous" => RiskTier::Dangerous,
            Some(v) => anyhow::bail!("mcp-tiers.toml: {}.{remote} = {v:?}; use read, write or dangerous", s.name),
            None if ann.and_then(|a| a.read_only_hint) == Some(true) => RiskTier::Read,
            None => RiskTier::Dangerous,
        };
        let desc = format!("[MCP server {}] {}", s.name, t.description.as_deref().unwrap_or("").trim());
        let desc: String = desc.chars().take(1024).collect();
        let mut schema = Value::Object((*t.input_schema).clone());
        if schema.get("type").is_none() {
            schema["type"] = "object".into();
        }
        out.push(Arc::new(McpTool {
            name: Box::leak(name.into_boxed_str()),
            description: Box::leak(desc.into_boxed_str()),
            remote,
            schema,
            tier,
            timeout: Duration::from_secs(s.timeout_secs.max(1)),
            client: client.clone(),
        }));
    }
    Ok(out)
}

pub struct McpTool {
    // Leaked once per server start; `Tool` hands out &'static names.
    name: &'static str,
    description: &'static str,
    remote: String,
    schema: Value,
    tier: RiskTier,
    timeout: Duration,
    client: Arc<Client>,
}

/// Plain text of a tool result's content blocks.
pub fn content_text(blocks: &[ContentBlock], structured: Option<&Value>) -> String {
    let mut parts: Vec<String> = blocks
        .iter()
        .map(|b| match b {
            ContentBlock::Text(t) => t.text.clone(),
            ContentBlock::Image(_) => "[image omitted]".into(),
            ContentBlock::Resource(r) => serde_json::to_string(&r.resource).unwrap_or_else(|_| "[resource]".into()),
            other => serde_json::to_string(other).unwrap_or_else(|_| "[content]".into()),
        })
        .collect();
    if parts.is_empty()
        && let Some(v) = structured
    {
        parts.push(serde_json::to_string_pretty(v).unwrap_or_default());
    }
    parts.join("\n")
}

#[async_trait]
impl Tool for McpTool {
    fn name(&self) -> &'static str {
        self.name
    }
    fn description(&self) -> &'static str {
        self.description
    }
    fn parameters(&self) -> Value {
        self.schema.clone()
    }
    fn risk(&self) -> RiskTier {
        self.tier
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolResult {
        let args = match args {
            Value::Object(m) => m,
            Value::Null => serde_json::Map::new(),
            other => return ToolResult::err(format!("arguments must be a JSON object, got {other}")),
        };
        let params = CallToolRequestParams::new(self.remote.clone()).with_arguments(args);
        let call = self.client.call_tool(params);
        let res = tokio::select! {
            r = tokio::time::timeout(self.timeout, call) => r,
            _ = ctx.cancel.cancelled() => return ToolResult::err("cancelled by user"),
        };
        match res {
            Err(_) => ToolResult::err(format!("{} did not answer within {} s", self.name, self.timeout.as_secs())),
            Ok(Err(e)) => ToolResult::err(format!("{} failed: {e}", self.name)),
            Ok(Ok(r)) => {
                let text = content_text(&r.content, r.structured_content.as_ref());
                if r.is_error == Some(true) {
                    ToolResult::err(if text.is_empty() { "the server reported an error".into() } else { text })
                } else {
                    let summary = crate::util::first_line(&text, 100);
                    ToolResult::ok(if text.is_empty() { "(no output)".into() } else { text }, summary)
                }
            }
        }
    }
}
