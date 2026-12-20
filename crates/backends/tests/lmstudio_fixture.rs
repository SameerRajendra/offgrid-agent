//! Replays a stream recorded from LM Studio 0.4 (Qwen3.5-9B, one fs_list call).
use backends::normalize::StreamNormalizer;
use backends::{BackendEvent, Channel};

#[test]
fn recorded_lmstudio_tool_call_stream() {
    let raw = include_str!("fixtures/lmstudio_tool_call.sse");
    let mut n = StreamNormalizer::new();
    let mut events = Vec::new();
    for line in raw.lines() {
        let Some(data) = line.strip_prefix("data: ") else { continue };
        if data == "[DONE]" {
            break;
        }
        events.extend(n.push_chunk(&serde_json::from_str(data).unwrap()).unwrap());
    }
    let (rest, info) = n.finish();
    events.extend(rest);
    let thinking: String = events
        .iter()
        .filter_map(|e| match e {
            BackendEvent::Delta { channel: Channel::Thinking, text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(thinking.starts_with("The user wants to list"), "{thinking}");
    let calls: Vec<_> = events.iter().filter_map(|e| if let BackendEvent::ToolCall(c) = e { Some(c) } else { None }).collect();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].name, "fs_list");
    assert!(calls[0].args.is_object() && calls[0].args_error.is_none(), "{:?}", calls[0]);
    assert_eq!(info.finish_reason.as_deref(), Some("tool_calls"));
    assert_eq!(info.usage.prompt_tokens, 277);
    assert_eq!(info.usage.completion_tokens, 74);
}
