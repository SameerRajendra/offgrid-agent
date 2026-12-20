//! Tool runtime: the `Tool` trait, the registry, and the M1 built-ins.

pub mod fs;
pub mod roots;
pub mod shell;
pub mod util;

use std::collections::BTreeMap;
use std::sync::Arc;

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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResult {
    pub ok: bool,
    /// Full text for the model (the agent truncates before it enters context).
    pub content: String,
    /// One line for the UI's tool card.
    pub summary: String,
}

impl ToolResult {
    pub fn ok(content: impl Into<String>, summary: impl Into<String>) -> Self {
        Self { ok: true, content: content.into(), summary: summary.into() }
    }
    pub fn err(msg: impl Into<String>) -> Self {
        let m = msg.into();
        Self { ok: false, summary: util::first_line(&m, 120), content: format!("error: {m}") }
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    /// JSON schema of the arguments object.
    fn parameters(&self) -> Value;
    fn risk(&self) -> RiskTier;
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

    /// The M1 built-ins: fs_list, fs_read, fs_search, shell.
    pub fn with_builtins() -> Self {
        let mut r = Self::new();
        r.register(Arc::new(fs::FsList));
        r.register(Arc::new(fs::FsRead));
        r.register(Arc::new(fs::FsSearch));
        r.register(Arc::new(shell::Shell));
        r
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.name().to_string(), tool);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<dyn Tool>> {
        self.tools.values()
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
        assert_eq!(names, ["fs_list", "fs_read", "fs_search", "shell"]);
        for t in r.iter() {
            let p = t.parameters();
            assert_eq!(p["type"], "object", "{} schema: {p}", t.name());
            assert!(p.get("$schema").is_none());
        }
        assert_eq!(r.get("shell").unwrap().risk(), RiskTier::Dangerous);
    }
}
