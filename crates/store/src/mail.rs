//! Local mail cache (migration v5): headers and cleaned bodies synced from
//! Thunderbird, searched with FTS5. Rows are keyed by (folder, Message-ID).

use std::collections::HashSet;

use anyhow::Result;
use chrono::Utc;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::Store;

/// One message as the sync writes it (body comes later, in a second pass).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MailHeader {
    pub message_id: String,
    pub folder_path: String,
    pub account: String,
    pub author: String,
    pub recipients: String,
    pub cc: String,
    pub subject: String,
    /// RFC 3339, UTC.
    pub date: String,
    pub snippet: String,
    pub tags: Vec<String>,
    pub read: bool,
    pub flagged: bool,
    pub thread_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MailRow {
    #[serde(flatten)]
    pub header: MailHeader,
    pub body: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MailHit {
    pub message_id: String,
    pub folder_path: String,
    pub author: String,
    pub subject: String,
    pub date: String,
    pub read: bool,
    pub flagged: bool,
    /// Matching text with [brackets] around the hits.
    pub excerpt: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MailSyncState {
    pub folder_path: String,
    pub account: String,
    pub name: String,
    pub last_sync: Option<String>,
    pub last_error: Option<String>,
    pub messages: i64,
}

#[derive(Debug, Clone, Default)]
pub struct MailQuery<'a> {
    pub text: &'a str,
    pub folder: Option<&'a str>,
    /// Inclusive RFC 3339 / date bounds, compared as text (dates are stored in UTC).
    pub since: Option<&'a str>,
    pub until: Option<&'a str>,
    pub unread_only: bool,
    pub limit: usize,
}

/// User words → an FTS5 query: every word must match (prefix match), and
/// `from:` / `subject:` / `body:` restrict a word to one column. Quotes keep
/// FTS syntax characters in the input from being interpreted.
pub fn fts_query(text: &str) -> String {
    let mut parts = Vec::new();
    for word in text.split_whitespace() {
        let (col, w) = match word.split_once(':') {
            Some(("from", w)) => (Some("author"), w),
            Some(("subject", w)) => (Some("subject"), w),
            Some(("body", w)) => (Some("body"), w),
            _ => (None, word),
        };
        // Keep letters, digits and inner punctuation of addresses; FTS tokenizes the rest.
        let tokens: Vec<String> = w.split(|c: char| !c.is_alphanumeric()).filter(|t| !t.is_empty()).map(|t| format!("\"{t}\"*")).collect();
        if tokens.is_empty() {
            continue;
        }
        // A word like jane.doe@x.com becomes a phrase of its tokens.
        let term = if tokens.len() == 1 { tokens[0].clone() } else { format!("\"{}\"", w.split(|c: char| !c.is_alphanumeric()).filter(|t| !t.is_empty()).collect::<Vec<_>>().join(" ")) };
        parts.push(match col {
            Some(c) => format!("{c} : {term}"),
            None => term,
        });
    }
    parts.join(" AND ")
}

impl Store {
    /// Inserts or refreshes a header (state, tags, subject); keeps a stored body.
    /// Returns true when the message is new.
    pub fn upsert_mail_header(&self, h: &MailHeader) -> Result<bool> {
        let conn = self.conn();
        let exists: bool = conn
            .query_row("SELECT 1 FROM mail_messages WHERE folder_path = ?1 AND message_id = ?2", params![h.folder_path, h.message_id], |_| Ok(()))
            .optional()?
            .is_some();
        let tags = serde_json::to_string(&h.tags)?;
        let now = Utc::now().to_rfc3339();
        if exists {
            conn.execute(
                "UPDATE mail_messages SET account = ?3, author = ?4, recipients = ?5, cc = ?6, subject = ?7, date = ?8, snippet = ?9,
                 tags = ?10, read = ?11, flagged = ?12, thread_id = ?13, synced_at = ?14 WHERE folder_path = ?1 AND message_id = ?2",
                params![h.folder_path, h.message_id, h.account, h.author, h.recipients, h.cc, h.subject, h.date, h.snippet, tags, h.read, h.flagged, h.thread_id, now],
            )?;
        } else {
            conn.execute(
                "INSERT INTO mail_messages (folder_path, message_id, account, author, recipients, cc, subject, date, snippet, tags, read, flagged, thread_id, synced_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![h.folder_path, h.message_id, h.account, h.author, h.recipients, h.cc, h.subject, h.date, h.snippet, tags, h.read, h.flagged, h.thread_id, now],
            )?;
        }
        Ok(!exists)
    }

    /// Messages of a folder still without a body, newest first.
    pub fn mail_missing_bodies(&self, folder_path: &str, limit: usize) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut st = conn.prepare("SELECT message_id FROM mail_messages WHERE folder_path = ?1 AND body IS NULL ORDER BY date DESC LIMIT ?2")?;
        let rows = st.query_map(params![folder_path, limit as i64], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
        Ok(rows)
    }

    pub fn set_mail_body(&self, folder_path: &str, message_id: &str, body: &str) -> Result<()> {
        self.conn().execute("UPDATE mail_messages SET body = ?3 WHERE folder_path = ?1 AND message_id = ?2", params![folder_path, message_id, body])?;
        Ok(())
    }

    /// Removes cached messages of a folder dated at or after `since` that the
    /// latest complete listing no longer has (moved or deleted). Returns the count.
    pub fn prune_mail(&self, folder_path: &str, since: &str, present: &HashSet<String>) -> Result<usize> {
        let conn = self.conn();
        let ids: Vec<String> = {
            let mut st = conn.prepare("SELECT message_id FROM mail_messages WHERE folder_path = ?1 AND date >= ?2")?;
            st.query_map(params![folder_path, since], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
        };
        let mut n = 0;
        for id in ids.iter().filter(|i| !present.contains(*i)) {
            n += conn.execute("DELETE FROM mail_messages WHERE folder_path = ?1 AND message_id = ?2", params![folder_path, id])?;
        }
        Ok(n)
    }

    /// Full-text search, best match first; an empty text lists the newest messages.
    pub fn search_mail(&self, q: &MailQuery) -> Result<Vec<MailHit>> {
        let conn = self.conn();
        let limit = q.limit.clamp(1, 200) as i64;
        let fts = fts_query(q.text);
        let ranked = !fts.is_empty();
        let mut sql = String::new();
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if fts.is_empty() {
            sql.push_str("SELECT m.message_id, m.folder_path, m.author, m.subject, m.date, m.read, m.flagged, m.snippet FROM mail_messages m WHERE 1=1");
        } else {
            sql.push_str(
                "SELECT m.message_id, m.folder_path, m.author, m.subject, m.date, m.read, m.flagged, snippet(mail_fts, 2, '[', ']', '…', 16)
                 FROM mail_fts JOIN mail_messages m ON m.id = mail_fts.rowid WHERE mail_fts MATCH ?",
            );
            args.push(Box::new(fts));
        }
        if let Some(f) = q.folder {
            sql.push_str(" AND m.folder_path = ?");
            args.push(Box::new(f.to_string()));
        }
        if let Some(s) = q.since {
            sql.push_str(" AND m.date >= ?");
            args.push(Box::new(s.to_string()));
        }
        if let Some(u) = q.until {
            sql.push_str(" AND m.date <= ?");
            // A bare date includes that whole day.
            args.push(Box::new(if u.len() == 10 { format!("{u}T23:59:59Z") } else { u.to_string() }));
        }
        if q.unread_only {
            sql.push_str(" AND m.read = 0");
        }
        sql.push_str(if ranked { " ORDER BY bm25(mail_fts, 5.0, 3.0, 1.0), m.date DESC" } else { " ORDER BY m.date DESC" });
        sql.push_str(" LIMIT ?");
        args.push(Box::new(limit));
        let mut st = conn.prepare(&sql)?;
        let rows = st
            .query_map(rusqlite::params_from_iter(args.iter().map(|b| b.as_ref())), |r| {
                Ok(MailHit {
                    message_id: r.get(0)?,
                    folder_path: r.get(1)?,
                    author: r.get(2)?,
                    subject: r.get(3)?,
                    date: r.get(4)?,
                    read: r.get(5)?,
                    flagged: r.get(6)?,
                    excerpt: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn get_mail(&self, folder_path: &str, message_id: &str) -> Result<Option<MailRow>> {
        let conn = self.conn();
        Ok(conn
            .query_row(
                "SELECT message_id, folder_path, account, author, recipients, cc, subject, date, snippet, tags, read, flagged, thread_id, body
                 FROM mail_messages WHERE folder_path = ?1 AND message_id = ?2",
                params![folder_path, message_id],
                |r| {
                    Ok(MailRow {
                        header: MailHeader {
                            message_id: r.get(0)?,
                            folder_path: r.get(1)?,
                            account: r.get(2)?,
                            author: r.get(3)?,
                            recipients: r.get(4)?,
                            cc: r.get(5)?,
                            subject: r.get(6)?,
                            date: r.get(7)?,
                            snippet: r.get(8)?,
                            tags: serde_json::from_str(&r.get::<_, String>(9)?).unwrap_or_default(),
                            read: r.get(10)?,
                            flagged: r.get(11)?,
                            thread_id: r.get(12)?,
                        },
                        body: r.get(13)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn mail_count(&self) -> Result<i64> {
        Ok(self.conn().query_row("SELECT count(*) FROM mail_messages", [], |r| r.get(0))?)
    }

    pub fn set_mail_sync_state(&self, s: &MailSyncState) -> Result<()> {
        self.conn().execute(
            "INSERT INTO mail_sync_state (folder_path, account, name, last_sync, last_error, messages) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(folder_path) DO UPDATE SET account = ?2, name = ?3, last_sync = coalesce(?4, last_sync), last_error = ?5, messages = ?6",
            params![s.folder_path, s.account, s.name, s.last_sync, s.last_error, s.messages],
        )?;
        Ok(())
    }

    pub fn mail_sync_states(&self) -> Result<Vec<MailSyncState>> {
        let conn = self.conn();
        let mut st = conn.prepare("SELECT folder_path, account, name, last_sync, last_error, messages FROM mail_sync_state ORDER BY account, name")?;
        let rows = st
            .query_map([], |r| Ok(MailSyncState { folder_path: r.get(0)?, account: r.get(1)?, name: r.get(2)?, last_sync: r.get(3)?, last_error: r.get(4)?, messages: r.get(5)? }))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Messages cached for a folder.
    pub fn mail_folder_count(&self, folder_path: &str) -> Result<i64> {
        Ok(self.conn().query_row("SELECT count(*) FROM mail_messages WHERE folder_path = ?1", params![folder_path], |r| r.get(0))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(id: &str, subject: &str, author: &str, date: &str) -> MailHeader {
        MailHeader {
            message_id: id.into(),
            folder_path: "imap://me/INBOX".into(),
            account: "account1".into(),
            author: author.into(),
            recipients: "me@x.test".into(),
            subject: subject.into(),
            date: date.into(),
            snippet: format!("snippet of {subject}"),
            ..Default::default()
        }
    }

    #[test]
    fn fts_query_quotes_words_and_maps_fields() {
        assert_eq!(fts_query("design review"), "\"design\"* AND \"review\"*");
        assert_eq!(fts_query("from:priya subject:agenda"), "author : \"priya\"* AND subject : \"agenda\"*");
        assert_eq!(fts_query("jane.doe@x.test"), "\"jane doe x test\"");
        assert_eq!(fts_query("NEAR( \" * ^"), "\"NEAR\"*");
        assert_eq!(fts_query("  "), "");
    }

    #[test]
    fn headers_bodies_search_and_prune() {
        let t = tempfile::tempdir().unwrap();
        let s = Store::open_in_memory(t.path()).unwrap();
        assert!(s.upsert_mail_header(&h("a@x", "Design review moved", "Priya Nair <priya@acme.test>", "2026-12-15T10:00:00Z")).unwrap());
        assert!(s.upsert_mail_header(&h("b@x", "Weekly digest", "News <news@digest.test>", "2026-12-14T06:00:00Z")).unwrap());
        // Refresh keeps it one row and updates state.
        let mut a = h("a@x", "Design review moved", "Priya Nair <priya@acme.test>", "2026-12-15T10:00:00Z");
        a.read = true;
        assert!(!s.upsert_mail_header(&a).unwrap());
        assert_eq!(s.mail_count().unwrap(), 2);

        assert_eq!(s.mail_missing_bodies("imap://me/INBOX", 10).unwrap(), vec!["a@x".to_string(), "b@x".to_string()]);
        s.set_mail_body("imap://me/INBOX", "a@x", "Please bring the updated slides to Room 4B.").unwrap();
        assert_eq!(s.mail_missing_bodies("imap://me/INBOX", 10).unwrap(), vec!["b@x".to_string()]);

        let q = |text| s.search_mail(&MailQuery { text, limit: 10, ..Default::default() }).unwrap();
        let hits = q("slides");
        assert_eq!(hits.len(), 1);
        assert!(hits[0].read && hits[0].excerpt.contains("[slides]"), "{:?}", hits[0]);
        assert_eq!(q("from:priya").len(), 1);
        assert_eq!(q("from:digest").len(), 1);
        assert_eq!(q("dig").len(), 1, "prefix match");
        assert_eq!(q("").len(), 2, "empty text lists newest");
        assert_eq!(q("")[0].message_id, "a@x");
        let since = s.search_mail(&MailQuery { text: "", since: Some("2026-12-15"), limit: 10, ..Default::default() }).unwrap();
        assert_eq!(since.len(), 1);
        let unread = s.search_mail(&MailQuery { text: "", unread_only: true, limit: 10, ..Default::default() }).unwrap();
        assert_eq!(unread.iter().map(|m| m.message_id.as_str()).collect::<Vec<_>>(), vec!["b@x"]);

        let row = s.get_mail("imap://me/INBOX", "a@x").unwrap().unwrap();
        assert_eq!(row.body.as_deref(), Some("Please bring the updated slides to Room 4B."));

        // b is gone from the folder: pruned, and out of the index.
        let present: HashSet<String> = ["a@x".to_string()].into();
        assert_eq!(s.prune_mail("imap://me/INBOX", "2026-12-01", &present).unwrap(), 1);
        assert!(q("digest").is_empty());
        assert_eq!(s.mail_count().unwrap(), 1);

        s.set_mail_sync_state(&MailSyncState { folder_path: "imap://me/INBOX".into(), account: "account1".into(), name: "Inbox".into(), last_sync: Some("t1".into()), last_error: None, messages: 1 }).unwrap();
        s.set_mail_sync_state(&MailSyncState { folder_path: "imap://me/INBOX".into(), account: "account1".into(), name: "Inbox".into(), last_sync: None, last_error: Some("offline".into()), messages: 1 }).unwrap();
        let st = s.mail_sync_states().unwrap();
        assert_eq!((st[0].last_sync.as_deref(), st[0].last_error.as_deref()), (Some("t1"), Some("offline")), "a failed sync keeps the last good time");
    }
}
