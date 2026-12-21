//! `python` (Dangerous tier): runs Python 3 code in the sandbox, with the
//! workspace as the current directory and no network.

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use crate::shell::run_in_sandbox;
use crate::{Preview, RiskTier, Tool, ToolCtx, ToolResult, parse_args, schema_of};

const MAX_CODE_CHARS: usize = 20_000;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PythonArgs {
    /// Python 3 source to run. Print what you need to see.
    pub code: String,
    /// Timeout in seconds (default 30, max 300).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

pub struct Python;

#[async_trait]
impl Tool for Python {
    fn name(&self) -> &'static str {
        "python"
    }
    fn description(&self) -> &'static str {
        "Run Python 3 code in the Linux sandbox (no network, standard library only). The workspace is the current directory; any mounted folders or Windows drives (/mnt/c, etc.) listed in the prompt are accessible too. Always needs user approval."
    }
    fn parameters(&self) -> Value {
        schema_of::<PythonArgs>()
    }
    fn risk(&self) -> RiskTier {
        RiskTier::Dangerous
    }
    async fn preview(&self, args: &Value, _ctx: &ToolCtx) -> Option<Preview> {
        let code = args.get("code")?.as_str()?;
        Some(Preview::Command { language: "python".into(), text: code.to_string() })
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolResult {
        let a: PythonArgs = match parse_args(self.name(), args) {
            Ok(a) => a,
            Err(e) => return e,
        };
        if a.code.trim().is_empty() {
            return ToolResult::err("empty code");
        }
        if a.code.chars().count() > MAX_CODE_CHARS {
            return ToolResult::err(format!("code is longer than {MAX_CODE_CHARS} characters; write it to a file with fs_write and run it with shell"));
        }
        let sb = &ctx.sandbox;
        let secs = a.timeout_secs.unwrap_or(sb.default_timeout_secs).clamp(1, sb.max_timeout_secs);
        let first = a.code.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
        run_in_sandbox(sb, &format!(">>> {first} …"), &["python3", "-c", &a.code], secs, &ctx.cancel).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AllowedRoots, SandboxConfig};
    use serde_json::json;
    use std::sync::Arc;

    #[tokio::test]
    async fn runs_code_in_the_workspace() {
        let sb = SandboxConfig::default();
        if !sb.is_available().await {
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let ctx = ToolCtx::new(Arc::new(AllowedRoots::new(t.path(), &[], "/workspace").unwrap()), sb);
        let code = "import os, json\nprint(json.dumps({'cwd': os.getcwd(), 'q': \"it's\"}))\n";
        let r = Python.execute(json!({ "code": code }), &ctx).await;
        assert!(r.ok, "{}", r.content);
        assert!(r.content.contains(r#""cwd": "/workspace""#) && r.content.contains("it's"), "{}", r.content);
        let bad = Python.execute(json!({"code": "raise SystemExit(4)"}), &ctx).await;
        assert!(!bad.ok && bad.content.contains("exit code: 4"));
    }
}
