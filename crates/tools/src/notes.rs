//! `task_notes` (Read tier: it touches nothing of the user's): the model's own
//! notes for a long task. The agent puts them back, word for word, whenever it
//! shortens the conversation.

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use crate::{RiskTier, Tool, ToolCtx, ToolResult, parse_args, schema_of};

pub const TASK_NOTES: &str = "task_notes";
/// The notes stay in the context, so they must stay short.
const MAX_CHARS: usize = 3000;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TaskNotesArgs {
    /// Short lines with facts: exact names, paths, numbers, totals, what is done and what is left.
    pub text: String,
    /// true: this text replaces all earlier notes. Default: it is added to them.
    #[serde(default)]
    pub replace: bool,
}

pub struct TaskNotes;

#[async_trait]
impl Tool for TaskNotes {
    fn name(&self) -> &'static str {
        TASK_NOTES
    }
    fn description(&self) -> &'static str {
        "Write down what you must not lose during a task with many steps: findings, totals, what is done and what is left. Older tool results are removed from a long conversation; these notes stay. Private to this chat: not a file, note or reminder for the user."
    }
    fn parameters(&self) -> Value {
        schema_of::<TaskNotesArgs>()
    }
    fn risk(&self) -> RiskTier {
        RiskTier::Read
    }
    async fn execute(&self, args: Value, ctx: &ToolCtx) -> ToolResult {
        let a: TaskNotesArgs = match parse_args(self.name(), args) {
            Ok(a) => a,
            Err(e) => return e,
        };
        let Some(store) = &ctx.store else { return ToolResult::err("no store is configured") };
        let text = a.text.trim();
        if text.is_empty() && !a.replace {
            return ToolResult::err("text is empty: nothing to note");
        }
        let old = match store.notes(&ctx.session_id) {
            Ok(o) => o,
            Err(e) => return ToolResult::err(format!("{e:#}")),
        };
        let new = if a.replace || old.is_empty() {
            text.to_string()
        } else {
            // The model tends to repeat the whole list with each addition.
            let known: std::collections::HashSet<&str> = old.lines().map(str::trim).collect();
            let fresh: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty() && !known.contains(l.trim())).collect();
            if fresh.is_empty() { old.clone() } else { format!("{old}\n{}", fresh.join("\n")) }
        };
        let n = new.chars().count();
        if n > MAX_CHARS {
            return ToolResult::err(format!("not saved: the notes would be {n} characters, at most {MAX_CHARS} fit. Send a shorter version of all of them with replace: true. The notes now:\n{old}"));
        }
        match store.set_notes(&ctx.session_id, &new) {
            Ok(()) => ToolResult::ok(format!("Noted ({n} of {MAX_CHARS} characters used). Go on with the task."), "notes saved"),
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
    async fn adds_replaces_and_limits() {
        let tmp = tempfile::tempdir().unwrap();
        let st = Arc::new(store::Store::open_in_memory(&tmp.path().join("art")).unwrap());
        let roots = Arc::new(AllowedRoots::new(tmp.path(), &[], "/work").unwrap());
        let ctx = ToolCtx { store: Some(st.clone()), session_id: "s_1".into(), ..ToolCtx::new(roots, SandboxConfig::default()) };
        assert!(TaskNotes.execute(json!({"text": "Goal: count"}), &ctx).await.ok);
        assert!(TaskNotes.execute(json!({"text": "Goal: count\n\n A: 12\n"}), &ctx).await.ok);
        assert_eq!(st.notes("s_1").unwrap(), "Goal: count\n A: 12");
        assert_eq!(st.notes("s_2").unwrap(), "", "each chat has its own");
        let r = TaskNotes.execute(json!({"text": "x".repeat(3000)}), &ctx).await;
        assert!(!r.ok && r.content.contains("A: 12"), "{}", r.content);
        assert!(TaskNotes.execute(json!({"text": "A: 13", "replace": true}), &ctx).await.ok);
        assert_eq!(st.notes("s_1").unwrap(), "A: 13");
        assert!(!TaskNotes.execute(json!({"text": " "}), &ctx).await.ok);
        assert!(st.notes("../x").is_err());
    }
}
