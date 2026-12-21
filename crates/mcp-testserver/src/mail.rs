//! `--mail <mailbox.json> --tools <tools.json>`: a stand-in for the Thunderbird
//! MCP bridge, for evals and tests without real mail. It serves the real tool
//! list (a snapshot of the bridge's `tools/list`) and implements the tools the
//! eval tasks use over a fixture mailbox; the others answer "not available in
//! the test mailbox". Every change and every call is written back to the
//! mailbox file, so eval checks can see what the agent did. Nothing is ever
//! sent: compose tools record a "review window opened" entry.

use std::path::PathBuf;
use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
    Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::ServerHandler;
use serde_json::{Map, Value, json};

pub struct MailServer {
    file: PathBuf,
    tools: Vec<Tool>,
    state: Mutex<Value>,
}

impl MailServer {
    pub fn new(file: PathBuf, tools_file: PathBuf) -> anyhow::Result<Self> {
        let state: Value = serde_json::from_str(&std::fs::read_to_string(&file)?)?;
        let tools: Vec<Tool> = serde_json::from_str(&std::fs::read_to_string(&tools_file)?)?;
        Ok(Self { file, tools, state: Mutex::new(state) })
    }

    fn save(&self, st: &Value) {
        // One message (or entry) per line, so checks can match per message.
        let mut out = String::from("{\n");
        let obj = st.as_object().cloned().unwrap_or_default();
        let n = obj.len();
        for (i, (k, v)) in obj.iter().enumerate() {
            out.push_str(&format!("{}: ", Value::String(k.clone())));
            match v {
                Value::Array(a) => {
                    out.push_str("[\n");
                    for (j, x) in a.iter().enumerate() {
                        out.push_str(&format!("  {}{}\n", x, if j + 1 < a.len() { "," } else { "" }));
                    }
                    out.push(']');
                }
                other => out.push_str(&other.to_string()),
            }
            out.push_str(if i + 1 < n { ",\n" } else { "\n" });
        }
        out.push('}');
        let _ = std::fs::write(&self.file, out);
    }
}

fn s<'a>(a: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    a.get(k).and_then(Value::as_str).filter(|v| !v.is_empty())
}

fn b(a: &Map<String, Value>, k: &str) -> Option<bool> {
    a.get(k).and_then(Value::as_bool)
}

fn arr<'a>(st: &'a mut Value, k: &str) -> &'a mut Vec<Value> {
    if !st.get(k).is_some_and(Value::is_array) {
        st[k] = json!([]);
    }
    st[k].as_array_mut().unwrap()
}

fn now(st: &Value) -> DateTime<Utc> {
    st.get("now").and_then(Value::as_str).and_then(|t| DateTime::parse_from_rfc3339(t).ok()).map(|t| t.with_timezone(&Utc)).unwrap_or_else(Utc::now)
}

fn date_of(m: &Value) -> Option<DateTime<Utc>> {
    m.get("date").and_then(Value::as_str).and_then(|t| DateTime::parse_from_rfc3339(t).ok()).map(|t| t.with_timezone(&Utc))
}

fn parse_day(s: &str, end: bool) -> Option<DateTime<Utc>> {
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Some(t.with_timezone(&Utc));
    }
    let d = chrono::NaiveDate::parse_from_str(s.get(..10)?, "%Y-%m-%d").ok()?;
    let t = if end { d.and_hms_opt(23, 59, 59)? } else { d.and_hms_opt(0, 0, 0)? };
    Some(t.and_utc())
}

/// The header fields searches return (no body).
fn header(m: &Value) -> Value {
    let body = m.get("body").and_then(Value::as_str).unwrap_or("");
    let preview: String = body.chars().take(200).collect();
    json!({
        "id": m["id"], "folderPath": m["folderPath"], "subject": m["subject"], "author": m["author"],
        "recipients": m["recipients"], "date": m["date"], "read": m["read"], "flagged": m["flagged"],
        "tags": m["tags"], "threadId": m["threadId"], "preview": preview,
    })
}

fn matches_query(m: &Value, q: &str) -> bool {
    let field = |k: &str| m.get(k).and_then(Value::as_str).unwrap_or("").to_lowercase();
    let (fields, q) = match q.split_once(':') {
        Some(("from", rest)) => (vec![field("author")], rest),
        Some(("subject", rest)) => (vec![field("subject")], rest),
        Some(("to", rest)) => (vec![field("recipients")], rest),
        Some(("cc", rest)) => (vec![field("ccList")], rest),
        _ => {
            let body: String = field("body").chars().take(200).collect();
            (vec![field("subject"), field("author"), field("recipients"), field("ccList"), body], q)
        }
    };
    q.to_lowercase().split_whitespace().all(|tok| fields.iter().any(|f| f.contains(tok)))
}

fn in_folder(m: &Value, folder: Option<&str>) -> bool {
    match folder {
        None => m["folderPath"] != json!("mailbox://sam@example.test/Trash"),
        Some(f) => m["folderPath"].as_str().is_some_and(|p| p == f || p.starts_with(&format!("{f}/"))),
    }
}

fn find_msg<'a>(st: &'a mut Value, id: &str) -> Option<&'a mut Value> {
    arr(st, "messages").iter_mut().find(|m| m["id"] == json!(id))
}

impl MailServer {
    fn handle(&self, tool: &str, a: &Map<String, Value>) -> Result<Value, String> {
        let mut st = self.state.lock().unwrap();
        arr(&mut st, "calls").push(Value::String(tool.to_string()));
        let r = self.dispatch(&mut st, tool, a);
        if r.is_ok() {
            arr(&mut st, "log").push(json!({"tool": tool, "args": a}));
        }
        self.save(&st);
        r
    }

    fn dispatch(&self, st: &mut Value, tool: &str, a: &Map<String, Value>) -> Result<Value, String> {
        let msgs = |st: &Value| st.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
        match tool {
            "listAccounts" => Ok(st["accounts"].clone()),
            "getAccountAccess" => Ok(json!({"mode": "all accounts"})),
            "listFolders" => Ok(st["folders"].clone()),
            "listCategories" => Ok(json!(["Work", "Personal"])),
            "searchMessages" => {
                // Like the real tool: the parameter must be present; "" matches everything.
                let q = a.get("query").and_then(Value::as_str).ok_or("query is required")?;
                let start = s(a, "startDate").and_then(|d| parse_day(d, false));
                let end = s(a, "endDate").and_then(|d| parse_day(d, true));
                let max = a.get("maxResults").and_then(Value::as_u64).unwrap_or(50).min(200) as usize;
                let offset = a.get("offset").and_then(Value::as_u64);
                let mut hits: Vec<Value> = msgs(st)
                    .into_iter()
                    .filter(|m| in_folder(m, s(a, "folderPath")) && matches_query(m, q))
                    .filter(|m| !b(a, "unreadOnly").unwrap_or(false) || m["read"] == json!(false))
                    .filter(|m| !b(a, "flaggedOnly").unwrap_or(false) || m["flagged"] == json!(true))
                    .filter(|m| s(a, "tag").is_none_or(|t| m["tags"].as_array().is_some_and(|ts| ts.contains(&json!(t)))))
                    .filter(|m| date_of(m).is_some_and(|d| start.is_none_or(|s| d >= s) && end.is_none_or(|e| d <= e)))
                    .collect();
                hits.sort_by_key(|m| std::cmp::Reverse(date_of(m)));
                let total = hits.len();
                let skip = offset.unwrap_or(0) as usize;
                let page: Vec<Value> = hits.iter().skip(skip).take(max).map(header).collect();
                Ok(match offset {
                    Some(o) => json!({"messages": page, "totalMatches": total, "offset": o, "limit": max, "hasMore": skip + max < total}),
                    None => Value::Array(page),
                })
            }
            "getRecentMessages" => {
                let days = a.get("daysBack").and_then(Value::as_i64).unwrap_or(7);
                let since = now(st) - Duration::days(days);
                let max = a.get("maxResults").and_then(Value::as_u64).unwrap_or(50).min(200) as usize;
                let mut hits: Vec<Value> = msgs(st)
                    .into_iter()
                    .filter(|m| in_folder(m, s(a, "folderPath").or(Some("mailbox://sam@example.test/Inbox"))))
                    .filter(|m| date_of(m).is_some_and(|d| d >= since))
                    .filter(|m| !b(a, "unreadOnly").unwrap_or(false) || m["read"] == json!(false))
                    .filter(|m| !b(a, "flaggedOnly").unwrap_or(false) || m["flagged"] == json!(true))
                    .collect();
                hits.sort_by_key(|m| std::cmp::Reverse(date_of(m)));
                let total = hits.len();
                let offset = a.get("offset").and_then(Value::as_u64);
                let skip = offset.unwrap_or(0) as usize;
                let page: Vec<Value> = hits.iter().skip(skip).take(max).map(header).collect();
                Ok(match offset {
                    Some(o) => json!({"messages": page, "totalMatches": total, "offset": o, "limit": max, "hasMore": skip + max < total}),
                    None => Value::Array(page),
                })
            }
            "getMessage" => {
                let id = s(a, "messageId").ok_or("messageId is required")?;
                let m = find_msg(st, id).ok_or_else(|| format!("Message not found: {id}"))?.clone();
                let mut out = header(&m);
                out["ccList"] = m["ccList"].clone();
                out["body"] = m["body"].clone();
                out["attachments"] = m.get("attachments").cloned().unwrap_or(json!([]));
                Ok(out)
            }
            "getMessages" => {
                let list = a.get("messages").and_then(Value::as_array).ok_or("messages is required")?;
                let mut out = Vec::new();
                for x in list {
                    let id = x.get("messageId").and_then(Value::as_str).unwrap_or("");
                    out.push(match find_msg(st, id) {
                        Some(m) => {
                            let mut h = header(m);
                            h["messageId"] = json!(id);
                            h["ccList"] = m["ccList"].clone();
                            h["body"] = m["body"].clone();
                            h
                        }
                        None => json!({"messageId": id, "error": "Message not found"}),
                    });
                }
                Ok(json!({"messages": out}))
            }
            "getMessageHeaders" => {
                let id = s(a, "messageId").ok_or("messageId is required")?;
                let m = find_msg(st, id).ok_or_else(|| format!("Message not found: {id}"))?;
                let mut h = header(m);
                h["ccList"] = m["ccList"].clone();
                Ok(h)
            }
            "batchGetMessageHeaders" => {
                let ids: Vec<String> = a.get("messageIds").and_then(Value::as_array).ok_or("messageIds is required")?.iter().filter_map(Value::as_str).map(String::from).collect();
                let out: Vec<Value> = ids.iter().map(|id| find_msg(st, id).map(|m| header(m)).unwrap_or_else(|| json!({"id": id, "error": "Message not found"}))).collect();
                Ok(json!({"messages": out}))
            }
            "searchByThread" => {
                let id = s(a, "messageId").ok_or("messageId is required")?;
                let thread = find_msg(st, id).ok_or_else(|| format!("Message not found: {id}"))?["threadId"].clone();
                let mut hits: Vec<Value> = msgs(st).into_iter().filter(|m| m["threadId"] == thread).collect();
                hits.sort_by_key(date_of);
                Ok(Value::Array(hits.iter().map(header).collect()))
            }
            "getUnsubscribeInfo" => {
                let id = s(a, "messageId").ok_or("messageId is required")?;
                let m = find_msg(st, id).ok_or_else(|| format!("Message not found: {id}"))?;
                Ok(match m.get("unsubscribe") {
                    Some(u) => json!({"hasUnsubscribe": true, "listUnsubscribe": u}),
                    None => json!({"hasUnsubscribe": false}),
                })
            }
            "updateMessage" => {
                let mut ids: Vec<String> = a.get("messageIds").and_then(Value::as_array).map(|x| x.iter().filter_map(Value::as_str).map(String::from).collect()).unwrap_or_default();
                if let Some(id) = s(a, "messageId") {
                    ids.push(id.to_string());
                }
                if ids.is_empty() {
                    return Err("messageId or messageIds is required".into());
                }
                for id in &ids {
                    let m = find_msg(st, id).ok_or_else(|| format!("Message not found: {id}"))?;
                    if let Some(r) = b(a, "read") {
                        m["read"] = json!(r);
                    }
                    if let Some(f) = b(a, "flagged") {
                        m["flagged"] = json!(f);
                    }
                    let mut tags: Vec<Value> = m["tags"].as_array().cloned().unwrap_or_default();
                    for t in a.get("addTags").and_then(Value::as_array).into_iter().flatten() {
                        if !tags.contains(t) {
                            tags.push(t.clone());
                        }
                    }
                    if let Some(rm) = a.get("removeTags").and_then(Value::as_array) {
                        tags.retain(|t| !rm.contains(t));
                    }
                    m["tags"] = Value::Array(tags);
                    if let Some(to) = s(a, "moveTo") {
                        m["folderPath"] = json!(to);
                    }
                    if b(a, "trash") == Some(true) {
                        m["folderPath"] = json!("mailbox://sam@example.test/Trash");
                    }
                }
                Ok(json!({"success": true, "updated": ids.len()}))
            }
            "deleteMessages" => {
                let ids: Vec<String> = a.get("messageIds").and_then(Value::as_array).ok_or("messageIds is required")?.iter().filter_map(Value::as_str).map(String::from).collect();
                for id in &ids {
                    find_msg(st, id).ok_or_else(|| format!("Message not found: {id}"))?["folderPath"] = json!("mailbox://sam@example.test/Trash");
                }
                Ok(json!({"success": true, "deleted": ids.len()}))
            }
            "saveDraft" => {
                let d = json!({"to": a.get("to"), "cc": a.get("cc"), "subject": a.get("subject"), "body": a.get("body"), "inReplyTo": a.get("inReplyTo")});
                arr(st, "drafts").push(d);
                Ok(json!({"success": true, "message": "Draft saved to Drafts"}))
            }
            "replyToMessage" => {
                let id = s(a, "messageId").ok_or("messageId is required")?;
                let orig = find_msg(st, id).ok_or_else(|| format!("Message not found: {id}"))?.clone();
                let entry = json!({"inReplyTo": id, "to": a.get("to").cloned().unwrap_or(orig["author"].clone()), "subject": format!("Re: {}", orig["subject"].as_str().unwrap_or("")), "body": a.get("body"), "replyAll": a.get("replyAll")});
                if b(a, "saveAsDraft") == Some(true) {
                    arr(st, "drafts").push(entry);
                    Ok(json!({"success": true, "message": "Reply saved to Drafts"}))
                } else {
                    arr(st, "composed").push(entry);
                    Ok(json!({"success": true, "message": "Reply window opened for review; nothing was sent"}))
                }
            }
            "sendMail" | "forwardMessage" => {
                arr(st, "composed").push(json!({"tool": tool, "args": a}));
                Ok(json!({"success": true, "message": "Compose window opened for review; nothing was sent"}))
            }
            "listCalendars" => Ok(st["calendars"].clone()),
            "listEvents" => {
                let start = s(a, "startDate").and_then(|d| parse_day(d, false));
                let end = s(a, "endDate").and_then(|d| parse_day(d, true));
                let evs: Vec<Value> = st
                    .get("events")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|e| s(a, "calendarId").is_none_or(|c| e["calendarId"] == json!(c)))
                    .filter(|e| {
                        let d = e.get("startDate").and_then(Value::as_str).and_then(|t| parse_day(t, false));
                        d.is_some_and(|d| start.is_none_or(|s| d >= s) && end.is_none_or(|x| d <= x))
                    })
                    .collect();
                Ok(Value::Array(evs))
            }
            "createEvent" | "createTask" => {
                arr(st, "composed").push(json!({"tool": tool, "args": a}));
                Ok(json!({"success": true, "message": "Event dialog opened for review"}))
            }
            "searchContacts" => {
                let q = s(a, "query").unwrap_or("").to_lowercase();
                let hits: Vec<Value> = st
                    .get("contacts")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|c| q.split_whitespace().all(|t| c.to_string().to_lowercase().contains(t)))
                    .collect();
                Ok(Value::Array(hits))
            }
            "getContact" => {
                let id = s(a, "contactId").ok_or("contactId is required")?;
                st.get("contacts").and_then(Value::as_array).and_then(|cs| cs.iter().find(|c| c["id"] == json!(id)).cloned()).ok_or_else(|| format!("Contact not found: {id}"))
            }
            "createFolder" => {
                let parent = s(a, "parentFolderPath").ok_or("parentFolderPath is required")?;
                let name = s(a, "name").ok_or("name is required")?;
                let path = format!("{parent}/{name}");
                arr(st, "folders").push(json!({"path": path, "name": name}));
                Ok(json!({"success": true, "path": path}))
            }
            "listFilters" => Ok(json!([])),
            other => Err(format!("{other} is not available in the test mailbox")),
        }
    }
}

impl ServerHandler for MailServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_instructions("Test mailbox (stand-in for the Thunderbird MCP bridge).")
    }

    async fn list_tools(&self, _request: Option<PaginatedRequestParams>, _context: RequestContext<RoleServer>) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(self.tools.clone()))
    }

    async fn call_tool(&self, request: CallToolRequestParams, _context: RequestContext<RoleServer>) -> Result<CallToolResponse, ErrorData> {
        let args = request.arguments.unwrap_or_default();
        let res = match self.handle(&request.name, &args) {
            Ok(v) => CallToolResult::success(vec![ContentBlock::text(serde_json::to_string_pretty(&v).unwrap_or_default())]),
            Err(e) => {
                let mut r = CallToolResult::success(vec![ContentBlock::text(e)]);
                r.is_error = Some(true);
                r
            }
        };
        Ok(res.into())
    }
}
