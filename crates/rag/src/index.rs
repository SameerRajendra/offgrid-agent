//! The index: documents, their passages, a full-text index and one vector per
//! distinct passage, in `<data>/rag.db`. It is apart from `agent.db`, so it can
//! be deleted and rebuilt, and indexing never holds up a chat.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

use crate::chunk::Passage;

const SCHEMA: &str = "
CREATE TABLE docs (
    id         INTEGER PRIMARY KEY,
    source     TEXT NOT NULL,
    key        TEXT NOT NULL,
    title      TEXT NOT NULL,
    stamp      TEXT NOT NULL,
    date       TEXT NOT NULL DEFAULT '',
    status     TEXT NOT NULL DEFAULT '',
    cut        INTEGER NOT NULL DEFAULT 0,
    indexed_at TEXT NOT NULL,
    UNIQUE (source, key)
);
CREATE TABLE chunks (
    id     INTEGER PRIMARY KEY,
    doc_id INTEGER NOT NULL REFERENCES docs(id),
    line   INTEGER NOT NULL,
    title  TEXT NOT NULL,
    text   TEXT NOT NULL,
    hash   BLOB NOT NULL
);
CREATE INDEX chunks_doc ON chunks(doc_id);
CREATE INDEX chunks_hash ON chunks(hash);
CREATE TABLE vecs (
    id   INTEGER PRIMARY KEY,
    hash BLOB NOT NULL UNIQUE,
    v    BLOB NOT NULL
);
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE VIRTUAL TABLE chunks_fts USING fts5(
    title, text, content='chunks', content_rowid='id', tokenize='porter unicode61 remove_diacritics 2'
);
CREATE TRIGGER chunks_ai AFTER INSERT ON chunks BEGIN
    INSERT INTO chunks_fts(rowid, title, text) VALUES (new.id, new.title, new.text);
END;
CREATE TRIGGER chunks_ad AFTER DELETE ON chunks BEGIN
    INSERT INTO chunks_fts(chunks_fts, rowid, title, text) VALUES ('delete', old.id, old.title, old.text);
END;
PRAGMA user_version = 1;
";

/// Rank constant of reciprocal rank fusion (the usual 60).
const RRF_K: f32 = 60.0;
/// Candidates taken from each of the two rankings.
const POOL: usize = 60;
/// Passages of one document in a result, unless too few other documents match.
const PER_DOC: usize = 2;
/// Passages this alike are versions of the same text: one is shown, the rest counted.
const SAME_TEXT: f32 = 0.96;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    File,
    Calendar,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::File => "file",
            Source::Calendar => "calendar",
        }
    }
}

/// A document to put in the index.
#[derive(Debug, Clone)]
pub struct Doc {
    pub source: Source,
    /// Full path, or calendar and event id.
    pub key: String,
    pub title: String,
    /// Changes when the content does (size and time, or a hash).
    pub stamp: String,
    /// Modified date, or when the event is.
    pub date: String,
    pub passages: Vec<Passage>,
    /// The document was longer than the per-document limit.
    pub cut: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub source: String,
    pub key: String,
    pub title: String,
    pub date: String,
    /// First line of the passage in the document's text, as fs_read counts them.
    pub line: i64,
    pub text: String,
    /// Similarity of meaning, when the passage has a vector.
    pub cosine: Option<f32>,
    /// How well it answers the question, when the reranker read it.
    pub relevance: Option<f32>,
    /// Probably about something else (docs/rag.md).
    pub weak: bool,
    /// Matched by words too.
    pub keyword: bool,
    /// Other documents with nearly the same passage.
    pub copies: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stats {
    pub files: i64,
    pub events: i64,
    pub chunks: i64,
    pub pending: i64,
    pub failed: i64,
    pub cut: i64,
}

#[derive(Debug, Clone, Default)]
pub struct SearchOpts<'a> {
    pub source: Option<Source>,
    /// Only documents whose path contains this (any case).
    pub folder: Option<&'a str>,
    /// First and last date (YYYY-MM-DD): of the event, or when the file was modified.
    pub after: Option<&'a str>,
    pub before: Option<&'a str>,
    pub limit: usize,
}

pub struct RagIndex {
    conn: Mutex<Connection>,
}

/// A passage found by a search, before the best are picked.
#[derive(Debug, Clone)]
pub struct Row {
    doc: i64,
    pub hit: Hit,
    hash: Vec<u8>,
    score: f32,
}

impl RagIndex {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
        }
        Self::init(Connection::open(path).with_context(|| format!("opening {}", path.display()))?)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.busy_timeout(std::time::Duration::from_secs(20))?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if v == 0 {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(SCHEMA)?;
            tx.commit()?;
        }
        Ok(Self { conn: Mutex::new(conn) })
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Stamp of every indexed document of a source, by key.
    pub fn stamps(&self, source: Source) -> Result<HashMap<String, String>> {
        let c = self.conn();
        let mut st = c.prepare("SELECT key, stamp FROM docs WHERE source = ?1")?;
        let rows = st.query_map([source.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Marks a document as being read. If reading it takes the process down, the
    /// mark stays, and [`RagIndex::fail_interrupted`] keeps it from being tried again.
    pub fn begin(&self, source: Source, key: &str, title: &str, stamp: &str) -> Result<()> {
        self.record(source, key, title, stamp, "reading")
    }

    /// Records a document that cannot be read; it is tried again when it changes.
    pub fn fail(&self, source: Source, key: &str, title: &str, stamp: &str, why: &str) -> Result<()> {
        self.record(source, key, title, stamp, &format!("failed: {why}"))
    }

    fn record(&self, source: Source, key: &str, title: &str, stamp: &str, status: &str) -> Result<()> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        delete_chunks(&tx, source, key)?;
        tx.execute(
            "INSERT INTO docs (source, key, title, stamp, status, indexed_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(source, key) DO UPDATE SET title = excluded.title, stamp = excluded.stamp, status = excluded.status, cut = 0, indexed_at = excluded.indexed_at",
            params![source.as_str(), key, title, stamp, status, now()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Documents still marked as being read by an earlier run that died. Call it
    /// only while holding the indexing lock.
    pub fn fail_interrupted(&self) -> Result<usize> {
        Ok(self.conn().execute("UPDATE docs SET status = 'failed: the indexer stopped while reading it' WHERE status = 'reading'", [])?)
    }

    /// Adds a document, or replaces its earlier version.
    pub fn put(&self, d: &Doc) -> Result<()> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        delete_chunks(&tx, d.source, &d.key)?;
        let id: i64 = tx.query_row(
            "INSERT INTO docs (source, key, title, stamp, date, status, cut, indexed_at) VALUES (?1, ?2, ?3, ?4, ?5, '', ?6, ?7)
             ON CONFLICT(source, key) DO UPDATE SET title = excluded.title, stamp = excluded.stamp, date = excluded.date, status = '', cut = excluded.cut, indexed_at = excluded.indexed_at
             RETURNING id",
            params![d.source.as_str(), d.key, d.title, d.stamp, d.date, d.cut, now()],
            |r| r.get(0),
        )?;
        {
            let mut st = tx.prepare_cached("INSERT INTO chunks (doc_id, line, title, text, hash) VALUES (?1, ?2, ?3, ?4, ?5)")?;
            for p in &d.passages {
                st.execute(params![id, p.line as i64, d.title, p.text, passage_hash(&d.title, &p.text)])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Removes documents of a source by key.
    pub fn remove(&self, source: Source, keys: &[String]) -> Result<usize> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        let mut n = 0;
        for k in keys {
            delete_chunks(&tx, source, k)?;
            n += tx.execute("DELETE FROM docs WHERE source = ?1 AND key = ?2", params![source.as_str(), k])?;
        }
        tx.commit()?;
        Ok(n)
    }

    /// Drops vectors no passage uses any more.
    pub fn drop_unused_vectors(&self) -> Result<usize> {
        Ok(self.conn().execute("DELETE FROM vecs WHERE hash NOT IN (SELECT hash FROM chunks)", [])?)
    }

    /// Vectors of another embedding model are useless with this one: drops them if the model changed.
    pub fn use_model(&self, model: &str) -> Result<()> {
        let mut c = self.conn();
        let have: Option<String> = c.query_row("SELECT value FROM meta WHERE key = 'model'", [], |r| r.get(0)).optional()?;
        if have.as_deref() != Some(model) {
            let tx = c.transaction()?;
            tx.execute("DELETE FROM vecs", [])?;
            tx.execute("INSERT INTO meta (key, value) VALUES ('model', ?1) ON CONFLICT(key) DO UPDATE SET value = excluded.value", [model])?;
            tx.commit()?;
        }
        Ok(())
    }

    /// Passages without a vector yet, newest documents first: (hash, title, text).
    pub fn without_vectors(&self, limit: usize) -> Result<Vec<(Vec<u8>, String, String)>> {
        let c = self.conn();
        let mut st = c.prepare_cached(
            "SELECT c.hash, c.title, c.text FROM chunks c WHERE NOT EXISTS (SELECT 1 FROM vecs v WHERE v.hash = c.hash) GROUP BY c.hash ORDER BY c.doc_id DESC LIMIT ?1",
        )?;
        let rows = st.query_map([limit as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn put_vectors(&self, vecs: &[(Vec<u8>, Vec<f32>)]) -> Result<()> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        {
            let mut st = tx.prepare_cached("INSERT OR REPLACE INTO vecs (hash, v) VALUES (?1, ?2)")?;
            for (h, v) in vecs {
                st.execute(params![h, quantize(v)])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn stats(&self) -> Result<Stats> {
        let c = self.conn();
        let n = |sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0));
        Ok(Stats {
            files: n("SELECT COUNT(*) FROM docs WHERE source = 'file' AND status = ''")?,
            events: n("SELECT COUNT(*) FROM docs WHERE source = 'calendar' AND status = ''")?,
            chunks: n("SELECT COUNT(*) FROM chunks")?,
            pending: n("SELECT COUNT(DISTINCT hash) FROM chunks WHERE hash NOT IN (SELECT hash FROM vecs)")?,
            failed: n("SELECT COUNT(*) FROM docs WHERE status <> ''")?,
            cut: n("SELECT COUNT(*) FROM docs WHERE cut = 1")?,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.conn().query_row("SELECT NOT EXISTS (SELECT 1 FROM chunks)", [], |r| r.get(0)).unwrap_or(true)
    }

    /// Documents that could not be read: (key, why).
    pub fn failures(&self) -> Result<Vec<(String, String)>> {
        let c = self.conn();
        let mut st = c.prepare("SELECT key, status FROM docs WHERE status <> '' ORDER BY status, key")?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Best passages by words and, with `vector`, by meaning, merged by rank.
    pub fn search(&self, text: &str, vector: Option<&[f32]>, o: &SearchOpts) -> Result<Vec<Hit>> {
        Ok(pick(self.candidates(text, vector, o)?, o.limit))
    }

    /// Everything a search found, best first, with versions of one text as one.
    /// `o.limit` is not applied; see [`pick`].
    pub fn candidates(&self, text: &str, vector: Option<&[f32]>, o: &SearchOpts) -> Result<Vec<Row>> {
        let c = self.conn();
        let source = o.source.map(Source::as_str);
        let folder = o.folder.map(|f| f.trim().replace('/', "\\").to_lowercase()).filter(|f| !f.is_empty());
        let mut rows: HashMap<i64, Row> = HashMap::new();

        let words = fts_query(text);
        if !words.is_empty() {
            let mut st = c.prepare_cached(
                "SELECT c.id, d.id, d.source, d.key, d.title, d.date, c.line, c.text, c.hash
                 FROM chunks_fts f JOIN chunks c ON c.id = f.rowid JOIN docs d ON d.id = c.doc_id
                 WHERE chunks_fts MATCH ?1 AND (?2 IS NULL OR d.source = ?2) AND (?3 IS NULL OR instr(lower(d.key), ?3) > 0) AND (?4 IS NULL OR d.date >= ?4) AND (?5 IS NULL OR d.date <= ?5)
                 ORDER BY bm25(chunks_fts, 3.0, 1.0) LIMIT ?6",
            )?;
            let found = st.query_map(params![words, source, folder, o.after, o.before, POOL as i64], read_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
            for (rank, (id, mut row)) in found.into_iter().enumerate() {
                row.hit.keyword = true;
                row.score = 1.0 / (RRF_K + rank as f32 + 1.0);
                rows.insert(id, row);
            }
        }

        if let Some(q) = vector {
            let mut scored: Vec<(f32, i64)> = {
                let mut st = c.prepare_cached("SELECT id, v FROM vecs")?;
                let mut r = st.query([])?;
                let mut out = Vec::new();
                while let Some(x) = r.next()? {
                    out.push((cosine_q(q, x.get_ref(1)?.as_blob()?), x.get(0)?));
                }
                out
            };
            scored.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
            let mut st = c.prepare_cached(
                "SELECT c.id, d.id, d.source, d.key, d.title, d.date, c.line, c.text, c.hash
                 FROM vecs v JOIN chunks c ON c.hash = v.hash JOIN docs d ON d.id = c.doc_id
                 WHERE v.id = ?1 AND (?2 IS NULL OR d.source = ?2) AND (?3 IS NULL OR instr(lower(d.key), ?3) > 0) AND (?4 IS NULL OR d.date >= ?4) AND (?5 IS NULL OR d.date <= ?5)",
            )?;
            let mut rank = 0;
            for (cos, vid) in scored {
                if rank >= POOL {
                    break;
                }
                let mut any = false;
                for x in st.query_map(params![vid, source, folder, o.after, o.before], read_row)? {
                    let (id, row) = x?;
                    any = true;
                    let e = rows.entry(id).or_insert(row);
                    e.hit.cosine = Some(cos);
                    e.score += 1.0 / (RRF_K + rank as f32 + 1.0);
                }
                rank += usize::from(any);
            }
        }

        let mut ranked: Vec<Row> = rows.into_values().collect();
        ranked.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| b.hit.date.cmp(&a.hit.date)).then_with(|| a.hit.key.cmp(&b.hit.key)));

        let mut vec_of = c.prepare_cached("SELECT v FROM vecs WHERE hash = ?1")?;
        let mut kept: Vec<(Row, Option<Vec<u8>>)> = Vec::new();
        for mut r in ranked {
            let v: Option<Vec<u8>> = vec_of.query_row([&r.hash], |x| x.get(0)).optional()?;
            // A words-only match still has a similarity to report.
            if let (None, Some(q), Some(v)) = (r.hit.cosine, vector, &v) {
                r.hit.cosine = Some(cosine_q(q, v));
            }
            let same = kept.iter_mut().find(|(k, kv)| {
                // Two events may differ only in the date or in "Canceled:".
                k.doc != r.doc
                    && (k.hit.text == r.hit.text || r.hit.source == Source::File.as_str() && matches!((kv, &v), (Some(a), Some(b)) if cosine_qq(a, b) >= SAME_TEXT))
            });
            if let Some((k, _)) = same {
                if !k.hit.copies.contains(&r.hit.key) {
                    k.hit.copies.push(r.hit.key);
                }
                continue;
            }
            kept.push((r, v));
        }
        Ok(kept.into_iter().map(|(r, _)| r).collect())
    }
}

/// The first `limit`, with more than [`PER_DOC`] of one document only when too few others match.
pub fn pick(rows: Vec<Row>, limit: usize) -> Vec<Hit> {
    let mut per_doc: HashMap<i64, usize> = HashMap::new();
    let (first, more): (Vec<Row>, Vec<Row>) = rows.into_iter().partition(|r| {
        let n = per_doc.entry(r.doc).or_default();
        *n += 1;
        *n <= PER_DOC
    });
    first.into_iter().chain(more).map(|r| r.hit).take(limit.max(1)).collect()
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn delete_chunks(c: &Connection, source: Source, key: &str) -> rusqlite::Result<usize> {
    c.execute("DELETE FROM chunks WHERE doc_id = (SELECT id FROM docs WHERE source = ?1 AND key = ?2)", params![source.as_str(), key])
}

fn read_row(r: &rusqlite::Row) -> rusqlite::Result<(i64, Row)> {
    let hit = Hit { source: r.get(2)?, key: r.get(3)?, title: r.get(4)?, date: r.get(5)?, line: r.get(6)?, text: r.get(7)?, cosine: None, relevance: None, weak: false, keyword: false, copies: vec![] };
    Ok((r.get(0)?, Row { doc: r.get(1)?, hit, hash: r.get(8)?, score: 0.0 }))
}

/// The title is embedded with the text, so it is part of a passage's identity.
fn passage_hash(title: &str, text: &str) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update(title.as_bytes());
    h.update([0]);
    h.update(text.as_bytes());
    h.finalize()[..16].to_vec()
}

/// Words of a question that say nothing about its subject.
const STOPWORDS: &[&str] = &[
    "a", "about", "all", "an", "and", "any", "are", "as", "at", "be", "been", "but", "by", "can", "could", "did", "do", "does", "find", "for", "from", "had", "has", "have", "how", "i", "if", "in",
    "into", "is", "it", "its", "me", "my", "of", "on", "or", "our", "say", "said", "says", "search", "show", "so", "tell", "that", "the", "their", "them", "there", "these", "they", "this", "to",
    "was", "we", "were", "what", "when", "where", "which", "who", "whose", "why", "will", "with", "would", "you", "your",
];

/// Any of the words may match; bm25 ranks passages with more and rarer ones first.
fn fts_query(text: &str) -> String {
    let mut seen = HashSet::new();
    let all: Vec<String> = text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).filter(|w| seen.insert(w.clone())).collect();
    let useful: Vec<&String> = all.iter().filter(|w| !STOPWORDS.contains(&w.as_str())).collect();
    let pick = if useful.is_empty() { all.iter().collect() } else { useful };
    pick.iter().map(|w| format!("\"{w}\"")).collect::<Vec<_>>().join(" OR ")
}

/// One signed byte per dimension: a quarter of the size, and the same ranking in practice.
fn quantize(v: &[f32]) -> Vec<u8> {
    let max = v.iter().fold(0f32, |m, x| m.max(x.abs())).max(f32::MIN_POSITIVE);
    v.iter().map(|x| (x / max * 127.0).round() as i8 as u8).collect()
}

fn cosine_q(q: &[f32], v: &[u8]) -> f32 {
    if q.len() != v.len() {
        return 0.0;
    }
    let (mut dot, mut qq, mut vv) = (0f32, 0f32, 0f32);
    for (a, b) in q.iter().zip(v) {
        let b = *b as i8 as f32;
        dot += a * b;
        qq += a * a;
        vv += b * b;
    }
    dot / (qq * vv).sqrt().max(f32::MIN_POSITIVE)
}

fn cosine_qq(a: &[u8], b: &[u8]) -> f32 {
    let q: Vec<f32> = a.iter().map(|x| *x as i8 as f32).collect();
    cosine_q(&q, b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(key: &str, text: &str) -> Doc {
        Doc { source: Source::File, key: key.into(), title: key.rsplit('\\').next().unwrap().into(), stamp: "1".into(), date: "2026-01-01".into(), passages: vec![Passage { line: 1, text: text.into() }], cut: false }
    }

    fn give_vectors(ix: &RagIndex, f: impl Fn(&str) -> Vec<f32>) {
        let v = ix.without_vectors(100).unwrap().into_iter().map(|(h, _, t)| (h, f(&t))).collect::<Vec<_>>();
        ix.put_vectors(&v).unwrap();
    }

    fn keys(h: &[Hit]) -> Vec<&str> {
        h.iter().map(|x| x.key.as_str()).collect()
    }

    #[test]
    fn finds_by_words_by_meaning_and_by_both() {
        let ix = RagIndex::open_in_memory().unwrap();
        ix.put(&doc("D:\\a\\lease.pdf", "The tenant pays rent on the first of the month")).unwrap();
        ix.put(&doc("D:\\b\\gpu.md", "Kernels run on the graphics card")).unwrap();
        let o = SearchOpts { limit: 5, ..Default::default() };
        // Words alone (stemmed: "tenants" finds "tenant"); question words are ignored.
        assert_eq!(keys(&ix.search("when do the tenants pay?", None, &o).unwrap()), ["D:\\a\\lease.pdf"]);
        assert!(ix.search("apartment", None, &o).unwrap().is_empty());
        give_vectors(&ix, |t| if t.contains("rent") { vec![1.0, 0.1] } else { vec![0.0, 1.0] });
        // Meaning alone: no word in common.
        let h = ix.search("apartment", Some(&[1.0, 0.0]), &o).unwrap();
        assert_eq!(h[0].key, "D:\\a\\lease.pdf");
        assert!(h[0].cosine.unwrap() > 0.9 && !h[0].keyword);
        // Filters.
        assert_eq!(keys(&ix.search("apartment", Some(&[1.0, 0.0]), &SearchOpts { folder: Some("d:/B"), limit: 5, ..Default::default() }).unwrap()), ["D:\\b\\gpu.md"]);
        assert!(ix.search("rent", None, &SearchOpts { source: Some(Source::Calendar), limit: 5, ..Default::default() }).unwrap().is_empty());
        // Characters FTS5 would read as syntax are harmless.
        ix.search("\"rent\" AND (x* : -y) NEAR", None, &o).unwrap();
    }

    #[test]
    fn one_file_and_a_range_of_dates_can_be_searched() {
        let ix = RagIndex::open_in_memory().unwrap();
        let mut d = doc("D:\\lease.pdf", "x");
        d.passages = (0..5).map(|i| Passage { line: i + 1, text: format!("clause {i} about the notice period") }).collect();
        ix.put(&d).unwrap();
        for (k, date) in [("c|a", "2026-07-15"), ("c|b", "2026-12-28")] {
            ix.put(&Doc { source: Source::Calendar, date: date.into(), ..doc(k, &format!("Event: interview {k}")) }).unwrap();
        }
        assert_eq!(ix.search("notice", None, &SearchOpts { folder: Some("lease.pdf"), limit: 4, ..Default::default() }).unwrap().len(), 4);
        let when = |after, before| keys(&ix.search("interview", None, &SearchOpts { after, before, limit: 5, ..Default::default() }).unwrap()).len();
        assert_eq!((when(Some("2026-12-22"), None), when(None, Some("2026-07-15")), when(Some("2026-07-16"), Some("2026-12-27"))), (1, 1, 0));
    }

    #[test]
    fn versions_of_one_text_are_one_hit() {
        let ix = RagIndex::open_in_memory().unwrap();
        for i in 0..4 {
            ix.put(&doc(&format!("D:\\cv\\resume{i}.docx"), "Built CUDA kernels")).unwrap();
        }
        let h = ix.search("cuda", None, &SearchOpts { limit: 5, ..Default::default() }).unwrap();
        assert_eq!((h.len(), h[0].copies.len()), (1, 3));
        // Alike in meaning is enough for files, not for events.
        for (source, n) in [(Source::File, 1), (Source::Calendar, 2)] {
            let ix = RagIndex::open_in_memory().unwrap();
            for t in ["Interview with Acme", "Canceled: Interview with Acme"] {
                ix.put(&Doc { source, ..doc(t, t) }).unwrap();
            }
            give_vectors(&ix, |_| vec![1.0, 0.5]);
            assert_eq!(ix.search("interview", Some(&[1.0, 0.5]), &SearchOpts { limit: 5, ..Default::default() }).unwrap().len(), n);
        }
    }

    #[test]
    fn replacing_and_removing_leave_nothing_behind() {
        let ix = RagIndex::open_in_memory().unwrap();
        ix.put(&doc("a", "old zebra")).unwrap();
        give_vectors(&ix, |_| vec![1.0]);
        ix.put(&doc("a", "new lion")).unwrap();
        let o = SearchOpts { limit: 5, ..Default::default() };
        assert!(ix.search("zebra", None, &o).unwrap().is_empty());
        assert_eq!((ix.stats().unwrap().pending, ix.drop_unused_vectors().unwrap()), (1, 1));
        ix.remove(Source::File, &["a".into()]).unwrap();
        assert_eq!(ix.stats().unwrap(), Stats::default());
        assert!(ix.is_empty());
    }

    #[test]
    fn a_document_that_killed_the_indexer_is_not_tried_again() {
        let ix = RagIndex::open_in_memory().unwrap();
        ix.begin(Source::File, "bad.pdf", "bad.pdf", "7").unwrap();
        assert_eq!(ix.fail_interrupted().unwrap(), 1);
        assert_eq!(ix.stamps(Source::File).unwrap()["bad.pdf"], "7");
        assert!(ix.failures().unwrap()[0].1.contains("stopped while reading"));
    }

    #[test]
    fn another_model_drops_the_old_vectors() {
        let ix = RagIndex::open_in_memory().unwrap();
        ix.use_model("a").unwrap();
        ix.put(&doc("a", "text")).unwrap();
        give_vectors(&ix, |_| vec![1.0]);
        ix.use_model("a").unwrap();
        assert_eq!(ix.stats().unwrap().pending, 0);
        ix.use_model("b").unwrap();
        assert_eq!(ix.stats().unwrap().pending, 1);
    }

    #[test]
    fn quantizing_keeps_the_similarity() {
        let a: Vec<f32> = (0..768).map(|i| ((i * 37 % 101) as f32 - 50.0) / 700.0).collect();
        let b: Vec<f32> = (0..768).map(|i| ((i * 53 % 97) as f32 - 40.0) / 700.0).collect();
        let exact = a.iter().zip(&b).map(|(x, y)| x * y).sum::<f32>() / (a.iter().map(|x| x * x).sum::<f32>() * b.iter().map(|x| x * x).sum::<f32>()).sqrt();
        assert!((cosine_q(&a, &quantize(&b)) - exact).abs() < 0.005);
    }
}
