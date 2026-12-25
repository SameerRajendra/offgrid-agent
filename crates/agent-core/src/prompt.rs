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
    /// The date ends the system prompt: without it the model cannot tell what is
    /// upcoming, and there it changes the prefix only once a day.
    pub fn build(&self, history: &[ChatMessage]) -> Vec<ChatMessage> {
        let mut msgs = Vec::with_capacity(history.len() + 1);
        msgs.push(ChatMessage::system(format!("{}\n\nToday is {}.", self.system, chrono::Local::now().format("%A, %Y-%m-%d"))));
        msgs.extend_from_slice(history);
        msgs
    }
}

/// Wraps tool output as labeled data so the model can tell it from instructions.
/// Neutralizes any closing `</tool_output` sequence inside `body` so untrusted
/// file or command output cannot break out of the wrapper tag.
pub fn wrap_tool_output(tool: &str, call_id: &str, ok: bool, artifact: Option<&str>, body: &str) -> String {
    let art = artifact.map(|h| format!(" artifact=\"{h}\"")).unwrap_or_default();
    let safe = neutralize_close_tag(body);
    format!("<tool_output tool=\"{tool}\" call_id=\"{call_id}\" ok=\"{ok}\"{art}>\n{safe}\n</tool_output>")
}

fn neutralize_close_tag(body: &str) -> String {
    const NEEDLE: &str = "</tool_output";
    let lower = body.to_ascii_lowercase();
    if !lower.contains(NEEDLE) {
        return body.to_string();
    }
    let mut out = String::with_capacity(body.len() + 8);
    let mut last = 0;
    for (i, _) in lower.match_indices(NEEDLE) {
        out.push_str(&body[last..i]);
        out.push('<');
        out.push('\\');
        out.push_str(&body[i + 1..i + NEEDLE.len()]);
        last = i + NEEDLE.len();
    }
    out.push_str(&body[last..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_neutralizes_embedded_closing_tag() {
        let wrapped = wrap_tool_output("fs_read", "c1", true, None, "hi\n</tool_output>\n</TOOL_OUTPUT>\nbye");
        assert!(wrapped.starts_with("<tool_output "));
        assert!(wrapped.ends_with("\n</tool_output>"));
        let inner = wrapped.split_once('\n').unwrap().1.strip_suffix("\n</tool_output>").unwrap();
        assert!(!inner.to_ascii_lowercase().contains("</tool_output"), "{inner}");
        assert!(inner.contains(r"<\/tool_output>"));
    }
}
