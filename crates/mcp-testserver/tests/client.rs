//! Drives the notes server through the agent's MCP client.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::json;
use tools::mcp::{McpConfig, McpHub, McpServerConfig};
use tools::{AllowedRoots, RiskTier, SandboxConfig, ToolCtx, ToolRegistry};

fn server(name: &str) -> McpServerConfig {
    McpServerConfig {
        name: name.into(),
        command: env!("CARGO_BIN_EXE_mcp-testserver").into(),
        args: vec![],
        env: Default::default(),
        enabled: true,
        timeout_secs: 10,
    }
}

#[tokio::test]
async fn tools_tiers_and_calls() {
    let mut tiers = HashMap::new();
    tiers.insert("notes".to_string(), HashMap::from([("notes_add".to_string(), "write".to_string())]));
    let cfg = McpConfig { servers: vec![server("notes"), McpServerConfig { command: "does-not-exist.exe".into(), ..server("broken") }], tiers };
    let hub = McpHub::connect(&cfg).await;

    let ok = &hub.status[0];
    assert!(ok.ok, "{:?}", ok.error);
    assert!(!hub.status[1].ok && hub.status[1].error.is_some(), "a broken server is reported, not fatal");

    let mut reg = ToolRegistry::with_builtins();
    for t in &hub.tools {
        reg.register(t.clone());
    }
    let tier = |n: &str| reg.get(n).unwrap().risk();
    assert_eq!(tier("notes__notes_list"), RiskTier::Read, "readOnlyHint");
    assert_eq!(tier("notes__notes_add"), RiskTier::Write, "mcp-tiers.toml override");
    assert_eq!(tier("notes__notes_delete"), RiskTier::Dangerous, "destructive");
    // MCP tools come after every built-in
    let names: Vec<&str> = reg.iter().map(|t| t.name()).collect();
    let first_mcp = names.iter().position(|n| n.contains("__")).unwrap();
    assert!(names[..first_mcp].contains(&"shell") && names[first_mcp..].iter().all(|n| n.contains("__")), "{names:?}");
    assert!(reg.get("notes__notes_get").unwrap().description().starts_with("[MCP server notes]"));

    let t = tempfile::tempdir().unwrap();
    let ctx = ToolCtx::new(Arc::new(AllowedRoots::new(t.path(), &[], "/workspace").unwrap()), SandboxConfig::default());
    let add = reg.get("notes__notes_add").unwrap().execute(json!({"title":"Call Bo","body":"about the garden"}), &ctx).await;
    assert!(add.ok && add.content.contains("added note 3"), "{}", add.content);
    let get = reg.get("notes__notes_get").unwrap().execute(json!({"id": 3}), &ctx).await;
    assert!(get.ok && get.content.contains("about the garden"), "{}", get.content);
    let missing = reg.get("notes__notes_get").unwrap().execute(json!({"id": 99}), &ctx).await;
    assert!(!missing.ok && missing.content.contains("no note 99"), "{}", missing.content);
    let bad = reg.get("notes__notes_get").unwrap().execute(json!([1]), &ctx).await;
    assert!(!bad.ok);
}
