//! Mail sync: copies headers and cleaned bodies from Thunderbird (through its
//! MCP server, read-only tools only) into the store's mail cache.
//!
//! Each folder (every Inbox, plus `[mail] folders`): list the recent window
//! with getRecentMessages (200 per page), upsert the headers, drop cached
//! messages the complete listing no longer has, then fetch missing bodies
//! with getMessages, 10 per call.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use store::{MailHeader, MailSyncState, Store};
use tools::mail::MailConfig;
use tools::mcp::McpServer;

const CALL_TIMEOUT: Duration = Duration::from_secs(60);
const PAGE: u64 = 200;
const MAX_PAGES: u64 = 25;

#[derive(Debug, Clone, Default, Serialize)]
pub struct FolderReport {
    pub name: String,
    pub path: String,
    pub new: usize,
    pub updated: usize,
    pub bodies: usize,
    pub pruned: usize,
    /// More bodies are still missing (fetched on the next sync).
    pub bodies_pending: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SyncReport {
    pub folders: Vec<FolderReport>,
    pub cached: i64,
}

impl SyncReport {
    pub fn summary(&self) -> String {
        let new: usize = self.folders.iter().map(|f| f.new).sum();
        let bodies: usize = self.folders.iter().map(|f| f.bodies).sum();
        let errs = self.folders.iter().filter(|f| f.error.is_some()).count();
        let mut s = format!("{} folder(s), {new} new, {bodies} bodies fetched, {} cached", self.folders.len(), self.cached);
        if errs > 0 {
            s.push_str(&format!(", {errs} failed"));
        }
        s
    }
}

/// One sync pass over every configured folder. Err only when Thunderbird
/// does not answer at all; a failing folder is reported and the rest go on.
pub async fn sync_mail(server: &McpServer, store: &Store, cfg: &MailConfig) -> Result<SyncReport> {
    sync_mail_at(server, store, cfg, Utc::now()).await
}

/// `sync_mail` with the clock Thunderbird's "days back" counts from (tests).
pub async fn sync_mail_at(server: &McpServer, store: &Store, cfg: &MailConfig, now: DateTime<Utc>) -> Result<SyncReport> {
    let folders = server.call_json("listFolders", json!({}), CALL_TIMEOUT).await.map_err(|e| anyhow!("Thunderbird is not answering: {e}"))?;
    let folders: Vec<Value> = match folders {
        Value::Array(a) => a,
        other => other.get("folders").and_then(Value::as_array).cloned().unwrap_or_default(),
    };
    let wanted = |f: &Value| {
        let path = f["path"].as_str().unwrap_or("");
        let name = f["name"].as_str().unwrap_or("");
        f["type"].as_str() == Some("inbox") || cfg.folders.iter().any(|w| w == path || w.eq_ignore_ascii_case(name))
    };
    let mut report = SyncReport::default();
    for f in folders.iter().filter(|f| wanted(f)) {
        let path = f["path"].as_str().unwrap_or_default().to_string();
        if path.is_empty() {
            continue;
        }
        let account = f["accountId"].as_str().unwrap_or("").to_string();
        let name = f["name"].as_str().unwrap_or(&path).to_string();
        let mut fr = FolderReport { name: name.clone(), path: path.clone(), ..Default::default() };
        let res = sync_folder(server, store, cfg, &path, &account, now, &mut fr).await;
        let count = store.mail_folder_count(&path).unwrap_or(0);
        let state = match &res {
            Ok(()) => MailSyncState { folder_path: path.clone(), account, name, last_sync: Some(now_str()), last_error: None, messages: count },
            Err(e) => {
                fr.error = Some(format!("{e:#}"));
                MailSyncState { folder_path: path.clone(), account, name, last_sync: None, last_error: Some(format!("{e:#}")), messages: count }
            }
        };
        store.set_mail_sync_state(&state)?;
        report.folders.push(fr);
    }
    report.cached = store.mail_count()?;
    Ok(report)
}

async fn sync_folder(server: &McpServer, store: &Store, cfg: &MailConfig, path: &str, account: &str, now: DateTime<Utc>, fr: &mut FolderReport) -> Result<()> {
    let synced_before = store.mail_sync_states()?.iter().any(|s| s.folder_path == path && s.last_sync.is_some());
    let days = if synced_before && store.mail_folder_count(path)? > 0 { cfg.window_days } else { cfg.initial_days }.max(1);
    // A little inside Thunderbird's own cutoff, so a message on the edge is never pruned by mistake.
    let since = fmt_time(now - chrono::Duration::days(days as i64) + chrono::Duration::hours(1));

    let mut present = HashSet::new();
    let mut complete = false;
    for page in 0..MAX_PAGES {
        let args = json!({"folderPath": path, "daysBack": days, "maxResults": PAGE, "offset": page * PAGE, "includeSubfolders": false});
        let v = server.call_json("getRecentMessages", args, CALL_TIMEOUT).await.map_err(|e| anyhow!(e))?;
        let (items, more) = match &v {
            Value::Array(a) => (a.clone(), false),
            Value::Object(o) => (o.get("messages").and_then(Value::as_array).cloned().unwrap_or_default(), o.get("hasMore").and_then(Value::as_bool).unwrap_or(false)),
            _ => (vec![], false),
        };
        for m in &items {
            let Some(h) = header_from(m, path, account) else { continue };
            present.insert(h.message_id.clone());
            if store.upsert_mail_header(&h)? {
                fr.new += 1;
            } else {
                fr.updated += 1;
            }
        }
        if !more {
            complete = true;
            break;
        }
    }
    // Only a complete listing can say a message left the folder.
    if complete {
        fr.pruned = store.prune_mail(path, &since, &present)?;
    }

    let missing = store.mail_missing_bodies(path, cfg.bodies_per_sync.max(1))?;
    for chunk in missing.chunks(10) {
        let refs: Vec<Value> = chunk.iter().map(|id| json!({"messageId": id, "folderPath": path})).collect();
        let v = server.call_json("getMessages", json!({"messages": refs, "bodyFormat": "text"}), CALL_TIMEOUT).await.map_err(|e| anyhow!(e))?;
        for m in v.get("messages").and_then(Value::as_array).into_iter().flatten() {
            let id = m["messageId"].as_str().or_else(|| m["id"].as_str()).unwrap_or_default();
            if id.is_empty() || !chunk.iter().any(|c| c == id) {
                continue;
            }
            // A message Thunderbird cannot read gets an empty body, so it is not retried forever.
            let body = if m.get("error").is_some() { String::new() } else { clean_body(m["body"].as_str().unwrap_or(""), cfg.body_chars) };
            store.set_mail_body(path, id, &body)?;
            fr.bodies += 1;
        }
    }
    fr.bodies_pending = !store.mail_missing_bodies(path, 1)?.is_empty();
    Ok(())
}

fn header_from(m: &Value, folder: &str, account: &str) -> Option<MailHeader> {
    let id = m["id"].as_str().filter(|s| !s.is_empty())?.to_string();
    let s = |k: &str| m[k].as_str().unwrap_or("").to_string();
    let date = m["date"].as_str().and_then(|d| DateTime::parse_from_rfc3339(d).ok()).map(|d| fmt_time(d.with_timezone(&Utc))).unwrap_or_default();
    Some(MailHeader {
        message_id: id,
        folder_path: folder.to_string(),
        account: account.to_string(),
        author: s("author"),
        recipients: s("recipients"),
        cc: s("ccList"),
        subject: s("subject"),
        date,
        snippet: s("preview"),
        tags: m["tags"].as_array().map(|a| a.iter().filter_map(|t| t.as_str().map(String::from)).collect()).unwrap_or_default(),
        read: m["read"].as_bool().unwrap_or(false),
        flagged: m["flagged"].as_bool().unwrap_or(false),
        thread_id: match &m["threadId"] {
            Value::Null => None,
            Value::String(t) => Some(t.clone()),
            other => Some(other.to_string()),
        },
    })
}

/// A mail body for the cache and the triage model: quoted replies, forwarded
/// history and signature dashes cut off, blank runs collapsed, length capped.
pub fn clean_body(text: &str, max_chars: usize) -> String {
    let mut out: Vec<&str> = Vec::new();
    for line in text.lines() {
        let t = line.trim_end();
        let lt = t.trim_start();
        let lower = lt.to_ascii_lowercase();
        // Everything from the reply header or signature on is history.
        if lower.starts_with("-----original message-----") || lower.starts_with("________________________________") || t == "-- " || t == "--" {
            break;
        }
        if lower.starts_with("on ") && lower.ends_with(" wrote:") {
            break;
        }
        if lt.starts_with('>') {
            continue;
        }
        if t.is_empty() && out.last().is_none_or(|l| l.is_empty()) {
            continue;
        }
        out.push(t);
    }
    while out.last().is_some_and(|l| l.is_empty()) {
        out.pop();
    }
    let s = out.join("\n");
    if s.chars().count() > max_chars { format!("{}…", s.chars().take(max_chars).collect::<String>()) } else { s }
}

fn fmt_time(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn now_str() -> String {
    fmt_time(Utc::now())
}

/// Syncs every `sync_minutes`, sooner (2 minutes) after a failure; `done`
/// gets each pass's result. Runs until the task is dropped.
pub async fn run_sync_loop(server: Arc<McpServer>, store: Arc<Store>, cfg: MailConfig, done: impl Fn(&Result<SyncReport>) + Send) {
    loop {
        let res = sync_mail(&server, &store, &cfg).await;
        match &res {
            Ok(r) => tracing::info!("mail sync: {}", r.summary()),
            Err(e) => tracing::warn!("mail sync: {e:#}"),
        }
        let failed = res.is_err();
        let more = res.as_ref().is_ok_and(|r| r.folders.iter().any(|f| f.bodies_pending));
        done(&res);
        // Backlog of bodies: continue soon; offline: retry in 2 minutes.
        let wait = if failed { 2 * 60 } else if more { 30 } else { cfg.sync_minutes.max(1) * 60 };
        tokio::time::sleep(Duration::from_secs(wait)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies_lose_quotes_history_and_signatures() {
        let b = "Hi Sam,\r\n\r\n\r\nSee you Thursday.\r\n> old line\r\nThanks\r\n-- \r\nPriya\r\nOn Mon, Dec 14, 2026 at 9:00 Sam wrote:\r\n> earlier";
        assert_eq!(clean_body(b, 1000), "Hi Sam,\n\nSee you Thursday.\nThanks");
        assert_eq!(clean_body("abcdef", 3), "abc…");
        assert_eq!(clean_body("x\n-----Original Message-----\nFrom: y", 100), "x");
    }

    #[test]
    fn headers_normalize_dates_and_thread_ids() {
        let m = json!({"id": "a@x", "subject": "S", "author": "A", "recipients": "R", "date": "2026-12-15T10:12:00.000Z", "read": true, "tags": ["$label1"], "threadId": 42, "preview": "p"});
        let h = header_from(&m, "F", "acc").unwrap();
        assert_eq!((h.date.as_str(), h.thread_id.as_deref(), h.read, h.snippet.as_str()), ("2026-12-15T10:12:00Z", Some("42"), true, "p"));
        assert!(header_from(&json!({"subject": "no id"}), "F", "acc").is_none());
    }
}
