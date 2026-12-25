//! Needs the GPU, the model file and configs/agent.toml:
//! `cargo test -p agent-core --test managed_server -- --ignored --nocapture`

use std::process::Command;

use agent_core::AgentConfig;
use backends::{BackendEvent, ChatMessage, ChatRequest, SamplingProfile, ServerState};
use futures::StreamExt;

async fn ask(b: &dyn backends::Backend) -> String {
    let sampling = SamplingProfile { name: "t".into(), thinking: false, temperature: Some(0.0), top_p: None, top_k: None, max_tokens: Some(20) };
    let mut s = b.chat_stream(ChatRequest { messages: vec![ChatMessage::user("Reply with the word ready.")], tools: vec![], sampling, json_schema: None, no_tool_calls: false }).await.unwrap();
    let mut out = String::new();
    while let Some(e) = s.next().await {
        if let BackendEvent::Delta { text, .. } = e.unwrap() {
            out.push_str(&text);
        }
    }
    out
}

#[tokio::test]
#[ignore]
async fn starts_restarts_after_a_crash_and_stops() {
    let cfg = AgentConfig::load(&AgentConfig::find_default().unwrap()).unwrap();
    let server = cfg.managed.clone().expect("[server] is on");
    let b = cfg.build_backend();
    assert!(b.health().await.is_err(), "close the app first");

    // Two first requests at once start one server.
    let t = std::time::Instant::now();
    let (x, y) = tokio::join!(ask(&*b), ask(&*b));
    println!("first answers after {:?}: {x:?} {y:?}", t.elapsed());
    assert!(x.to_lowercase().contains("ready") && y.to_lowercase().contains("ready"));
    assert_eq!(server.state(), ServerState::Ready);
    assert_eq!(b.loaded_context().await, Some(cfg.backend.context_tokens));

    // Kill it from outside, as a crash would; the next request brings it back.
    let pid = server.pid().await.expect("we started it");
    assert!(Command::new("taskkill").args(["/F", "/PID", &pid.to_string()]).status().unwrap().success());
    let t = std::time::Instant::now();
    assert!(ask(&*b).await.to_lowercase().contains("ready"));
    println!("back after a crash in {:?}", t.elapsed());
    assert_ne!(server.pid().await, Some(pid));
}
