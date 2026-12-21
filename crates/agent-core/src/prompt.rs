//! Prompt builder: a byte-stable prefix (system prompt + tool schemas in fixed
//! order), then append-only turns. Nothing that changes per run goes in the prefix.

use backends::{ChatMessage, ToolSpec};
use tools::ToolRegistry;

#[derive(Debug, Clone)]
pub struct PromptBuilder {
    system: String,
    tools: Vec<ToolSpec>,
}

impl PromptBuilder {
    /// `template` may use `{{name}}` placeholders filled from `vars` once, at startup.
    pub fn new(template: &str, vars: &[(&str, String)], registry: &ToolRegistry) -> Self {
        let mut system = template.to_string();
        for (k, v) in vars {
            system = system.replace(&format!("{{{{{k}}}}}"), v);
        }
        let tools = registry
            .iter()
            .map(|t| ToolSpec { name: t.name().to_string(), description: t.description().to_string(), parameters: t.parameters() })
            .collect();
        Self { system: system.trim().to_string(), tools }
    }

    pub fn system(&self) -> &str {
        &self.system
    }

    pub fn tools(&self) -> &[ToolSpec] {
        &self.tools
    }

    /// Full message list for one request: prefix, then the session's turns as-is.
    pub fn build(&self, history: &[ChatMessage]) -> Vec<ChatMessage> {
        let mut msgs = Vec::with_capacity(history.len() + 1);
        msgs.push(ChatMessage::system(self.system.clone()));
        msgs.extend_from_slice(history);
        msgs
    }
}

/// Wraps tool output as labeled data so the model can tell it from instructions.
pub fn wrap_tool_output(tool: &str, call_id: &str, ok: bool, artifact: Option<&str>, body: &str) -> String {
    let art = artifact.map(|h| format!(" artifact=\"{h}\"")).unwrap_or_default();
    format!("<tool_output tool=\"{tool}\" call_id=\"{call_id}\" ok=\"{ok}\"{art}>\n{body}\n</tool_output>")
}
