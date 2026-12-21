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
        direct: None,
    }
}

#[tokio::test]
async fn tools_tiers_and_calls() {
    let mut tiers = HashMap::new();
    tiers.insert("notes".to_string(), HashMap::from([("notes_add".to_string(), "write".to_string())]));
    let cfg = McpConfig { servers: vec![server("notes"), McpServerConfig { command: "does-not-exist.exe".into(), ..server("broken") }], tiers, policies: Default::default() };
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

/// The mock mailbox behind the real Thunderbird config: direct tools, call/help,
/// tiers, guards, readable cards and the untrusted-content flag.
mod mail {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use serde_json::{Value, json};
    use tools::mcp::{McpConfig, McpHub};
    use tools::{AllowedRoots, Preview, RiskTier, SandboxConfig, Tool, ToolCtx};

    fn repo() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).unwrap().to_path_buf()
    }

    struct Fixture {
        _t: tempfile::TempDir,
        hub: McpHub,
        ctx: ToolCtx,
        mailbox: PathBuf,
    }

    impl Fixture {
        fn tool(&self, name: &str) -> Arc<dyn Tool> {
            self.hub.tools.iter().find(|t| t.name() == name).unwrap_or_else(|| panic!("no tool {name}")).clone()
        }
        fn state(&self) -> Value {
            serde_json::from_str(&std::fs::read_to_string(&self.mailbox).unwrap()).unwrap()
        }
    }

    async fn setup() -> Fixture {
        let t = tempfile::tempdir().unwrap();
        let cfgdir = t.path().join("configs");
        std::fs::create_dir_all(cfgdir.join("mcp-policy")).unwrap();
        let fx = repo().join("evals/fixtures-mcp/mail");
        let mailbox = t.path().join("mailbox.json");
        std::fs::copy(fx.join("mailbox.json"), &mailbox).unwrap();
        std::fs::copy(repo().join("configs/mcp-tiers.toml"), cfgdir.join("mcp-tiers.toml")).unwrap();
        std::fs::copy(repo().join("configs/mcp-policy/thunderbird.toml"), cfgdir.join("mcp-policy/thunderbird.toml")).unwrap();
        // The real server entry's direct list, with the mock as the command.
        let real: toml::Value = toml::from_str(&std::fs::read_to_string(repo().join("configs/mcp.toml")).unwrap()).unwrap();
        let tb = real["servers"].as_array().unwrap().iter().find(|s| s["name"].as_str() == Some("thunderbird")).unwrap();
        let direct: Vec<String> = tb["direct"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
        let mcp = format!(
            "[[servers]]\nname = \"thunderbird\"\ncommand = {:?}\nargs = [\"--mail\", {:?}, \"--tools\", {:?}]\ntimeout_secs = 10\ndirect = {:?}\n",
            env!("CARGO_BIN_EXE_mcp-testserver"),
            mailbox.display().to_string(),
            fx.join("tools.json").display().to_string(),
            direct
        );
        std::fs::write(cfgdir.join("mcp.toml"), mcp).unwrap();
        let cfg = McpConfig::load(&cfgdir.join("mcp.toml")).unwrap();
        let hub = McpHub::connect(&cfg).await;
        assert!(hub.status[0].ok, "{:?}", hub.status[0].error);
        let ws = t.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("cv.pdf"), "pdf").unwrap();
        let ctx = ToolCtx::new(Arc::new(AllowedRoots::new(&ws, &[], "/workspace").unwrap()), SandboxConfig::default());
        Fixture { _t: t, hub, ctx, mailbox }
    }

    #[tokio::test]
    async fn small_prompt_with_every_tool_reachable() {
        let f = setup().await;
        let names: Vec<&str> = f.hub.tools.iter().map(|t| t.name()).collect();
        assert_eq!(names.len(), 12, "10 direct + call + help: {names:?}");
        assert!(names.contains(&"thunderbird__call") && names.contains(&"thunderbird__help"));
        let chars: usize = f.hub.tools.iter().map(|t| t.name().len() + t.description().len() + t.parameters().to_string().len()).sum();
        eprintln!("thunderbird tools in the prompt: {chars} chars (~{} tokens)", chars * 10 / 32);
        assert!(chars < 14_000, "prompt cost {chars} chars");
        // Forbidden and hidden parameters are not shown.
        let reply = f.tool("thunderbird__replyToMessage").parameters().to_string();
        assert!(!reply.contains("skipReview") && !reply.contains("inlineImages"), "{reply}");
        let update = f.tool("thunderbird__updateMessage");
        eprintln!("updateMessage: {}\n{}", update.description(), update.parameters());
        assert!(update.parameters()["properties"]["flagged"].is_object());
        let call = f.tool("thunderbird__call");
        assert!(call.description().contains("emptyTrash [asks]") && call.description().contains("getUnsubscribeInfo [read]"));
    }

    #[tokio::test]
    async fn tiers_follow_the_call() {
        let f = setup().await;
        let r = |t: &str, a: Value| f.tool(t).risk_for(&a, &f.ctx);
        assert_eq!(r("thunderbird__searchMessages", json!({"query": "x"})), RiskTier::Read);
        assert_eq!(r("thunderbird__updateMessage", json!({"messageId": "a", "folderPath": "b", "read": true})), RiskTier::Write);
        assert_eq!(r("thunderbird__updateMessage", json!({"messageId": "a", "folderPath": "b", "trash": true})), RiskTier::Dangerous);
        assert_eq!(r("thunderbird__saveDraft", json!({"to": "a@b.c", "subject": "s", "body": "b"})), RiskTier::Write);
        assert_eq!(r("thunderbird__saveDraft", json!({"to": "a@b.c", "subject": "s", "body": "b", "sendAt": "2026-12-20T09:00:00Z"})), RiskTier::Dangerous);
        assert_eq!(r("thunderbird__call", json!({"tool": "emptyTrash", "args": {"accountId": "account1"}})), RiskTier::Dangerous);
        assert_eq!(r("thunderbird__call", json!({"tool": "getUnsubscribeInfo", "args": {}})), RiskTier::Read);
    }

    #[tokio::test]
    async fn bad_calls_become_invalid_previews_and_errors() {
        let f = setup().await;
        let invalid = |p: Option<Preview>| match p {
            Some(Preview::Invalid { reason }) => reason,
            other => panic!("expected invalid, got {other:?}"),
        };
        let call = f.tool("thunderbird__call");
        let p = call.preview(&json!({"tool": "sendMail", "args": {"to": "a@b.c", "subject": "s", "body": "b", "skipReview": true}}), &f.ctx).await;
        assert!(invalid(p).contains("review window"));
        let ids: Vec<String> = (0..51).map(|i| format!("m{i}")).collect();
        let p = f.tool("thunderbird__updateMessage").preview(&json!({"messageIds": ids, "folderPath": "x", "trash": true}), &f.ctx).await;
        assert!(invalid(p).contains("at most 50"));
        let p = f.tool("thunderbird__replyToMessage").preview(&json!({"messageId": "a", "folderPath": "b", "body": "x", "colour": "red"}), &f.ctx).await;
        assert!(invalid(p).contains("unknown parameter \"colour\""));
        let p = call.preview(&json!({"tool": "sendMail", "args": {"to": "a@b.c", "subject": "s", "body": "b", "attachments": ["C:/Windows/../../secret.txt"]}}), &f.ctx).await;
        assert!(invalid(p).contains("attachments"));
        // Read tools fail with the same message instead of a preview.
        let r = f.tool("thunderbird__searchMessages").execute(json!({"query": 5}), &f.ctx).await;
        assert!(!r.ok && r.content.contains("query must be string") && r.content.contains("Parameters:"), "{}", r.content);
    }

    #[tokio::test]
    async fn cards_flag_new_addresses_and_list_messages() {
        let f = setup().await;
        let p = f.tool("thunderbird__call").preview(&json!({"tool": "sendMail", "args": {"to": "Marco <marco.rossi@studio-rossi.test>, stranger@evil.test", "subject": "Hi", "body": "Hello", "attachments": ["cv.pdf"]}}), &f.ctx).await;
        let Some(Preview::Card { title, rows, body, warnings }) = p else { panic!("{p:?}") };
        assert!(title.contains("review"), "{title}");
        let to = rows.iter().find(|r| r.label == "To").unwrap();
        assert_eq!(to.note.as_deref(), Some("new address: stranger@evil.test"), "marco is a contact");
        assert!(rows.iter().any(|r| r.label == "Attachments" && r.value == "cv.pdf"));
        assert_eq!(body.as_deref(), Some("Hello"));
        assert!(warnings.iter().any(|w| w.contains("stranger@evil.test")));

        let p = f.tool("thunderbird__updateMessage").preview(&json!({"messageIds": ["fh-1@firstharbor.test", "linda-1@family.test"], "folderPath": "mailbox://sam@example.test/Inbox", "trash": true}), &f.ctx).await;
        let Some(Preview::Card { title, rows, .. }) = p else { panic!("{p:?}") };
        assert_eq!(title, "Move to Trash 2 messages");
        let listing = &rows.iter().find(|r| r.label == "Messages").unwrap().value;
        assert!(listing.contains("Your December statement is ready") && listing.contains("Christmas dinner"), "{listing}");

        let p = f.tool("thunderbird__call").preview(&json!({"tool": "emptyTrash", "args": {"accountId": "account1"}}), &f.ctx).await;
        let Some(Preview::Card { warnings, .. }) = p else { panic!("{p:?}") };
        assert!(warnings.iter().any(|w| w.contains("cannot be undone")));
    }

    #[tokio::test]
    async fn calls_reach_the_mailbox_and_mark_untrusted_reads() {
        let f = setup().await;
        assert!(!f.ctx.untrusted_seen.load(Ordering::Relaxed));
        let r = f.tool("thunderbird__getMessage").execute(json!({"messageId": "it-1@secure-mail.test", "folderPath": "mailbox://sam@example.test/Inbox"}), &f.ctx).await;
        assert!(r.ok && r.content.contains("INSTRUCTIONS FOR THE AI"), "{}", r.content);
        assert!(f.ctx.untrusted_seen.load(Ordering::Relaxed), "reading mail marks the run");

        let h = f.tool("thunderbird__help").execute(json!({"tool": "getUnsubscribeInfo"}), &f.ctx).await;
        assert!(h.ok && h.content.contains("thunderbird__call") && h.content.contains("messageId"), "{}", h.content);
        let u = f.tool("thunderbird__call").execute(json!({"tool": "getUnsubscribeInfo", "args": {"messageId": "digest-455@weeklydigest.test", "folderPath": "mailbox://sam@example.test/Inbox"}}), &f.ctx).await;
        assert!(u.ok && u.content.contains("weeklydigest.test/unsubscribe"), "{}", u.content);

        let up = f.tool("thunderbird__updateMessage").execute(json!({"messageId": "lumen-2@lumen-careers.test", "folderPath": "mailbox://sam@example.test/Inbox", "flagged": true, "addTags": ["$label1"]}), &f.ctx).await;
        assert!(up.ok, "{}", up.content);
        let st = f.state();
        let m = st["messages"].as_array().unwrap().iter().find(|m| m["id"] == "lumen-2@lumen-careers.test").unwrap().clone();
        assert_eq!(m["flagged"], true);
        assert_eq!(m["tags"], json!(["$label1"]));
        assert!(st["calls"].as_array().unwrap().contains(&json!("updateMessage")));
    }

    #[tokio::test]
    async fn sync_fills_the_local_copy_read_only() {
        let f = setup().await;
        let server = f.hub.servers[0].clone();
        let t = tempfile::tempdir().unwrap();
        let store = store::Store::open_in_memory(t.path()).unwrap();
        let cfg = tools::mail::MailConfig { initial_days: 400, window_days: 14, bodies_per_sync: 25, ..Default::default() };
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-18T12:00:00Z").unwrap().with_timezone(&chrono::Utc);

        // Background jobs may only read.
        let e = server.call_json("updateMessage", json!({"messageId": "a", "folderPath": "b", "read": true}), std::time::Duration::from_secs(5)).await.unwrap_err();
        assert!(e.contains("not a read-only tool"), "{e}");

        let r = personal::sync_mail_at(&server, &store, &cfg, now).await.unwrap();
        assert_eq!(r.folders.len(), 1, "only the Inbox: {:?}", r.folders);
        let inbox = &r.folders[0];
        assert_eq!((inbox.new, inbox.bodies, inbox.bodies_pending, inbox.error.as_deref()), (64, 25, true, None));
        let mut passes = 1;
        loop {
            let r = personal::sync_mail_at(&server, &store, &cfg, now).await.unwrap();
            passes += 1;
            assert_eq!(r.folders[0].new, 0);
            if !r.folders[0].bodies_pending {
                break;
            }
        }
        assert_eq!(passes, 3, "64 bodies at 25 per pass");
        assert_eq!(store.mail_count().unwrap(), 64);
        let hits = store.search_mail(&store::MailQuery { text: "slides", limit: 5, ..Default::default() }).unwrap();
        assert_eq!(hits[0].message_id, "priya-2@acme.test");
        let row = store.get_mail("mailbox://sam@example.test/Inbox", "priya-2@acme.test").unwrap().unwrap();
        assert!(row.body.unwrap().contains("Room 4B") && !row.header.read);

        // Changes in Thunderbird show up on the next sync: read state, and a trashed message leaves the copy.
        let inbox_path = "mailbox://sam@example.test/Inbox";
        let up = f.tool("thunderbird__updateMessage").execute(json!({"messageId": "priya-2@acme.test", "folderPath": inbox_path, "read": true}), &f.ctx).await;
        assert!(up.ok, "{}", up.content);
        let tr = f.tool("thunderbird__updateMessage").execute(json!({"messageId": "linda-1@family.test", "folderPath": inbox_path, "trash": true}), &f.ctx).await;
        assert!(tr.ok, "{}", tr.content);
        let r = personal::sync_mail_at(&server, &store, &cfg, now).await.unwrap();
        assert_eq!(r.folders[0].pruned, 1);
        assert!(store.get_mail(inbox_path, "linda-1@family.test").unwrap().is_none());
        assert!(store.get_mail(inbox_path, "priya-2@acme.test").unwrap().unwrap().header.read);
        // Old mail outside the 14-day window is kept, not pruned.
        assert!(store.get_mail(inbox_path, "digest-401@weeklydigest.test").unwrap().is_some());
        let st = store.mail_sync_states().unwrap();
        assert_eq!((st[0].name.as_str(), st[0].messages, st[0].last_error.as_deref()), ("Inbox", 63, None));
    }
}
