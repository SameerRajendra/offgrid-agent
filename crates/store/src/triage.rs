//! Mail triage results and the user's own labels (migration v6). Both outlive
//! the cached message, so a week can still be scored after mail is archived.

use anyhow::Result;
use chrono::Utc;
use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::Store;

/// What the fixed rules say about a message.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RuleResult {
    /// "high" and "low" are final; "" leaves the message to the model.
    pub verdict: String,
    pub reason: String,
    /// Important by the rules alone (keywords included), for comparison.
    pub important: bool,
}

/// What the model says about a message.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelResult {
    /// high, normal or low.
    pub importance: String,
    pub reason: String,
    pub action_needed: bool,
    /// YYYY-MM-DD.
    pub deadline: Option<String>,
}

/// A cached message with its triage and label.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TriagedMail {
    pub message_id: String,
    pub folder_path: String,
    pub author: String,
    pub subject: String,
    pub date: String,
    pub snippet: String,
    pub read: bool,
    pub flagged: bool,
    pub rule: Option<RuleResult>,
    pub model: Option<ModelResult>,
    pub label: Option<bool>,
}

impl TriagedMail {
    /// In the digest: the rules decide when they can, otherwise the model.
    /// None: not classified yet.
    pub fn important(&self) -> Option<bool> {
        match self.rule.as_ref().map(|r| r.verdict.as_str()) {
            Some("high") => Some(true),
            Some("low") => Some(false),
            _ => self.model.as_ref().map(|m| m.importance == "high" || m.action_needed),
        }
    }
}

/// A message the model still has to look at.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingMail {
    pub message_id: String,
    pub folder_path: String,
    pub author: String,
    pub recipients: String,
    pub subject: String,
    pub date: String,
    pub body: String,
}

fn triaged(r: &Row) -> rusqlite::Result<TriagedMail> {
    let rule = match r.get::<_, Option<String>>(8)? {
        Some(verdict) => Some(RuleResult { verdict, reason: r.get(9)?, important: r.get(10)? }),
        None => None,
    };
    let model = match r.get::<_, Option<String>>(11)? {
        Some(importance) => Some(ModelResult { importance, reason: r.get(12)?, action_needed: r.get(13)?, deadline: r.get(14)? }),
        None => None,
    };
    Ok(TriagedMail {
        message_id: r.get(0)?,
        folder_path: r.get(1)?,
        author: r.get(2)?,
        subject: r.get(3)?,
        date: r.get(4)?,
        snippet: r.get(5)?,
        read: r.get(6)?,
        flagged: r.get(7)?,
        rule,
        model,
        label: r.get(15)?,
    })
}

impl Store {
    /// Cached mail with `since <= date < until`, newest first.
    pub fn triaged_mail(&self, since: &str, until: &str) -> Result<Vec<TriagedMail>> {
        let conn = self.conn();
        let mut st = conn.prepare(
            "SELECT m.message_id, m.folder_path, m.author, m.subject, m.date, m.snippet, m.read, m.flagged,
                    t.rule_verdict, t.rule_reason, t.rule_important, t.importance, t.reason, t.action_needed, t.deadline, l.important
             FROM mail_messages m
             LEFT JOIN mail_triage t ON t.folder_path = m.folder_path AND t.message_id = m.message_id
             LEFT JOIN mail_labels l ON l.folder_path = m.folder_path AND l.message_id = m.message_id
             WHERE m.date >= ?1 AND m.date < ?2 ORDER BY m.date DESC",
        )?;
        let rows = st.query_map(params![since, until], triaged)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Tags of a cached message (read separately: only the rules need them).
    pub fn mail_tags(&self, folder_path: &str, message_id: &str) -> Result<Vec<String>> {
        let s: Option<String> = self
            .conn()
            .query_row("SELECT tags FROM mail_messages WHERE folder_path = ?1 AND message_id = ?2", params![folder_path, message_id], |r| r.get(0))
            .optional()?;
        Ok(s.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default())
    }

    pub fn set_mail_rule(&self, folder_path: &str, message_id: &str, r: &RuleResult) -> Result<()> {
        self.conn().execute(
            "INSERT INTO mail_triage (folder_path, message_id, rule_verdict, rule_reason, rule_important, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(folder_path, message_id) DO UPDATE SET rule_verdict = ?3, rule_reason = ?4, rule_important = ?5",
            params![folder_path, message_id, r.verdict, r.reason, r.important, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    /// `stamp` names the prompt the answer came from; another stamp asks again.
    pub fn set_mail_model(&self, folder_path: &str, message_id: &str, m: &ModelResult, stamp: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE mail_triage SET importance = ?3, reason = ?4, action_needed = ?5, deadline = ?6, model_stamp = ?7, updated_at = ?8
             WHERE folder_path = ?1 AND message_id = ?2",
            params![folder_path, message_id, m.importance, m.reason, m.action_needed, m.deadline, stamp, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    /// Messages the rules left open and the model has not judged with `stamp`,
    /// newest first. Messages whose body is not fetched yet wait for it.
    pub fn mail_to_classify(&self, since: &str, until: &str, stamp: &str) -> Result<Vec<PendingMail>> {
        let conn = self.conn();
        let mut st = conn.prepare(
            "SELECT m.message_id, m.folder_path, m.author, m.recipients, m.subject, m.date, coalesce(nullif(m.body, ''), m.snippet)
             FROM mail_messages m JOIN mail_triage t ON t.folder_path = m.folder_path AND t.message_id = m.message_id
             WHERE m.date >= ?1 AND m.date < ?2 AND m.body IS NOT NULL AND t.rule_verdict = '' AND t.model_stamp IS NOT ?3
             ORDER BY m.date DESC",
        )?;
        let rows = st
            .query_map(params![since, until, stamp], |r| {
                Ok(PendingMail { message_id: r.get(0)?, folder_path: r.get(1)?, author: r.get(2)?, recipients: r.get(3)?, subject: r.get(4)?, date: r.get(5)?, body: r.get(6)? })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// The user's verdict; None removes it.
    pub fn set_mail_label(&self, folder_path: &str, message_id: &str, important: Option<bool>) -> Result<()> {
        let conn = self.conn();
        match important {
            Some(v) => conn.execute(
                "INSERT INTO mail_labels (folder_path, message_id, important, labeled_at) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(folder_path, message_id) DO UPDATE SET important = ?3, labeled_at = ?4",
                params![folder_path, message_id, v, Utc::now().to_rfc3339()],
            )?,
            None => conn.execute("DELETE FROM mail_labels WHERE folder_path = ?1 AND message_id = ?2", params![folder_path, message_id])?,
        };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MailHeader;

    #[test]
    fn rules_model_and_labels_combine() {
        let t = tempfile::tempdir().unwrap();
        let s = Store::open_in_memory(t.path()).unwrap();
        for (id, date) in [("a", "2026-12-14T08:00:00Z"), ("b", "2026-12-15T08:00:00Z"), ("c", "2026-12-16T08:00:00Z"), ("later", "2026-12-21T00:00:00Z")] {
            s.upsert_mail_header(&MailHeader { message_id: id.into(), folder_path: "F".into(), subject: id.into(), date: date.into(), snippet: "snip".into(), ..Default::default() }).unwrap();
            s.set_mail_rule("F", id, &RuleResult { verdict: if id == "a" { "low" } else { "" }.into(), ..Default::default() }).unwrap();
        }
        let (from, to) = ("2026-12-14T00:00:00Z", "2026-12-21T00:00:00Z");
        assert!(s.mail_to_classify(from, to, "v1").unwrap().is_empty(), "bodies are not fetched yet");
        for id in ["a", "b"] {
            s.set_mail_body("F", id, "text").unwrap();
        }
        s.set_mail_body("F", "c", "").unwrap();
        let ids = |stamp: &str| s.mail_to_classify(from, to, stamp).unwrap().into_iter().map(|m| (m.message_id, m.body)).collect::<Vec<_>>();
        assert_eq!(ids("v1"), vec![("c".to_string(), "snip".to_string()), ("b".to_string(), "text".to_string())], "the rule verdict on a is final");

        let m = ModelResult { importance: "normal".into(), reason: "asks for a reply".into(), action_needed: true, deadline: Some("2026-12-18".into()) };
        s.set_mail_model("F", "b", &m, "v1").unwrap();
        assert_eq!(ids("v1").len(), 1);
        assert_eq!(ids("v2").len(), 2, "a new prompt asks again");

        s.set_mail_label("F", "b", Some(false)).unwrap();
        s.set_mail_label("F", "c", Some(true)).unwrap();
        s.set_mail_label("F", "c", None).unwrap();
        // A later rule pass keeps the model's answer.
        s.set_mail_rule("F", "b", &RuleResult::default()).unwrap();
        let rows = s.triaged_mail(from, to).unwrap();
        assert_eq!(rows.iter().map(|r| (r.message_id.as_str(), r.important(), r.label)).collect::<Vec<_>>(), vec![("c", None, None), ("b", Some(true), Some(false)), ("a", Some(false), None)]);
        assert_eq!(rows[1].model, Some(m));
    }
}
