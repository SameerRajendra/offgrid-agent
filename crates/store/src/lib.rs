//! Store: SQLite under `<data>/agent.db` (sessions, messages, runs, steps,
//! tool calls, organize journal, eval runs) and the artifact store.
//!
//! Calls are synchronous and short; the connection sits behind a mutex.

pub mod artifacts;
pub mod mail;
mod notes;
pub mod schema;
pub mod triage;

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use artifacts::{ArtifactSlice, ArtifactStore};
pub use triage::{ModelResult, PendingMail, RuleResult, TriagedMail};
pub use mail::{MailHeader, MailHit, MailQuery, MailRow, MailSyncState};

pub struct Store {
    conn: Mutex<Connection>,
    artifacts: ArtifactStore,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SandboxMountRow {
    pub path: String,
    pub mount_name: String,
    pub readonly: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionRow {
    pub id: String,
    pub title: String,
    pub profile: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub auto_approve_writes: bool,
    /// Filled by `list_sessions`.
    #[serde(default)]
    pub message_count: i64,
}

/// One agent step, as recorded in traces.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepRow {
    pub run_id: String,
    pub step: u32,
    pub session_id: String,
    pub ts: DateTime<Utc>,
    pub backend: String,
    pub model: String,
    pub profile: String,
    pub thinking: bool,
    pub prompt_tokens: u64,
    pub cached_tokens: Option<u64>,
    pub prefill_ms: f64,
    pub ttft_ms: f64,
    pub decode_tokens: u64,
    pub decode_ms: f64,
    pub timing_source: String,
    pub tool: Option<String>,
    pub tool_ms: u64,
    pub outcome: String,
}

/// Audit record for one tool call: what was asked, who decided, what happened.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallRow {
    pub run_id: String,
    pub call_id: String,
    pub session_id: String,
    pub step: u32,
    pub tool: String,
    pub args: Value,
    pub risk: Option<String>,
    /// auto | allow | deny | edit | refused | cancelled
    pub decision: String,
    pub ok: bool,
    pub summary: String,
    pub artifact: Option<String>,
    pub plan_id: Option<String>,
    pub duration_ms: u64,
    pub ts: DateTime<Utc>,
}

fn ts(s: String) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(&s).map(|d| d.with_timezone(&Utc)).unwrap_or_default()
}

impl Store {
    /// Opens (and migrates) `<data_dir>/agent.db`, with artifacts in `<data_dir>/artifacts`.
    pub fn open(data_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(data_dir).with_context(|| format!("creating {}", data_dir.display()))?;
        let db = data_dir.join("agent.db");
        let conn = Connection::open(&db).with_context(|| format!("opening {}", db.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        schema::migrate(&conn).with_context(|| format!("migrating {}", db.display()))?;
        Ok(Self { conn: Mutex::new(conn), artifacts: ArtifactStore::new(data_dir.join("artifacts"))? })
    }

    /// In-memory database with artifacts in `artifacts_dir` (tests).
    pub fn open_in_memory(artifacts_dir: &Path) -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        schema::migrate(&conn)?;
        Ok(Self { conn: Mutex::new(conn), artifacts: ArtifactStore::new(artifacts_dir)? })
    }

    pub fn artifacts(&self) -> &ArtifactStore {
        &self.artifacts
    }

    pub fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|p| p.into_inner())
    }

    // ------------------------------------------------------------ sessions

    pub fn create_session(&self, id: &str, profile: &str, auto_approve_writes: bool) -> Result<SessionRow> {
        let now = Utc::now();
        self.conn().execute(
            "INSERT INTO sessions (id, title, profile, created_at, updated_at, auto_approve_writes) VALUES (?1, '', ?2, ?3, ?3, ?4)
             ON CONFLICT(id) DO NOTHING",
            params![id, profile, now.to_rfc3339(), auto_approve_writes],
        )?;
        self.get_session(id)?.context("session vanished after insert")
    }

    pub fn get_session(&self, id: &str) -> Result<Option<SessionRow>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT s.id, s.title, s.profile, s.created_at, s.updated_at, s.auto_approve_writes,
                        (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id)
                 FROM sessions s WHERE s.id = ?1",
                [id],
                session_row,
            )
            .optional()?)
    }

    /// Most recently updated first.
    pub fn list_sessions(&self, limit: usize) -> Result<Vec<SessionRow>> {
        let conn = self.conn();
        let mut st = conn.prepare(
            "SELECT s.id, s.title, s.profile, s.created_at, s.updated_at, s.auto_approve_writes,
                    (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id)
             FROM sessions s ORDER BY s.updated_at DESC LIMIT ?1",
        )?;
        let rows = st.query_map([limit as i64], session_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn set_session_title(&self, id: &str, title: &str) -> Result<()> {
        self.conn().execute("UPDATE sessions SET title = ?2 WHERE id = ?1", params![id, title])?;
        Ok(())
    }

    pub fn set_session_profile(&self, id: &str, profile: &str) -> Result<()> {
        self.conn().execute("UPDATE sessions SET profile = ?2 WHERE id = ?1", params![id, profile])?;
        Ok(())
    }

    pub fn set_auto_approve_writes(&self, id: &str, on: bool) -> Result<()> {
        self.conn().execute("UPDATE sessions SET auto_approve_writes = ?2 WHERE id = ?1", params![id, on])?;
        Ok(())
    }

    /// Deletes the session and its messages (runs, steps and tool calls stay as the audit log).
    pub fn delete_session(&self, id: &str) -> Result<bool> {
        let gone = self.conn().execute("DELETE FROM sessions WHERE id = ?1", [id])? > 0;
        if gone {
            self.set_notes(id, "")?;
        }
        Ok(gone)
    }

    // ------------------------------------------------------------ allowed roots

    pub fn list_allowed_roots(&self) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut st = conn.prepare("SELECT path FROM allowed_roots ORDER BY added_at ASC, path ASC")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Saves an extra allowed folder. Returns `false` if it was already stored.
    pub fn add_allowed_root(&self, path: &str) -> Result<bool> {
        Ok(self
            .conn()
            .execute("INSERT OR IGNORE INTO allowed_roots (path, added_at) VALUES (?1, ?2)", params![path, Utc::now().to_rfc3339()])?
            > 0)
    }

    pub fn remove_allowed_root(&self, path: &str) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM sandbox_mounts WHERE path = ?1", [path])?;
        let n = tx.execute("DELETE FROM allowed_roots WHERE path = ?1", [path])?;
        tx.commit()?;
        Ok(n > 0)
    }

    // ------------------------------------------------------------ sandbox mounts

    pub fn list_sandbox_mounts(&self) -> Result<Vec<SandboxMountRow>> {
        let conn = self.conn();
        let mut st = conn.prepare("SELECT path, mount_name, readonly FROM sandbox_mounts ORDER BY mount_name ASC")?;
        let rows = st
            .query_map([], |r| Ok(SandboxMountRow { path: r.get(0)?, mount_name: r.get(1)?, readonly: r.get(2)? }))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn upsert_sandbox_mount(&self, path: &str, mount_name: &str, readonly: bool) -> Result<()> {
        self.conn().execute(
            "INSERT INTO sandbox_mounts (path, mount_name, readonly) VALUES (?1, ?2, ?3)
             ON CONFLICT(path) DO UPDATE SET readonly = excluded.readonly",
            params![path, mount_name, readonly],
        )?;
        Ok(())
    }

    pub fn remove_sandbox_mount(&self, path: &str) -> Result<bool> {
        Ok(self.conn().execute("DELETE FROM sandbox_mounts WHERE path = ?1", [path])? > 0)
    }

    // ------------------------------------------------------------ messages

    /// Stores `msg` at position `seq` (0-based) and bumps the session's updated_at.
    pub fn put_message(&self, session_id: &str, seq: usize, msg: &Value) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO messages (session_id, seq, json) VALUES (?1, ?2, ?3)
             ON CONFLICT(session_id, seq) DO UPDATE SET json = excluded.json",
            params![session_id, seq as i64, msg.to_string()],
        )?;
        conn.execute("UPDATE sessions SET updated_at = ?2 WHERE id = ?1", params![session_id, Utc::now().to_rfc3339()])?;
        Ok(())
    }

    /// Replaces the whole history (after compaction).
    pub fn replace_messages(&self, session_id: &str, msgs: &[Value]) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM messages WHERE session_id = ?1", [session_id])?;
        {
            let mut st = tx.prepare("INSERT INTO messages (session_id, seq, json) VALUES (?1, ?2, ?3)")?;
            for (i, m) in msgs.iter().enumerate() {
                st.execute(params![session_id, i as i64, m.to_string()])?;
            }
        }
        tx.execute("UPDATE sessions SET updated_at = ?2 WHERE id = ?1", params![session_id, Utc::now().to_rfc3339()])?;
        tx.commit()?;
        Ok(())
    }

    pub fn load_messages(&self, session_id: &str) -> Result<Vec<Value>> {
        let conn = self.conn();
        let mut st = conn.prepare("SELECT json FROM messages WHERE session_id = ?1 ORDER BY seq")?;
        let rows = st.query_map([session_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(serde_json::from_str(&r?)?);
        }
        Ok(out)
    }

    // ------------------------------------------------------------ runs, steps, tool calls

    pub fn start_run(&self, run_id: &str, session_id: &str, profile: &str, prompt: &str) -> Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO runs (id, session_id, profile, prompt, started_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![run_id, session_id, profile, prompt, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn finish_run(&self, run_id: &str, status: &str, steps: u32, total_tokens: u64, error: Option<&str>) -> Result<()> {
        self.conn().execute(
            "UPDATE runs SET finished_at = ?2, status = ?3, steps = ?4, total_tokens = ?5, error = ?6 WHERE id = ?1",
            params![run_id, Utc::now().to_rfc3339(), status, steps, total_tokens as i64, error],
        )?;
        Ok(())
    }

    pub fn insert_step(&self, s: &StepRow) -> Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO steps (run_id, step, session_id, ts, backend, model, profile, thinking, prompt_tokens, cached_tokens,
                prefill_ms, ttft_ms, decode_tokens, decode_ms, timing_source, tool, tool_ms, outcome)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
            params![
                s.run_id,
                s.step,
                s.session_id,
                s.ts.to_rfc3339(),
                s.backend,
                s.model,
                s.profile,
                s.thinking,
                s.prompt_tokens as i64,
                s.cached_tokens.map(|c| c as i64),
                s.prefill_ms,
                s.ttft_ms,
                s.decode_tokens as i64,
                s.decode_ms,
                s.timing_source,
                s.tool,
                s.tool_ms as i64,
                s.outcome
            ],
        )?;
        Ok(())
    }

    pub fn steps_for_run(&self, run_id: &str) -> Result<Vec<StepRow>> {
        let conn = self.conn();
        let mut st = conn.prepare(
            "SELECT run_id, step, session_id, ts, backend, model, profile, thinking, prompt_tokens, cached_tokens, prefill_ms, ttft_ms,
                    decode_tokens, decode_ms, timing_source, tool, tool_ms, outcome
             FROM steps WHERE run_id = ?1 ORDER BY step",
        )?;
        let rows = st
            .query_map([run_id], |r| {
                Ok(StepRow {
                    run_id: r.get(0)?,
                    step: r.get(1)?,
                    session_id: r.get(2)?,
                    ts: ts(r.get(3)?),
                    backend: r.get(4)?,
                    model: r.get(5)?,
                    profile: r.get(6)?,
                    thinking: r.get(7)?,
                    prompt_tokens: r.get::<_, i64>(8)? as u64,
                    cached_tokens: r.get::<_, Option<i64>>(9)?.map(|c| c as u64),
                    prefill_ms: r.get(10)?,
                    ttft_ms: r.get(11)?,
                    decode_tokens: r.get::<_, i64>(12)? as u64,
                    decode_ms: r.get(13)?,
                    timing_source: r.get(14)?,
                    tool: r.get(15)?,
                    tool_ms: r.get::<_, i64>(16)? as u64,
                    outcome: r.get(17)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn insert_tool_call(&self, c: &ToolCallRow) -> Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO tool_calls (run_id, call_id, session_id, step, tool, args, risk, decision, ok, summary, artifact, plan_id, duration_ms, ts)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                c.run_id,
                c.call_id,
                c.session_id,
                c.step,
                c.tool,
                c.args.to_string(),
                c.risk,
                c.decision,
                c.ok,
                c.summary,
                c.artifact,
                c.plan_id,
                c.duration_ms as i64,
                c.ts.to_rfc3339()
            ],
        )?;
        Ok(())
    }

    pub fn tool_calls_for_run(&self, run_id: &str) -> Result<Vec<ToolCallRow>> {
        self.query_tool_calls("SELECT run_id, call_id, session_id, step, tool, args, risk, decision, ok, summary, artifact, plan_id, duration_ms, ts FROM tool_calls WHERE run_id = ?1 ORDER BY ts", run_id)
    }

    pub fn tool_calls_for_session(&self, session_id: &str) -> Result<Vec<ToolCallRow>> {
        self.query_tool_calls("SELECT run_id, call_id, session_id, step, tool, args, risk, decision, ok, summary, artifact, plan_id, duration_ms, ts FROM tool_calls WHERE session_id = ?1 ORDER BY ts", session_id)
    }

    fn query_tool_calls(&self, sql: &str, key: &str) -> Result<Vec<ToolCallRow>> {
        let conn = self.conn();
        let mut st = conn.prepare(sql)?;
        let rows = st
            .query_map([key], |r| {
                Ok(ToolCallRow {
                    run_id: r.get(0)?,
                    call_id: r.get(1)?,
                    session_id: r.get(2)?,
                    step: r.get(3)?,
                    tool: r.get(4)?,
                    args: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or(Value::Null),
                    risk: r.get(6)?,
                    decision: r.get(7)?,
                    ok: r.get(8)?,
                    summary: r.get(9)?,
                    artifact: r.get(10)?,
                    plan_id: r.get(11)?,
                    duration_ms: r.get::<_, i64>(12)? as u64,
                    ts: ts(r.get(13)?),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

/// A batch of file changes that can be undone as one: an organize plan or a file edit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanRow {
    pub id: String,
    /// "organize" or "edit"
    pub kind: String,
    pub session_id: Option<String>,
    pub run_id: Option<String>,
    pub call_id: Option<String>,
    pub summary: String,
    /// pending | applied | rolled_back | undone
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub undone_at: Option<DateTime<Utc>>,
}

/// One step of a plan, written before it is carried out.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JournalEntry {
    pub seq: u32,
    /// write | mkdir | move | copy
    pub op: String,
    pub src: Option<String>,
    pub dst: String,
    /// Artifact with the previous content (write), when there was one.
    pub backup: Option<String>,
    /// Artifact with the content written (write), to detect later changes.
    pub after: Option<String>,
    pub done: bool,
}

impl Store {
    pub fn create_plan(&self, kind: &str, session_id: &str, run_id: &str, call_id: &str, summary: &str) -> Result<String> {
        let id = format!("p_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let opt = |s: &str| (!s.is_empty()).then(|| s.to_string());
        self.conn().execute(
            "INSERT INTO plans (id, kind, session_id, run_id, call_id, summary, status, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7)",
            params![id, kind, opt(session_id), opt(run_id), opt(call_id), summary, Utc::now().to_rfc3339()],
        )?;
        Ok(id)
    }

    pub fn add_journal(&self, plan_id: &str, e: &JournalEntry) -> Result<()> {
        self.conn().execute(
            "INSERT INTO journal (plan_id, seq, op, src, dst, backup, after, done) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![plan_id, e.seq, e.op, e.src, e.dst, e.backup, e.after, e.done],
        )?;
        Ok(())
    }

    pub fn mark_journal_done(&self, plan_id: &str, seq: u32, after: Option<&str>) -> Result<()> {
        self.conn().execute("UPDATE journal SET done = 1, after = COALESCE(?3, after) WHERE plan_id = ?1 AND seq = ?2", params![plan_id, seq, after])?;
        Ok(())
    }

    pub fn set_plan_status(&self, plan_id: &str, status: &str) -> Result<()> {
        let undone = (status == "undone").then(|| Utc::now().to_rfc3339());
        self.conn().execute("UPDATE plans SET status = ?2, undone_at = COALESCE(?3, undone_at) WHERE id = ?1", params![plan_id, status, undone])?;
        Ok(())
    }

    pub fn get_plan(&self, plan_id: &str) -> Result<Option<PlanRow>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT id, kind, session_id, run_id, call_id, summary, status, created_at, undone_at FROM plans WHERE id = ?1",
                [plan_id],
                plan_row,
            )
            .optional()?)
    }

    /// Plans of a session, newest first.
    pub fn plans_for_session(&self, session_id: &str) -> Result<Vec<PlanRow>> {
        let conn = self.conn();
        let mut st = conn.prepare(
            "SELECT id, kind, session_id, run_id, call_id, summary, status, created_at, undone_at FROM plans WHERE session_id = ?1 ORDER BY created_at DESC",
        )?;
        let rows = st.query_map([session_id], plan_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn journal(&self, plan_id: &str) -> Result<Vec<JournalEntry>> {
        let conn = self.conn();
        let mut st = conn.prepare("SELECT seq, op, src, dst, backup, after, done FROM journal WHERE plan_id = ?1 ORDER BY seq")?;
        let rows = st
            .query_map([plan_id], |r| {
                Ok(JournalEntry { seq: r.get(0)?, op: r.get(1)?, src: r.get(2)?, dst: r.get(3)?, backup: r.get(4)?, after: r.get(5)?, done: r.get(6)? })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

/// One task attempt of an eval run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalResultRow {
    pub eval_run_id: String,
    pub task_id: String,
    pub attempt: u32,
    pub category: String,
    pub passed: bool,
    pub status: String,
    pub steps: u32,
    pub tokens: u64,
    pub wall_ms: u64,
    pub agent_run_id: Option<String>,
    pub failures: Vec<String>,
}

impl Store {
    pub fn start_eval_run(&self, id: &str, backend: &str, model: &str, profile: &str, git_rev: Option<&str>) -> Result<()> {
        self.conn().execute(
            "INSERT INTO eval_runs (id, started_at, backend, model, profile, git_rev) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, Utc::now().to_rfc3339(), backend, model, profile, git_rev],
        )?;
        Ok(())
    }

    pub fn insert_eval_result(&self, r: &EvalResultRow) -> Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO eval_results (eval_run_id, task_id, attempt, category, passed, status, steps, tokens, wall_ms, agent_run_id, failures)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                r.eval_run_id,
                r.task_id,
                r.attempt,
                r.category,
                r.passed,
                r.status,
                r.steps,
                r.tokens as i64,
                r.wall_ms as i64,
                r.agent_run_id,
                serde_json::to_string(&r.failures)?
            ],
        )?;
        Ok(())
    }

    pub fn finish_eval_run(&self, id: &str, tasks: u32, passed: u32, report: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE eval_runs SET finished_at = ?2, tasks = ?3, passed = ?4, report = ?5 WHERE id = ?1",
            params![id, Utc::now().to_rfc3339(), tasks, passed, report],
        )?;
        Ok(())
    }

    pub fn eval_results(&self, eval_run_id: &str) -> Result<Vec<EvalResultRow>> {
        let conn = self.conn();
        let mut st = conn.prepare(
            "SELECT eval_run_id, task_id, attempt, category, passed, status, steps, tokens, wall_ms, agent_run_id, failures
             FROM eval_results WHERE eval_run_id = ?1 ORDER BY task_id, attempt",
        )?;
        let rows = st
            .query_map([eval_run_id], |r| {
                Ok(EvalResultRow {
                    eval_run_id: r.get(0)?,
                    task_id: r.get(1)?,
                    attempt: r.get(2)?,
                    category: r.get(3)?,
                    passed: r.get(4)?,
                    status: r.get(5)?,
                    steps: r.get(6)?,
                    tokens: r.get::<_, i64>(7)? as u64,
                    wall_ms: r.get::<_, i64>(8)? as u64,
                    agent_run_id: r.get(9)?,
                    failures: serde_json::from_str(&r.get::<_, String>(10)?).unwrap_or_default(),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

fn plan_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PlanRow> {
    Ok(PlanRow {
        id: r.get(0)?,
        kind: r.get(1)?,
        session_id: r.get(2)?,
        run_id: r.get(3)?,
        call_id: r.get(4)?,
        summary: r.get(5)?,
        status: r.get(6)?,
        created_at: ts(r.get(7)?),
        undone_at: r.get::<_, Option<String>>(8)?.map(ts),
    })
}

fn session_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        id: r.get(0)?,
        title: r.get(1)?,
        profile: r.get(2)?,
        created_at: ts(r.get(3)?),
        updated_at: ts(r.get(4)?),
        auto_approve_writes: r.get(5)?,
        message_count: r.get(6)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn store() -> (tempfile::TempDir, Store) {
        let tmp = tempfile::tempdir().unwrap();
        let s = Store::open(tmp.path()).unwrap();
        (tmp, s)
    }

    #[test]
    fn migrates_once_and_reopens() {
        let tmp = tempfile::tempdir().unwrap();
        drop(Store::open(tmp.path()).unwrap());
        let s = Store::open(tmp.path()).unwrap();
        let v: i64 = s.conn().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v as usize, schema::version());
    }

    #[test]
    fn sessions_and_messages_round_trip() {
        let (_t, s) = store();
        s.create_session("s_1", "fast", false).unwrap();
        s.create_session("s_2", "think", true).unwrap();
        s.put_message("s_1", 0, &json!({"role":"user","content":"hi"})).unwrap();
        s.put_message("s_1", 1, &json!({"role":"assistant","content":"hello"})).unwrap();
        s.set_session_title("s_1", "hi").unwrap();
        let list = s.list_sessions(10).unwrap();
        assert_eq!(list[0].id, "s_1", "most recently updated first");
        assert_eq!(list[0].message_count, 2);
        assert!(list[1].auto_approve_writes);
        assert_eq!(s.load_messages("s_1").unwrap()[1]["content"], "hello");
        s.replace_messages("s_1", &[json!({"role":"user","content":"summary"})]).unwrap();
        assert_eq!(s.load_messages("s_1").unwrap().len(), 1);
        assert!(s.delete_session("s_1").unwrap());
        assert!(s.load_messages("s_1").unwrap().is_empty(), "messages cascade");
        assert!(s.get_session("s_1").unwrap().is_none());
    }

    #[test]
    fn runs_steps_and_tool_calls() {
        let (_t, s) = store();
        s.start_run("r_1", "s_1", "fast", "list files").unwrap();
        let step = StepRow {
            run_id: "r_1".into(),
            step: 1,
            session_id: "s_1".into(),
            ts: Utc::now(),
            backend: "mock".into(),
            model: "m".into(),
            profile: "fast".into(),
            thinking: false,
            prompt_tokens: 100,
            cached_tokens: None,
            prefill_ms: 12.5,
            ttft_ms: 20.0,
            decode_tokens: 10,
            decode_ms: 300.0,
            timing_source: "wall".into(),
            tool: Some("fs_list".into()),
            tool_ms: 4,
            outcome: "tool_calls".into(),
        };
        s.insert_step(&step).unwrap();
        s.insert_tool_call(&ToolCallRow {
            run_id: "r_1".into(),
            call_id: "c1".into(),
            session_id: "s_1".into(),
            step: 1,
            tool: "fs_list".into(),
            args: json!({"path":"."}),
            risk: Some("read".into()),
            decision: "auto".into(),
            ok: true,
            summary: "3 entries".into(),
            artifact: None,
            plan_id: None,
            duration_ms: 4,
            ts: Utc::now(),
        })
        .unwrap();
        s.finish_run("r_1", "done", 1, 110, None).unwrap();
        assert_eq!(s.steps_for_run("r_1").unwrap()[0].prefill_ms, 12.5);
        let calls = s.tool_calls_for_run("r_1").unwrap();
        assert_eq!(calls[0].args["path"], ".");
        assert_eq!(calls[0].decision, "auto");
        let status: String = s.conn().query_row("SELECT status FROM runs WHERE id='r_1'", [], |r| r.get(0)).unwrap();
        assert_eq!(status, "done");
    }

    #[test]
    fn plans_and_journal() {
        let (_t, s) = store();
        let p = s.create_plan("organize", "s_1", "r_1", "c1", "2 moves").unwrap();
        for (i, op) in ["mkdir", "move"].iter().enumerate() {
            s.add_journal(&p, &JournalEntry { seq: i as u32, op: op.to_string(), src: None, dst: format!("d{i}"), backup: None, after: None, done: false }).unwrap();
        }
        s.mark_journal_done(&p, 0, None).unwrap();
        s.set_plan_status(&p, "applied").unwrap();
        let j = s.journal(&p).unwrap();
        assert_eq!((j[0].done, j[1].done), (true, false));
        assert_eq!(s.get_plan(&p).unwrap().unwrap().status, "applied");
        s.set_plan_status(&p, "undone").unwrap();
        assert!(s.get_plan(&p).unwrap().unwrap().undone_at.is_some());
        assert_eq!(s.plans_for_session("s_1").unwrap().len(), 1);
    }

    #[test]
    fn allowed_roots_crud() {
        let (_t, s) = store();
        assert!(s.list_allowed_roots().unwrap().is_empty());
        assert!(s.add_allowed_root(r"D:\Docs").unwrap());
        assert!(!s.add_allowed_root(r"D:\Docs").unwrap());
        assert!(s.add_allowed_root(r"D:\Projects").unwrap());
        assert_eq!(s.list_allowed_roots().unwrap(), vec![r"D:\Docs", r"D:\Projects"]);
        assert!(s.remove_allowed_root(r"D:\Docs").unwrap());
        assert!(!s.remove_allowed_root(r"D:\Docs").unwrap());
        assert_eq!(s.list_allowed_roots().unwrap(), vec![r"D:\Projects"]);
    }
}
