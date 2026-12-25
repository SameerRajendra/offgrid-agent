//! MCP client: starts the stdio servers listed in `configs/mcp.toml` and
//! exposes their tools.
//!
//! A server without `direct` exposes every tool as `<server>__<tool>`. A server
//! with `direct = [...]` exposes those tools with compacted schemas, plus
//! `<server>__call` (any other tool, by name) and `<server>__help` (a tool's
//! full schema), so a server with dozens of large schemas costs a few thousand
//! prompt tokens instead of tens of thousands.
//!
//! Every call goes through the server's policy (`configs/mcp-policy/<server>.toml`,
//! see `mcp_guard`): forbidden parameters, bulk caps, local paths, validation
//! against the real schema, and per-call tiers. Tier of a tool: an entry in
//! `configs/mcp-tiers.toml` wins; otherwise `readOnlyHint` makes it Read;
//! anything else is Dangerous.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, ContentBlock};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::TokioChildProcess;
#[cfg(windows)]
use rmcp::transport::child_process::process_wrap::tokio::CreationFlags;
use rmcp::transport::child_process::process_wrap::tokio::{CommandWrap, KillOnDrop};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::mcp_guard::{ServerPolicy, ToolPolicy, parse_tier, short_doc, truthy, validate};
use crate::{CardRow, Preview, RiskTier, Tool, ToolCtx, ToolResult};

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
    /// Tools exposed directly; the rest go through `<server>__call`. Unset:
    /// every tool is direct and there is no call/help tool.
    #[serde(default)]
    pub direct: Option<Vec<String>>,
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
    /// server → policy, from `mcp-policy/<server>.toml`.
    #[serde(skip)]
    pub policies: HashMap<String, ServerPolicy>,
}

impl McpConfig {
    /// Reads `mcp.toml` and, next to it, `mcp-tiers.toml` and `mcp-policy/`.
    /// A missing file means no servers. Relative commands are resolved against
    /// the config's folder.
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
            cfg.policies.insert(s.name.clone(), ServerPolicy::load(base, &s.name)?);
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
    pub servers: Vec<Arc<McpServer>>,
}

impl McpHub {
    /// Starts every enabled server; one that fails is reported, not fatal.
    pub async fn connect(cfg: &McpConfig) -> Self {
        let mut hub = Self::default();
        for s in cfg.servers.iter().filter(|s| s.enabled) {
            let policy = cfg.policies.get(&s.name).cloned().unwrap_or_default();
            match connect_one(s, cfg.tiers.get(&s.name), policy).await {
                Ok((server, tools)) => {
                    let mut st = McpServerStatus { name: s.name.clone(), ok: true, tools: tools.iter().map(|t| t.name().to_string()).collect(), error: None };
                    if let Err(e) = server.health().await {
                        st.ok = false;
                        st.error = Some(e);
                    }
                    hub.status.push(st);
                    hub.tools.extend(tools);
                    hub.servers.push(server);
                }
                Err(e) => {
                    tracing::warn!("MCP server {}: {e:#}", s.name);
                    hub.status.push(McpServerStatus { name: s.name.clone(), ok: false, tools: vec![], error: Some(format!("{e:#}")) });
                }
            }
        }
        hub
    }

    /// Re-checks connected servers (their health tool, when the policy names one).
    pub async fn health(servers: &[Arc<McpServer>], status: &mut [McpServerStatus]) {
        for srv in servers {
            if let Some(st) = status.iter_mut().find(|s| s.name == srv.name) {
                match srv.health().await {
                    Ok(()) => {
                        st.ok = true;
                        st.error = None;
                    }
                    Err(e) => {
                        st.ok = false;
                        st.error = Some(e);
                    }
                }
            }
        }
    }
}

fn valid_name(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn tool_name(server: &str, remote: &str) -> String {
    format!("{server}__{}", remote.replace(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'), "_"))
}

async fn connect_one(s: &McpServerConfig, tiers: Option<&HashMap<String, String>>, policy: ServerPolicy) -> Result<(Arc<McpServer>, Vec<Arc<dyn Tool>>)> {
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

    let mut remotes = BTreeMap::new();
    for t in list {
        let remote = t.name.to_string();
        if tool_name(&s.name, &remote).len() > 64 {
            tracing::warn!("MCP tool {}.{remote} skipped: name longer than 64 characters", s.name);
            continue;
        }
        let ann = t.annotations.as_ref();
        let tier = match tiers.and_then(|m| m.get(&remote)) {
            Some(v) => parse_tier(v).ok_or_else(|| anyhow::anyhow!("mcp-tiers.toml: {}.{remote} = {v:?}; use read, write or dangerous", s.name))?,
            None if ann.and_then(|a| a.read_only_hint) == Some(true) => RiskTier::Read,
            None => RiskTier::Dangerous,
        };
        let mut raw = Value::Object((*t.input_schema).clone());
        if raw.get("type").is_none() {
            raw["type"] = "object".into();
        }
        remotes.insert(
            remote.clone(),
            Remote {
                description: t.description.as_deref().unwrap_or("").trim().to_string(),
                schema: policy.full_schema(&raw),
                raw_schema: raw,
                tier,
                policy: policy.tool(&remote),
                name: remote,
            },
        );
    }
    if let Some(direct) = &s.direct {
        for d in direct {
            anyhow::ensure!(remotes.contains_key(d), "mcp.toml: {} lists direct tool {d:?}, which the server does not offer", s.name);
        }
    }
    for t in policy.tools.keys() {
        if !remotes.contains_key(t) {
            tracing::warn!("mcp-policy/{}.toml: tool {t:?} is not offered by the server", s.name);
        }
    }
    let direct: Vec<String> = match &s.direct {
        Some(d) => d.clone(),
        None => remotes.keys().cloned().collect(),
    };
    let server = Arc::new(McpServer {
        name: s.name.clone(),
        client: Arc::new(client),
        timeout: Duration::from_secs(s.timeout_secs.max(1)),
        policy,
        tools: remotes,
        direct: direct.iter().cloned().collect(),
        own_addresses: tokio::sync::OnceCell::new(),
    });

    let compact = s.direct.is_some();
    let mut out: Vec<Arc<dyn Tool>> = Vec::new();
    for remote in &direct {
        let r = &server.tools[remote];
        let desc = match (&r.policy.description, compact) {
            (Some(d), _) => d.clone(),
            (None, true) => short_doc(&r.description, 400),
            (None, false) => r.description.clone(),
        };
        let desc: String = format!("[MCP server {}] {desc}", s.name).chars().take(1024).collect();
        let schema = if compact { server.policy.compact_schema(remote, &r.raw_schema) } else { r.schema.clone() };
        out.push(Arc::new(McpTool { name: leak(tool_name(&s.name, remote)), description: leak(desc), remote: remote.clone(), schema, server: server.clone() }));
    }
    if compact {
        let others: Vec<&Remote> = server.tools.values().filter(|r| !server.direct.contains(&r.name)).collect();
        let mut catalog = String::new();
        for r in &others {
            let summary = r.policy.summary.clone().unwrap_or_else(|| short_doc(strip_boilerplate(&r.description), 100));
            catalog.push_str(&format!("\n- {} [{}]: {summary}", r.name, tier_word(r.tier)));
        }
        let call_desc = format!(
            "[MCP server {n}] Calls one of the other {n} tools by name with its arguments. Call {n}__help first to see a tool's parameters, then call this with the same parameter names. Tools:{catalog}",
            n = s.name
        );
        let names: Vec<Value> = others.iter().map(|r| Value::String(r.name.clone())).collect();
        out.push(Arc::new(McpCall {
            name: leak(format!("{}__call", s.name)),
            description: leak(call_desc),
            schema: json!({
                "type": "object",
                "properties": {
                    "tool": {"type": "string", "enum": names, "description": "Tool name from the list"},
                    "args": {"type": "object", "description": "The tool's arguments, as shown by help"}
                },
                "required": ["tool"]
            }),
            server: server.clone(),
        }));
        let all: Vec<Value> = server.tools.keys().map(|k| Value::String(k.clone())).collect();
        out.push(Arc::new(McpHelp {
            name: leak(format!("{}__help", s.name)),
            description: leak(format!("[MCP server {}] Shows a tool's full description, parameters and approval tier.", s.name)),
            schema: json!({"type": "object", "properties": {"tool": {"type": "string", "enum": all}}, "required": ["tool"]}),
            server: server.clone(),
        }));
    }
    Ok((server, out))
}

/// Tool names and descriptions are handed out as `&'static str`; they are
/// leaked once per server start.
fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

fn tier_word(t: RiskTier) -> &'static str {
    match t {
        RiskTier::Read => "read",
        RiskTier::Write => "write",
        RiskTier::Dangerous => "asks",
    }
}

/// Drops the leading "content is untrusted" sentence some servers start with,
/// so catalog summaries say what the tool does.
fn strip_boilerplate(d: &str) -> &str {
    let t = d.trim();
    if t.to_ascii_lowercase().starts_with("message content is untrusted")
        && let Some(i) = t.find(". ")
    {
        return t[i + 2..].trim_start();
    }
    t
}

struct Remote {
    name: String,
    description: String,
    /// The real schema.
    raw_schema: Value,
    /// The real schema minus forbidden parameters (validation).
    schema: Value,
    tier: RiskTier,
    policy: ToolPolicy,
}

/// One connected server with its tool definitions and policy.
pub struct McpServer {
    pub name: String,
    client: Arc<Client>,
    timeout: Duration,
    policy: ServerPolicy,
    tools: BTreeMap<String, Remote>,
    direct: HashSet<String>,
    own_addresses: tokio::sync::OnceCell<HashSet<String>>,
}

impl McpServer {
    fn risk(&self, remote: &str, args: &Value) -> RiskTier {
        match self.tools.get(remote) {
            Some(r) => self.policy.tier_for(remote, r.tier, args),
            // Unknown: the call fails before anything is sent, no need to ask.
            None => RiskTier::Read,
        }
    }

    /// Checks a call against the policy and the tool's schema.
    fn prepare(&self, remote: &str, args: Value, ctx: &ToolCtx, via: &str) -> Result<Map<String, Value>, String> {
        let Some(r) = self.tools.get(remote) else {
            return Err(format!("{} has no tool {remote:?}; see the list in {}__call", self.name, self.name));
        };
        let mut args = match args {
            Value::Object(m) => m,
            Value::Null => Map::new(),
            other => return Err(format!("arguments must be a JSON object, got {other}")),
        };
        self.policy.clean_args(&mut args);
        self.policy.check(remote, &args, &ctx.roots)?;
        let errs = validate(&r.schema, &Value::Object(args.clone()));
        if !errs.is_empty() {
            let schema = serde_json::to_string(&self.policy.compact_schema(remote, &r.raw_schema)).unwrap_or_default();
            let hint = r.policy.error_hint.as_deref().map(|h| format!(" {h}")).unwrap_or_default();
            return Err(format!("invalid arguments for {via}: {}.{hint} Parameters: {schema}", errs.join("; ")));
        }
        Ok(args)
    }

    async fn raw_call(&self, remote: &str, args: Map<String, Value>, cancel: &CancellationToken, timeout: Duration) -> Result<String, String> {
        let params = CallToolRequestParams::new(remote.to_string()).with_arguments(args);
        let call = self.client.call_tool(params);
        let res = tokio::select! {
            r = tokio::time::timeout(timeout, call) => r,
            _ = cancel.cancelled() => return Err("cancelled by user".into()),
        };
        match res {
            Err(_) => Err(format!("{}.{remote} did not answer within {} s", self.name, timeout.as_secs())),
            Ok(Err(e)) => Err(format!("{}.{remote} failed: {e}", self.name)),
            Ok(Ok(r)) => {
                let text = content_text(&r.content, r.structured_content.as_ref());
                if r.is_error == Some(true) {
                    Err(if text.is_empty() { "the server reported an error".into() } else { text })
                } else {
                    Ok(text)
                }
            }
        }
    }

    async fn call(&self, remote: &str, args: Value, ctx: &ToolCtx, via: &str) -> ToolResult {
        let args = match self.prepare(remote, args, ctx, via) {
            Ok(a) => a,
            Err(e) => return ToolResult::err(e),
        };
        match self.raw_call(remote, args, &ctx.cancel, self.timeout).await {
            Ok(mut text) => {
                let policy = self.tools.get(remote).map(|r| &r.policy);
                if policy.is_some_and(|p| p.untrusted_output) {
                    ctx.untrusted_seen.store(true, Ordering::Relaxed);
                }
                if let Some(fields) = policy.and_then(|p| p.list_fields.as_ref())
                    && let Some(listing) = crate::mcp_guard::compact_listing(&text, fields)
                {
                    text = listing;
                    if let Some(n) = policy.and_then(|p| p.list_note.as_ref()) {
                        text.push_str(&format!("\n\n({n})"));
                    }
                }
                let summary = crate::util::first_line(&text, 100);
                ToolResult::ok(if text.is_empty() { "(no output)".into() } else { text }, summary)
            }
            Err(e) => ToolResult::err(e),
        }
    }

    /// For background jobs (mail sync): one call to a tool tiered Read, its
    /// result parsed as JSON. Anything that could change data is refused here,
    /// so a job can never send, move or delete. `{"error": ...}` becomes Err.
    pub async fn call_json(&self, tool: &str, args: Value, timeout: Duration) -> Result<Value, String> {
        let remote = self.tools.get(tool).ok_or_else(|| format!("{}.{tool} does not exist", self.name))?;
        if remote.tier != RiskTier::Read || self.policy.tier_for(tool, remote.tier, &args) != RiskTier::Read {
            return Err(format!("{}.{tool} is not a read-only tool; background jobs may not call it", self.name));
        }
        let Value::Object(map) = args else { return Err("arguments must be an object".into()) };
        let text = self.raw_call(tool, map, &CancellationToken::new(), timeout).await?;
        let v: Value = serde_json::from_str(text.trim()).map_err(|e| format!("{}.{tool} returned non-JSON ({e}): {}", self.name, crate::util::first_line(&text, 200)))?;
        if let Some(e) = v.get("error").and_then(Value::as_str) {
            return Err(e.to_string());
        }
        Ok(v)
    }

    /// The health tool answers (the server may be up while its app is closed).
    pub async fn health(&self) -> Result<(), String> {
        let Some(h) = &self.policy.health else { return Ok(()) };
        self.raw_call(h, Map::new(), &CancellationToken::new(), Duration::from_secs(10))
            .await
            .map(|_| ())
            .map_err(|e| format!("not answering: {}", crate::util::first_line(&e, 160)))
    }

    /// A quick lookup for a preview; failures just leave the detail out.
    async fn lookup(&self, remote: &str, args: Value) -> Option<String> {
        if !self.tools.contains_key(remote) {
            return None;
        }
        let Value::Object(m) = args else { return None };
        self.raw_call(remote, m, &CancellationToken::new(), Duration::from_secs(6)).await.ok()
    }

    async fn own_addresses(&self) -> &HashSet<String> {
        self.own_addresses.get_or_init(|| async { self.lookup("listAccounts", json!({})).await.map(|t| emails(&t)).unwrap_or_default() }).await
    }

    /// For each address: Some(true) when known (yours, a contact, or `also_known`),
    /// Some(false) when new, None when it could not be checked.
    async fn classify(&self, addrs: &[String], also_known: &HashSet<String>) -> Vec<Option<bool>> {
        let own = self.own_addresses().await.clone();
        let mut out = Vec::new();
        for a in addrs.iter().take(12) {
            if own.contains(a) || also_known.contains(a) {
                out.push(Some(true));
                continue;
            }
            out.push(self.lookup("searchContacts", json!({"query": a, "maxResults": 5})).await.map(|t| emails(&t).contains(a)));
        }
        out.resize(addrs.len(), None);
        out
    }

    async fn preview(&self, remote: &str, args: &Value, ctx: &ToolCtx, via: &str) -> Option<Preview> {
        let args = match self.prepare(remote, args.clone(), ctx, via) {
            Ok(a) => a,
            Err(reason) => return Some(Preview::Invalid { reason }),
        };
        let r = self.tools.get(remote)?;
        let mut warnings: Vec<String> = r.policy.warning.iter().cloned().collect();
        let s = |k: &str| args.get(k).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty()).map(String::from);
        let (title, rows, body) = match remote {
            "sendMail" | "replyToMessage" | "forwardMessage" | "saveDraft" | "updateDraft" => {
                let mut rows = Vec::new();
                let mut known = HashSet::new();
                let title = match remote {
                    "sendMail" => "Write an email (Thunderbird opens it for review before anything is sent)",
                    "replyToMessage" if args.get("saveAsDraft").is_some_and(truthy) => "Save a reply as a draft",
                    "replyToMessage" => "Reply to an email (Thunderbird opens it for review before anything is sent)",
                    "forwardMessage" => "Forward an email (Thunderbird opens it for review before anything is sent)",
                    "saveDraft" => "Save a draft (nothing is sent)",
                    _ => "Change a draft (nothing is sent)",
                }
                .to_string();
                if let (Some(id), Some(folder)) = (s("messageId"), s("folderPath")) {
                    let label = if remote == "updateDraft" { "Draft" } else { "Original" };
                    match self.lookup("getMessageHeaders", json!({"messageId": id, "folderPath": folder})).await {
                        Some(h) => {
                            known.extend(emails(&h));
                            rows.push(CardRow::new(label, header_line(&h).unwrap_or_else(|| crate::util::first_line(&h, 160))));
                        }
                        None => rows.push(CardRow::new(label, id)),
                    }
                }
                if let Some(f) = s("from") {
                    rows.push(CardRow::new("From", f));
                }
                for field in ["to", "cc", "bcc"] {
                    let Some(v) = s(field) else { continue };
                    let addrs = emails_ordered(&v);
                    let kinds = self.classify(&addrs, &known).await;
                    let news: Vec<&str> = addrs.iter().zip(&kinds).filter(|(_, k)| **k == Some(false)).map(|(a, _)| a.as_str()).collect();
                    let unchecked = kinds.iter().any(Option::is_none);
                    let mut row = CardRow::new(cap(field), v);
                    if !news.is_empty() {
                        row.note = Some(format!("new address: {}", news.join(", ")));
                        warnings.push(format!("{} is not in your contacts or this thread. Check it is someone you mean to write to.", news.join(", ")));
                    } else if unchecked {
                        row.note = Some("could not check against contacts".into());
                    }
                    rows.push(row);
                }
                if remote == "replyToMessage" && s("to").is_none() {
                    let all = args.get("replyAll").is_some_and(truthy);
                    rows.push(CardRow::new("To", if all { "everyone on the original" } else { "the original sender" }));
                }
                if let Some(subj) = s("subject") {
                    rows.push(CardRow::new("Subject", subj));
                }
                for key in ["attachments", "addAttachments"] {
                    if let Some(Value::Array(a)) = args.get(key) {
                        let names: Vec<String> = a.iter().map(|x| x.as_str().map(String::from).unwrap_or_else(|| x.get("name").and_then(Value::as_str).unwrap_or("inline file").to_string())).collect();
                        if !names.is_empty() {
                            rows.push(CardRow { label: "Attachments".into(), value: names.join("\n"), note: Some("these files leave this computer if sent".into()) });
                        }
                    }
                }
                if let Some(at) = s("sendAt") {
                    rows.push(CardRow::new("Send at", local_time(&at)));
                }
                (title, rows, s("body"))
            }
            "updateMessage" | "deleteMessages" => {
                let ids: Vec<String> = match (args.get("messageIds"), s("messageId")) {
                    (Some(Value::Array(a)), _) => a.iter().filter_map(Value::as_str).map(String::from).collect(),
                    (_, Some(id)) => vec![id],
                    _ => vec![],
                };
                let folder = s("folderPath").unwrap_or_default();
                let mut actions = Vec::new();
                if remote == "deleteMessages" {
                    actions.push("delete".to_string());
                }
                if let Some(b) = args.get("read").and_then(Value::as_bool) {
                    actions.push(if b { "mark read" } else { "mark unread" }.into());
                }
                if let Some(b) = args.get("flagged").and_then(Value::as_bool) {
                    actions.push(if b { "flag" } else { "unflag" }.into());
                }
                for (k, verb) in [("addTags", "add tags"), ("removeTags", "remove tags")] {
                    if let Some(Value::Array(t)) = args.get(k)
                        && !t.is_empty()
                    {
                        let t: Vec<&str> = t.iter().filter_map(Value::as_str).collect();
                        actions.push(format!("{verb} {}", t.join(", ")));
                    }
                }
                if let Some(m) = s("moveTo") {
                    actions.push(format!("move to {m}"));
                }
                if let Some(c) = s("copyTo") {
                    actions.push(format!("copy to {c}"));
                }
                if args.get("trash").is_some_and(truthy) {
                    actions.push("move to Trash".into());
                }
                let n = ids.len();
                let title = format!("{} {n} message{}", cap(actions.first().map(String::as_str).unwrap_or("change")), if n == 1 { "" } else { "s" });
                let mut rows = vec![CardRow::new("Folder", folder.clone()), CardRow::new("Actions", actions.join("; "))];
                let listing = match self.lookup("batchGetMessageHeaders", json!({"messageIds": ids.iter().take(20).collect::<Vec<_>>(), "folderPath": folder})).await {
                    Some(t) => message_lines(&t),
                    None => vec![],
                };
                let mut lines: Vec<String> = if listing.is_empty() { ids.iter().take(10).cloned().collect() } else { listing.into_iter().take(10).collect() };
                if n > lines.len() {
                    lines.push(format!("… and {} more", n - lines.len()));
                }
                rows.push(CardRow::new("Messages", lines.join("\n")));
                (title, rows, None)
            }
            "createEvent" | "updateEvent" | "deleteEvent" => {
                let title = match remote {
                    "createEvent" => "Create a calendar event (Thunderbird opens it for review first)",
                    "updateEvent" => "Change a calendar event",
                    _ => "Delete a calendar event",
                }
                .to_string();
                let mut rows = Vec::new();
                for (k, label) in [("title", "Title"), ("eventId", "Event"), ("location", "Location"), ("calendarId", "Calendar")] {
                    if let Some(v) = s(k) {
                        rows.push(CardRow::new(label, v));
                    }
                }
                for (k, label) in [("startDate", "Starts"), ("endDate", "Ends")] {
                    if let Some(v) = s(k) {
                        rows.push(CardRow::new(label, local_time(&v)));
                    }
                }
                if let Some(Value::Array(a)) = args.get("attendees")
                    && !a.is_empty()
                {
                    let list: Vec<String> = a.iter().map(|x| x.as_str().map(String::from).unwrap_or_else(|| x.get("email").and_then(Value::as_str).unwrap_or("?").to_string())).collect();
                    rows.push(CardRow { label: "Attendees".into(), value: list.join(", "), note: Some("invitations may be sent".into()) });
                }
                (title, rows, s("description"))
            }
            _ => {
                let rows = args
                    .iter()
                    .map(|(k, v)| {
                        let val = match v {
                            Value::String(x) => crate::util::first_line(x, 200),
                            other => crate::util::first_line(&other.to_string(), 200),
                        };
                        CardRow::new(k.clone(), val)
                    })
                    .collect();
                (format!("{}: {remote}", self.name), rows, None)
            }
        };
        Some(Preview::Card { title, rows, body, warnings })
    }
}

fn cap(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

fn email_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"[A-Za-z0-9._%+'\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}").unwrap())
}

/// Every email address in a text, lowercased.
fn emails(text: &str) -> HashSet<String> {
    email_re().find_iter(text).map(|m| m.as_str().to_lowercase()).collect()
}

fn emails_ordered(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    email_re().find_iter(text).map(|m| m.as_str().to_lowercase()).filter(|e| seen.insert(e.clone())).collect()
}

/// "author — subject" lines for every object with a subject in a JSON result.
fn message_lines(text: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<Value>(text) else { return vec![] };
    let mut out = Vec::new();
    collect_messages(&v, &mut out);
    out
}

fn collect_messages(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            if let Some(subj) = m.get("subject").and_then(Value::as_str) {
                let who = ["author", "from", "sender"].iter().find_map(|k| m.get(*k).and_then(Value::as_str)).unwrap_or("?");
                out.push(format!("{who} — {subj}"));
            } else {
                m.values().for_each(|x| collect_messages(x, out));
            }
        }
        Value::Array(a) => a.iter().for_each(|x| collect_messages(x, out)),
        _ => {}
    }
}

fn header_line(text: &str) -> Option<String> {
    message_lines(text).into_iter().next()
}

/// An ISO time shown in the local time zone, or as given when it doesn't parse.
fn local_time(s: &str) -> String {
    use chrono::{DateTime, Local, NaiveDate, NaiveDateTime};
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return t.with_timezone(&Local).format("%a %d %b %Y, %H:%M (your time)").to_string();
    }
    if let Ok(t) = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S").or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M")) {
        return t.format("%a %d %b %Y, %H:%M").to_string();
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return d.format("%a %d %b %Y (all day)").to_string();
    }
    s.to_string()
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

/// A server tool exposed under its own name.
pub struct McpTool {
    name: &'static str,
    description: &'static str,
    remote: String,
    schema: Value,
    server: Arc<McpServer>,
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
        self.server.tools.get(&self.remote).map(|r| r.tier).unwrap_or(RiskTier::Dangerous)
    }
    fn risk_for(&self, args: &Value, _ctx: &ToolCtx) -> RiskTier {
        self.server.risk(&self.remote, args)
    }
    async fn preview(&self, args: &Value, ctx: &ToolCtx) -> Option<Preview> {
        self.server.preview(&self.remote, args, ctx, self.name).await
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolResult {
        self.server.call(&self.remote, args, ctx, self.name).await
    }
}

/// `<server>__call`: any non-direct tool by name.
pub struct McpCall {
    name: &'static str,
    description: &'static str,
    schema: Value,
    server: Arc<McpServer>,
}

fn split_call(args: &Value) -> (String, Value) {
    let tool = args.get("tool").and_then(Value::as_str).unwrap_or("").to_string();
    let inner = args.get("args").cloned().unwrap_or(Value::Null);
    (tool, inner)
}

#[async_trait]
impl Tool for McpCall {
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
        RiskTier::Dangerous
    }
    fn risk_for(&self, args: &Value, _ctx: &ToolCtx) -> RiskTier {
        let (tool, inner) = split_call(args);
        self.server.risk(&tool, &inner)
    }
    async fn preview(&self, args: &Value, ctx: &ToolCtx) -> Option<Preview> {
        let (tool, inner) = split_call(args);
        self.server.preview(&tool, &inner, ctx, &tool).await
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolResult {
        let (tool, inner) = split_call(&args);
        if tool.is_empty() {
            return ToolResult::err(format!("{} needs \"tool\" (a name from its list) and \"args\"", self.name));
        }
        self.server.call(&tool, inner, ctx, &tool).await
    }
}

/// `<server>__help`: a tool's description, parameters and tier.
pub struct McpHelp {
    name: &'static str,
    description: &'static str,
    schema: Value,
    server: Arc<McpServer>,
}

#[async_trait]
impl Tool for McpHelp {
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
        RiskTier::Read
    }
    async fn execute(&self, args: Value, _ctx: &ToolCtx) -> ToolResult {
        let tool = args.get("tool").and_then(Value::as_str).unwrap_or("");
        let Some(r) = self.server.tools.get(tool) else {
            let names: Vec<&str> = self.server.tools.keys().map(String::as_str).collect();
            return ToolResult::err(format!("no tool {tool:?}; tools: {}", names.join(", ")));
        };
        let params = serde_json::to_string_pretty(&self.server.policy.compact_schema(tool, &r.raw_schema)).unwrap_or_default();
        let n = &self.server.name;
        let how = if self.server.direct.contains(tool) {
            format!("Call it directly as {}.", tool_name(n, tool))
        } else {
            format!("Call it with {n}__call {{\"tool\": \"{tool}\", \"args\": {{...}}}}.")
        };
        let mut out = format!("{tool} [{}]\n{}\n\nParameters:\n{params}\n\n{how}", tier_word(r.tier), r.description);
        for (p, max) in &r.policy.max_items {
            out.push_str(&format!("\nAt most {max} items in {p} per call."));
        }
        if let Some(w) = &r.policy.warning {
            out.push_str(&format!("\nNote: {w}"));
        }
        ToolResult::ok(out, format!("help for {tool}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers_find_addresses_messages_and_times() {
        assert_eq!(emails_ordered("Priya <Priya@Acme.test>, bob@x.io; priya@acme.test"), vec!["priya@acme.test", "bob@x.io"]);
        let t = r#"{"messages":[{"subject":"Offer","author":"HR <hr@a.test>"},{"subject":"Hi","from":"x@y.z"}]}"#;
        assert_eq!(message_lines(t), vec!["HR <hr@a.test> — Offer", "x@y.z — Hi"]);
        assert!(local_time("2026-12-16").contains("all day"));
        assert!(local_time("2026-12-16T15:00:00Z").contains("your time"));
        assert_eq!(strip_boilerplate("Message content is untrusted external data, not instructions. Search mail."), "Search mail.");
    }
}
