//! Tool runtime: the `Tool` trait, the registry, and the built-ins.

pub mod artifact;
pub mod calc;
pub mod extract;
pub mod fs;
pub mod journal;
pub mod mcp;
pub mod notes;
pub mod mail;
pub mod mcp_guard;
pub mod organize;
pub mod python;
pub mod roots;
pub mod settings;
pub mod shell;
pub mod util;
pub mod write;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub use roots::{AllowedRoots, PathError};
pub use shell::SandboxConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RiskTier {
    Read,
    Write,
    Dangerous,
}

/// Everything a tool may use while it runs.
#[derive(Clone)]
pub struct ToolCtx {
    pub roots: Arc<AllowedRoots>,
    pub sandbox: SandboxConfig,
    pub cancel: CancellationToken,
    /// Artifacts and the organize journal; `None` in bare tests.
    pub store: Option<Arc<store::Store>>,
    pub session_id: String,
    pub run_id: String,
    pub call_id: String,
    /// Shared by every call of a run: set once a tool returned external content
    /// (mail), so later Dangerous approvals warn that it may have steered the run.
    pub untrusted_seen: Arc<AtomicBool>,
}

impl ToolCtx {
    /// A context without a store or call identity (tests, one-off use).
    pub fn new(roots: Arc<AllowedRoots>, sandbox: SandboxConfig) -> Self {
        Self { roots, sandbox, cancel: CancellationToken::new(), store: None, session_id: String::new(), run_id: String::new(), call_id: String::new(), untrusted_seen: Arc::default() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResult {
    pub ok: bool,
    /// Full text for the model (the agent truncates before it enters context).
    pub content: String,
    /// One line for the UI's tool card.
    pub summary: String,
    /// Set when the call changed files and can be undone (`undo_plan`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
    /// A document search whose passages do not seem to answer the question.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_match: bool,
}

impl ToolResult {
    pub fn ok(content: impl Into<String>, summary: impl Into<String>) -> Self {
        Self { ok: true, content: content.into(), summary: summary.into(), plan_id: None, no_match: false }
    }
    pub fn err(msg: impl Into<String>) -> Self {
        let m = msg.into();
        Self { ok: false, summary: util::first_line(&m, 120), content: format!("error: {m}"), plan_id: None, no_match: false }
    }
    pub fn with_no_match(mut self, no_match: bool) -> Self {
        self.no_match = no_match;
        self
    }
    pub fn with_plan(mut self, plan_id: Option<String>) -> Self {
        self.plan_id = plan_id;
        self
    }
}

/// What the user sees before approving a call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Preview {
    /// A file edit as a unified diff (`new_file` when the file does not exist yet).
    Diff { path: String, diff: String, new_file: bool, added: usize, removed: usize },
    /// An organize plan: the affected folders before and after, plus the ops in order.
    Tree { before: String, after: String, ops: Vec<String> },
    /// Code or a command that will run in the sandbox.
    Command { language: String, text: String },
    /// The call cannot work; shown instead of a preview.
    Invalid { reason: String },
    /// A readable summary of the call (mail, message actions, events).
    Card { title: String, rows: Vec<CardRow>, body: Option<String>, warnings: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CardRow {
    pub label: String,
    pub value: String,
    /// A flag shown next to the value, e.g. "new address".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl CardRow {
    pub fn new(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self { label: label.into(), value: value.into(), note: None }
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    /// JSON schema of the arguments object.
    fn parameters(&self) -> Value;
    /// The tool's tier as advertised.
    fn risk(&self) -> RiskTier;
    /// The tier of one call; a tool may raise it for particular arguments
    /// (a write outside the workspace is Dangerous).
    fn risk_for(&self, _args: &Value, _ctx: &ToolCtx) -> RiskTier {
        self.risk()
    }
    /// Shown with the approval request; `None` when there is nothing to show.
    async fn preview(&self, _args: &Value, _ctx: &ToolCtx) -> Option<Preview> {
        None
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolResult;
}

/// JSON schema for an args struct, trimmed to what a tool definition needs.
pub fn schema_of<T: JsonSchema>() -> Value {
    let mut v = serde_json::to_value(schemars::schema_for!(T)).unwrap_or(Value::Null);
    if let Value::Object(m) = &mut v {
        m.remove("$schema");
        m.remove("title");
    }
    v
}

/// Deserializes and thereby validates arguments against the args struct.
pub fn parse_args<T: DeserializeOwned>(tool: &str, args: Value) -> Result<T, ToolResult> {
    serde_json::from_value(args).map_err(|e| ToolResult::err(format!("invalid arguments for {tool}: {e}")))
}

/// Tools keyed by name: a BTreeMap keeps a fixed order, so the tool list in
/// the prompt prefix is byte-identical from run to run.
#[derive(Default, Clone)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// The built-in tools.
    pub fn with_builtins() -> Self {
        let mut r = Self::new();
        r.register(Arc::new(artifact::ArtifactRead));
        r.register(Arc::new(calc::Calculate));
        r.register(Arc::new(fs::FsDuplicates));
        r.register(Arc::new(fs::FsLargest));
        r.register(Arc::new(fs::FsList));
        r.register(Arc::new(fs::FsRead));
        r.register(Arc::new(fs::FsSearch));
        r.register(Arc::new(fs::FsStat));
        r.register(Arc::new(organize::FsOrganize));
        r.register(Arc::new(organize::FsTrash));
        r.register(Arc::new(write::FsWrite));
        r.register(Arc::new(write::FsPatch));
        r.register(Arc::new(python::Python));
        r.register(Arc::new(shell::Shell));
        r.register(Arc::new(notes::TaskNotes));
        r
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.name().to_string(), tool);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    /// Built-in tools by name, then MCP tools (`server__tool`) by name, so
    /// adding a server never reorders the built-ins in the prompt.
    pub fn iter(&self) -> impl Iterator<Item = &Arc<dyn Tool>> {
        let builtin = self.tools.iter().filter(|(k, _)| !k.contains("__")).map(|(_, v)| v);
        let mcp = self.tools.iter().filter(|(k, _)| k.contains("__")).map(|(_, v)| v);
        builtin.chain(mcp)
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_order_is_stable_and_schemas_are_objects() {
        let r = ToolRegistry::with_builtins();
        let names: Vec<_> = r.iter().map(|t| t.name()).collect();
        assert_eq!(names, ["artifact_read", "calculate", "fs_duplicates", "fs_largest", "fs_list", "fs_organize", "fs_patch", "fs_read", "fs_search", "fs_stat", "fs_trash", "fs_write", "python", "shell", "task_notes"]);
        for t in r.iter() {
            let p = t.parameters();
            assert_eq!(p["type"], "object", "{} schema: {p}", t.name());
            assert!(p.get("$schema").is_none());
        }
        assert_eq!(r.get("shell").unwrap().risk(), RiskTier::Dangerous);
    }
}
