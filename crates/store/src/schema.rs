//! Schema migrations, applied in order and tracked by `PRAGMA user_version`.

use rusqlite::Connection;

const MIGRATIONS: &[&str] = &[
    // v1: sessions, messages, runs, steps, tool calls, organize journal, evals.
    r#"
    CREATE TABLE sessions (
        id                  TEXT PRIMARY KEY,
        title               TEXT NOT NULL DEFAULT '',
        profile             TEXT NOT NULL,
        created_at          TEXT NOT NULL,
        updated_at          TEXT NOT NULL,
        auto_approve_writes INTEGER NOT NULL DEFAULT 0
    );
    CREATE TABLE messages (
        session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
        seq        INTEGER NOT NULL,
        json       TEXT NOT NULL,
        PRIMARY KEY (session_id, seq)
    );
    CREATE TABLE runs (
        id           TEXT PRIMARY KEY,
        session_id   TEXT NOT NULL,
        profile      TEXT NOT NULL,
        prompt       TEXT NOT NULL,
        started_at   TEXT NOT NULL,
        finished_at  TEXT,
        status       TEXT,
        steps        INTEGER,
        total_tokens INTEGER,
        error        TEXT
    );
    CREATE INDEX runs_session ON runs(session_id);
    CREATE TABLE steps (
        run_id        TEXT NOT NULL,
        step          INTEGER NOT NULL,
        session_id    TEXT NOT NULL,
        ts            TEXT NOT NULL,
        backend       TEXT NOT NULL,
        model         TEXT NOT NULL,
        profile       TEXT NOT NULL,
        thinking      INTEGER NOT NULL,
        prompt_tokens INTEGER NOT NULL,
        cached_tokens INTEGER,
        prefill_ms    REAL NOT NULL,
        ttft_ms       REAL NOT NULL,
        decode_tokens INTEGER NOT NULL,
        decode_ms     REAL NOT NULL,
        timing_source TEXT NOT NULL,
        tool          TEXT,
        tool_ms       INTEGER NOT NULL,
        outcome       TEXT NOT NULL,
        PRIMARY KEY (run_id, step)
    );
    CREATE TABLE tool_calls (
        run_id      TEXT NOT NULL,
        call_id     TEXT NOT NULL,
        session_id  TEXT NOT NULL,
        step        INTEGER NOT NULL,
        tool        TEXT NOT NULL,
        args        TEXT NOT NULL,
        risk        TEXT,
        decision    TEXT NOT NULL,
        ok          INTEGER NOT NULL,
        summary     TEXT NOT NULL,
        artifact    TEXT,
        plan_id     TEXT,
        duration_ms INTEGER NOT NULL,
        ts          TEXT NOT NULL,
        PRIMARY KEY (run_id, call_id)
    );
    CREATE TABLE plans (
        id         TEXT PRIMARY KEY,
        kind       TEXT NOT NULL,
        session_id TEXT,
        run_id     TEXT,
        call_id    TEXT,
        summary    TEXT NOT NULL,
        status     TEXT NOT NULL,
        created_at TEXT NOT NULL,
        undone_at  TEXT
    );
    CREATE TABLE journal (
        plan_id TEXT NOT NULL REFERENCES plans(id) ON DELETE CASCADE,
        seq     INTEGER NOT NULL,
        op      TEXT NOT NULL,
        src     TEXT,
        dst     TEXT NOT NULL,
        backup  TEXT,
        done    INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (plan_id, seq)
    );
    CREATE TABLE eval_runs (
        id          TEXT PRIMARY KEY,
        started_at  TEXT NOT NULL,
        finished_at TEXT,
        backend     TEXT NOT NULL,
        model       TEXT NOT NULL,
        profile     TEXT NOT NULL,
        git_rev     TEXT,
        tasks       INTEGER NOT NULL DEFAULT 0,
        passed      INTEGER NOT NULL DEFAULT 0,
        report      TEXT
    );
    CREATE TABLE eval_results (
        eval_run_id  TEXT NOT NULL REFERENCES eval_runs(id) ON DELETE CASCADE,
        task_id      TEXT NOT NULL,
        attempt      INTEGER NOT NULL,
        category     TEXT NOT NULL,
        passed       INTEGER NOT NULL,
        status       TEXT NOT NULL,
        steps        INTEGER NOT NULL,
        tokens       INTEGER NOT NULL,
        wall_ms      INTEGER NOT NULL,
        agent_run_id TEXT,
        failures     TEXT NOT NULL,
        PRIMARY KEY (eval_run_id, task_id, attempt)
    );
    "#,
    // v2: undo checks that a written file still holds what the agent wrote.
    r#"
    ALTER TABLE journal ADD COLUMN after TEXT;
    CREATE INDEX plans_session ON plans(session_id);
    "#,
    // v3: extra allowed folders added at runtime (merged with agent.toml's extra_roots).
    r#"
    CREATE TABLE allowed_roots (
        path     TEXT PRIMARY KEY,
        added_at TEXT NOT NULL
    );
    "#,
    // v4: selected extra allowed folders mounted into the WSL sandbox under /mounts/<name>.
    r#"
    CREATE TABLE sandbox_mounts (
        path       TEXT PRIMARY KEY,
        mount_name TEXT NOT NULL UNIQUE,
        readonly   INTEGER NOT NULL DEFAULT 1
    );
    "#,
    // v5: local mail cache synced from Thunderbird, with a full-text index.
    r#"
    CREATE TABLE mail_messages (
        id          INTEGER PRIMARY KEY,
        message_id  TEXT NOT NULL,
        folder_path TEXT NOT NULL,
        account     TEXT NOT NULL,
        author      TEXT NOT NULL,
        recipients  TEXT NOT NULL,
        cc          TEXT NOT NULL DEFAULT '',
        subject     TEXT NOT NULL,
        date        TEXT NOT NULL,
        snippet     TEXT NOT NULL DEFAULT '',
        body        TEXT,
        tags        TEXT NOT NULL DEFAULT '[]',
        read        INTEGER NOT NULL DEFAULT 0,
        flagged     INTEGER NOT NULL DEFAULT 0,
        thread_id   TEXT,
        synced_at   TEXT NOT NULL,
        UNIQUE (folder_path, message_id)
    );
    CREATE INDEX mail_messages_date ON mail_messages(date);
    CREATE VIRTUAL TABLE mail_fts USING fts5(
        subject, author, body, content='mail_messages', content_rowid='id', tokenize='unicode61 remove_diacritics 2'
    );
    CREATE TRIGGER mail_ai AFTER INSERT ON mail_messages BEGIN
        INSERT INTO mail_fts(rowid, subject, author, body) VALUES (new.id, new.subject, new.author, coalesce(new.body, new.snippet));
    END;
    CREATE TRIGGER mail_ad AFTER DELETE ON mail_messages BEGIN
        INSERT INTO mail_fts(mail_fts, rowid, subject, author, body) VALUES ('delete', old.id, old.subject, old.author, coalesce(old.body, old.snippet));
    END;
    CREATE TRIGGER mail_au AFTER UPDATE OF subject, author, body, snippet ON mail_messages BEGIN
        INSERT INTO mail_fts(mail_fts, rowid, subject, author, body) VALUES ('delete', old.id, old.subject, old.author, coalesce(old.body, old.snippet));
        INSERT INTO mail_fts(rowid, subject, author, body) VALUES (new.id, new.subject, new.author, coalesce(new.body, new.snippet));
    END;
    CREATE TABLE mail_sync_state (
        folder_path TEXT PRIMARY KEY,
        account     TEXT NOT NULL,
        name        TEXT NOT NULL,
        last_sync   TEXT,
        last_error  TEXT,
        messages    INTEGER NOT NULL DEFAULT 0
    );
    "#,
    // v6: mail triage (rules, then the model) and the user's own labels.
    r#"
    CREATE TABLE mail_triage (
        folder_path    TEXT NOT NULL,
        message_id     TEXT NOT NULL,
        rule_verdict   TEXT NOT NULL,
        rule_reason    TEXT NOT NULL DEFAULT '',
        rule_important INTEGER NOT NULL DEFAULT 0,
        importance     TEXT,
        reason         TEXT NOT NULL DEFAULT '',
        action_needed  INTEGER NOT NULL DEFAULT 0,
        deadline       TEXT,
        model_stamp    TEXT,
        updated_at     TEXT NOT NULL,
        PRIMARY KEY (folder_path, message_id)
    );
    CREATE TABLE mail_labels (
        folder_path TEXT NOT NULL,
        message_id  TEXT NOT NULL,
        important   INTEGER NOT NULL,
        labeled_at  TEXT NOT NULL,
        PRIMARY KEY (folder_path, message_id)
    );
    "#,
];

pub fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
    let current: usize = conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? as usize;
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(current) {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(sql)?;
        tx.execute_batch(&format!("PRAGMA user_version = {}", i + 1))?;
        tx.commit()?;
    }
    Ok(())
}

pub fn version() -> usize {
    MIGRATIONS.len()
}
