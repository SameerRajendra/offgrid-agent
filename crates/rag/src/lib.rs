//! Agentic RAG: an index of the user's documents and calendar that the agent
//! searches as often as it needs, with `knowledge_search`.
//!
//! A sync first makes everything findable by words, which is quick, and then
//! adds the vectors that find it by meaning. Both are incremental and can be
//! stopped at any point. See docs/rag.md.

pub mod calendar;
pub mod chunk;
pub mod embed;
pub mod files;
pub mod index;
pub mod rerank;
pub mod tool;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result, anyhow, bail};
use backends::{LlamaServerConfig, ManagedServer, ServerConfig};
use serde::Deserialize;

pub use calendar::CalendarReport;
pub use embed::Embedder;
pub use files::FileReport;
pub use index::{Hit, RagIndex, SearchOpts, Source, Stats};
pub use rerank::{RerankConfig, Reranker};
pub use tool::KnowledgeSearch;

/// Below this similarity a passage is probably about something else (docs/rag.md).
pub const WEAK: f32 = 0.60;

/// `[rag]` in agent.toml.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RagConfig {
    pub enabled: bool,
    /// Folders to index, with everything below them.
    pub roots: Vec<PathBuf>,
    pub extensions: Vec<String>,
    /// Full paths left out, besides `skip_dirs`.
    pub exclude: Vec<PathBuf>,
    /// Folder names left out wherever they are.
    pub skip_dirs: Vec<String>,
    pub skip_files: Vec<String>,
    pub max_file_mb: u64,
    /// Passages kept per document; the rest of a longer one is not searchable.
    pub max_passages: usize,
    pub sync_minutes: u64,
    /// MCP server (in mcp.toml) that reaches the calendar.
    pub calendar_server: String,
    pub calendar_days_back: u32,
    pub calendar_days_ahead: u32,
    pub base_url: String,
    pub model: String,
    /// Context of the embedding server, shared by its parallel slots.
    pub context_tokens: u64,
    /// The embedding llama-server this agent runs. Missing: one already runs at `base_url`.
    pub server: Option<ServerConfig>,
    /// Orders what a search found. Missing: off.
    pub rerank: Option<RerankConfig>,
}

impl Default for RagConfig {
    fn default() -> Self {
        let list = |s: &str| s.split('|').map(String::from).collect();
        Self {
            enabled: false,
            roots: vec![],
            exclude: vec![],
            extensions: list("pdf|docx|odt|pptx|xlsx|xlsm|xls|ods|md|txt|rst"),
            skip_dirs: list("node_modules|site-packages|__pycache__|target|venv|env|dist|build|vendor|third_party|AppData|Windows|Program Files|Program Files (x86)|ProgramData|System Volume Information|SteamLibrary|toolchains"),
            skip_files: list("CMakeLists.txt|requirements.txt|robots.txt|LICENSE.txt|LICENSE.md"),
            max_file_mb: 64,
            max_passages: 400,
            sync_minutes: 30,
            calendar_server: "thunderbird".into(),
            calendar_days_back: 365,
            calendar_days_ahead: 365,
            base_url: String::new(),
            model: "nomic-embed-text-v1.5".into(),
            context_tokens: 8192,
            server: None,
            rerank: None,
        }
    }
}

/// The index with its embedding model and settings; shared by the tool, the CLI and the app.
pub struct RagService {
    pub cfg: RagConfig,
    pub index: Arc<RagIndex>,
    pub embedder: Embedder,
    pub reranker: Option<Arc<Reranker>>,
    data_dir: PathBuf,
}

impl std::fmt::Debug for RagService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RagService").field("data_dir", &self.data_dir).finish_non_exhaustive()
    }
}

/// Held while indexing, so the app and the CLI do not both do it.
pub struct IndexLock(#[allow(dead_code)] std::fs::File);

impl RagService {
    /// Opens `<data_dir>/rag.db`. The embedding server starts when first needed.
    pub fn open(cfg: &RagConfig, data_dir: &Path) -> Result<Self> {
        anyhow::ensure!(!cfg.base_url.is_empty(), "[rag] base_url is not set");
        anyhow::ensure!(!cfg.rerank.as_ref().is_some_and(|r| r.enabled && r.base_url.is_empty()), "[rag.rerank] base_url is not set");
        let index = RagIndex::open(&data_dir.join("rag.db"))?;
        index.use_model(&cfg.model)?;
        let server = cfg.server.clone().filter(|s| s.enabled).map(|s| {
            let at = LlamaServerConfig { id: "embeddings".into(), base_url: cfg.base_url.clone(), model: cfg.model.clone(), send_chat_template_kwargs: false };
            Arc::new(ManagedServer::new(s, at, cfg.context_tokens, data_dir.join("logs").join("embed-server.log")))
        });
        let reranker = cfg.rerank.as_ref().filter(|r| r.enabled).map(|r| Reranker::new(r, data_dir.join("logs").join("rerank-server.log")));
        Ok(Self { reranker, embedder: Embedder::new(&cfg.base_url, &cfg.model, server), index: Arc::new(index), cfg: cfg.clone(), data_dir: data_dir.to_path_buf() })
    }

    pub fn lock(&self) -> Result<IndexLock> {
        let p = self.data_dir.join("rag.lock");
        let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&p).with_context(|| format!("opening {}", p.display()))?;
        match f.try_lock() {
            Ok(()) => Ok(IndexLock(f)),
            Err(std::fs::TryLockError::WouldBlock) => bail!("the index is being updated by another process (the app or another `agent index`)"),
            Err(std::fs::TryLockError::Error(e)) => Err(e).with_context(|| format!("locking {}", p.display())),
        }
    }

    /// Reads new and changed documents. `_lock` shows the caller holds the lock.
    pub async fn sync_files(&self, _lock: &IndexLock, stop: Arc<AtomicBool>, progress: impl Fn(usize, usize) + Send + Sync + 'static) -> Result<FileReport> {
        let (ix, cfg, data) = (self.index.clone(), self.cfg.clone(), self.data_dir.clone());
        tokio::task::spawn_blocking(move || files::sync(&ix, &cfg, &data, &stop, &progress)).await.map_err(|e| anyhow!("indexing stopped: {e}"))?
    }

    pub async fn sync_calendar(&self, _lock: &IndexLock, server: &tools::mcp::McpServer) -> Result<CalendarReport> {
        calendar::sync(&self.index, &self.cfg, server, chrono::Utc::now()).await
    }

    /// Adds the missing vectors, pausing while `busy` (a chat has the GPU). Returns how many.
    pub async fn embed_pending(&self, _lock: &IndexLock, busy: impl Fn() -> bool, progress: impl Fn(usize)) -> Result<usize> {
        self.index.drop_unused_vectors()?;
        let mut done = 0;
        loop {
            let todo = self.index.without_vectors(2048)?;
            if todo.is_empty() {
                return Ok(done);
            }
            for batch in todo.chunks(embed::BATCH) {
                while busy() {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
                let items: Vec<(&str, &str)> = batch.iter().map(|(_, title, text)| (title.as_str(), text.as_str())).collect();
                let vecs = self.embedder.passages(&items).await.map_err(|e| anyhow!(e))?;
                self.index.put_vectors(&batch.iter().map(|(h, ..)| h.clone()).zip(vecs).collect::<Vec<_>>())?;
                done += batch.len();
                progress(done);
            }
        }
    }

    /// Searches by meaning and words. When the embedding model does not answer
    /// it searches by words alone, and the note says so. The reranker then puts
    /// the best candidates in order; without it they stay in the order found.
    pub async fn search(&self, text: &str, o: &SearchOpts<'_>) -> Result<(Vec<Hit>, Option<String>)> {
        // Not events alone: which one is the last or the next shows only among all of them.
        let reranker = self.reranker.as_ref().filter(|_| o.source != Some(Source::Calendar));
        // Both servers may have to load their model: at the same time, then.
        let warm = async {
            match reranker {
                Some(r) => r.ready().await.map(|()| Some(r)),
                None => Ok(None),
            }
        };
        let (vector, reranker) = tokio::join!(self.embedder.query(text), warm);
        let (vector, mut note) = match vector {
            Ok(v) => (Some(v), None),
            Err(e) => {
                tracing::warn!("knowledge_search: {e}");
                (None, Some("The embedding model is not available, so this matched words only: use words that would be in the text.".to_string()))
            }
        };
        let own = |s: Option<&str>| s.map(String::from);
        let (ix, words, source, limit) = (self.index.clone(), text.to_string(), o.source, o.limit);
        let (folder, after, before) = (own(o.folder), own(o.after), own(o.before));
        let (mut rows, pending) = tokio::task::spawn_blocking(move || -> Result<_> {
            let rows = ix.candidates(&words, vector.as_deref(), &SearchOpts { source, folder: folder.as_deref(), after: after.as_deref(), before: before.as_deref(), limit })?;
            Ok((rows, ix.stats()?.pending))
        })
        .await??;
        if note.is_none() && pending > 0 {
            note = Some(format!("Indexing is not finished: {pending} passages can be found by words only for now."));
        }
        let done = match reranker {
            Ok(r) => self.rerank(r, text, limit, &mut rows).await,
            Err(e) => Err(e),
        };
        if let Err(e) = done {
            tracing::warn!("knowledge_search: results are not reranked: {e}");
        }
        let mut hits = index::pick(rows, limit);
        for h in &mut hits {
            h.weak = match (h.relevance, &self.reranker) {
                (Some(s), Some(r)) => s < r.cfg.weak,
                _ => h.cosine.is_some_and(|c| c < WEAK),
            };
        }
        Ok((hits, note))
    }

    async fn rerank(&self, reranker: Option<&Arc<Reranker>>, question: &str, limit: usize, rows: &mut Vec<index::Row>) -> Result<(), String> {
        let Some(r) = reranker.filter(|_| rows.len() > 1) else { return Ok(()) };
        let n = rows.len().min(r.cfg.candidates.max(limit));
        let texts: Vec<String> = rows.iter().take(n).map(|x| format!("{}\n{}", x.hit.title, x.hit.text)).collect();
        let scores = r.scores(question, &texts).await?;
        // The unread rest goes, or it would come before a second good passage of one document.
        rows.truncate(n);
        for (x, s) in rows.iter_mut().zip(&scores) {
            x.hit.relevance = Some(*s);
        }
        // Stable: equal scores keep the order found.
        rows.sort_by(|a, b| b.hit.relevance.partial_cmp(&a.hit.relevance).unwrap_or(std::cmp::Ordering::Equal));
        Ok(())
    }
}
