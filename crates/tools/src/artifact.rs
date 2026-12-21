//! `artifact_read` (Read tier): pages through a stored artifact. Long tool
//! output enters the context cut to head and tail; the full text is kept as an
//! artifact and its handle is named in the `<tool_output>` wrapper.

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use crate::{RiskTier, Tool, ToolCtx, ToolResult, parse_args, schema_of};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ArtifactReadArgs {
    /// Artifact handle from a tool_output tag, e.g. "a_1b2c3d4e".
    pub handle: String,
    /// First line to return (1-based). Default 1.
    #[serde(default)]
    pub start_line: Option<usize>,
    /// Maximum lines to return. Default 200, at most 1000.
    #[serde(default)]
    pub max_lines: Option<usize>,
}

pub struct ArtifactRead;

#[async_trait]
impl Tool for ArtifactRead {
    fn name(&self) -> &'static str {
        "artifact_read"
    }
    fn description(&self) -> &'static str {
        "Read lines of the full output of an earlier tool call that was truncated. The handle is in the artifact attribute of its tool_output tag."
    }
    fn parameters(&self) -> Value {
        schema_of::<ArtifactReadArgs>()
    }
    fn risk(&self) -> RiskTier {
        RiskTier::Read
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolResult {
        let a: ArtifactReadArgs = match parse_args(self.name(), args) {
            Ok(a) => a,
            Err(e) => return e,
        };
        let Some(store) = &ctx.store else { return ToolResult::err("no artifact store is configured") };
        let start = a.start_line.unwrap_or(1);
        let max = a.max_lines.unwrap_or(200).clamp(1, 1000);
        match store.artifacts().read_lines(a.handle.trim(), start, max) {
            Ok(s) => {
                let more = if s.end_line < s.total_lines {
                    format!("\n[lines {}-{} of {}; next: start_line {}]", s.start_line, s.end_line, s.total_lines, s.end_line + 1)
                } else {
                    format!("\n[lines {}-{} of {}; end]", s.start_line, s.end_line, s.total_lines)
                };
                ToolResult::ok(format!("{}{more}", s.text), format!("{}: lines {}-{} of {}", a.handle, s.start_line, s.end_line, s.total_lines))
            }
            Err(e) => ToolResult::err(format!("{e:#}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AllowedRoots, SandboxConfig};
    use serde_json::json;
    use std::sync::Arc;

    #[tokio::test]
    async fn pages_through_an_artifact() {
        let tmp = tempfile::tempdir().unwrap();
        let st = Arc::new(store::Store::open_in_memory(&tmp.path().join("a")).unwrap());
        let h = st.artifacts().put(&(1..=300).map(|i| format!("row {i}")).collect::<Vec<_>>().join("\n")).unwrap();
        let roots = Arc::new(AllowedRoots::new(tmp.path(), &[], "/workspace").unwrap());
        let ctx = ToolCtx { store: Some(st), ..ToolCtx::new(roots, SandboxConfig::default()) };
        let r = ArtifactRead.execute(json!({"handle": h, "start_line": 199, "max_lines": 3}), &ctx).await;
        assert!(r.ok, "{}", r.content);
        assert!(r.content.starts_with("row 199\nrow 200\nrow 201"));
        assert!(r.content.contains("next: start_line 202"));
        let bad = ArtifactRead.execute(json!({"handle": "a_00000000"}), &ctx).await;
        assert!(!bad.ok);
    }
}
