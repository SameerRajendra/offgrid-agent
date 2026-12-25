//! Puts the passages a search found in order with a small model that reads the
//! question and each passage together, on its own llama-server. Slower per
//! passage than comparing vectors, and much better at telling an answer from a
//! passage on the same subject.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use backends::{LlamaServerConfig, ManagedServer, ServerConfig};
use serde::Deserialize;
use serde_json::{Value, json};

/// `[rag.rerank]` in agent.toml. Without it, results stay in the order of the search.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RerankConfig {
    pub enabled: bool,
    pub base_url: String,
    pub model: String,
    /// Passages it reads per search.
    pub candidates: usize,
    /// Below this relevance a passage probably does not answer the question (docs/rag.md).
    pub weak: f32,
    /// Context of the server, shared by its parallel slots; the question and one passage must fit in one.
    pub context_tokens: u64,
    /// The llama-server this agent runs. Missing: one already runs at `base_url`.
    pub server: Option<ServerConfig>,
}

impl Default for RerankConfig {
    fn default() -> Self {
        Self { enabled: true, base_url: "http://127.0.0.1:8083/v1".into(), model: "reranker".into(), candidates: 20, weak: 0.5, context_tokens: 2048, server: None }
    }
}

#[derive(Debug)]
pub struct Reranker {
    pub cfg: RerankConfig,
    server: Option<ManagedServer>,
    client: reqwest::Client,
}

impl Reranker {
    pub fn new(cfg: &RerankConfig, log: PathBuf) -> Arc<Self> {
        let server = cfg.server.clone().filter(|s| s.enabled).map(|s| {
            let at = LlamaServerConfig { id: "reranker".into(), base_url: cfg.base_url.clone(), model: cfg.model.clone(), send_chat_template_kwargs: false };
            ManagedServer::new(s, at, cfg.context_tokens, log)
        });
        // A chat waits for this, and the search has an order without it.
        let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(30)).build().unwrap_or_default();
        Arc::new(Self { cfg: cfg.clone(), server, client })
    }

    /// Starts the server if needed.
    pub async fn ready(&self) -> Result<(), String> {
        match &self.server {
            Some(s) => s.ensure().await,
            None => Ok(()),
        }
    }

    /// How well each text answers the question, in order; higher is better.
    pub async fn scores(&self, question: &str, texts: &[String]) -> Result<Vec<f32>, String> {
        let question: String = question.chars().take(500).collect();
        let url = format!("{}/rerank", self.cfg.base_url.trim_end_matches('/'));
        let r = self.client.post(&url).json(&json!({"model": self.cfg.model, "query": question, "documents": texts})).send().await.map_err(|e| format!("reranker at {url}: {e}"))?;
        let status = r.status();
        let v: Value = r.json().await.map_err(|e| format!("reranker: {e}"))?;
        if !status.is_success() {
            return Err(format!("reranker: HTTP {status}: {}", v["error"]["message"].as_str().unwrap_or("")));
        }
        let mut out = vec![None; texts.len()];
        for x in v["results"].as_array().into_iter().flatten() {
            if let (Some(i), Some(s)) = (x["index"].as_u64(), x["relevance_score"].as_f64())
                && let Some(slot) = out.get_mut(i as usize)
            {
                *slot = Some(s as f32);
            }
        }
        out.into_iter().collect::<Option<Vec<f32>>>().ok_or_else(|| "reranker: the answer has no score for some passage".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::Passage;
    use crate::index::{Doc, SearchOpts, Source};
    use crate::{RagConfig, RagService};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Answers every request with `body` and returns the base URL.
    async fn serve(body: &'static str) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", l.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let mut buf = vec![0; 65536];
                let _ = s.read(&mut buf).await;
                let _ = s.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}", body.len()).as_bytes()).await;
            }
        });
        url
    }

    /// Titles in the order found, with the weak ones marked.
    async fn order(base_url: String, source: Source) -> Vec<String> {
        let tmp = tempfile::tempdir().unwrap();
        // No embedding server there: words only.
        let cfg = RagConfig { base_url: "http://127.0.0.1:9/v1".into(), rerank: Some(RerankConfig { base_url, weak: 0.1, ..Default::default() }), ..Default::default() };
        let svc = RagService::open(&cfg, tmp.path()).unwrap();
        // Shorter passages rank higher by words: a, b, c.
        for (k, extra) in [("a", 0), ("b", 5), ("c", 20)] {
            let text = format!("walrus {}", "fish ".repeat(extra));
            svc.index.put(&Doc { source, key: k.into(), title: k.into(), stamp: "1".into(), date: String::new(), passages: vec![Passage { line: 1, text }], cut: false }).unwrap();
        }
        let (hits, _) = svc.search("walrus", &SearchOpts { source: Some(source), limit: 5, ..Default::default() }).await.unwrap();
        hits.iter().map(|h| format!("{}{}", h.key, if h.weak { "?" } else { "" })).collect()
    }

    #[tokio::test]
    async fn puts_results_in_order_and_marks_the_weak_ones() {
        let url = serve(r#"{"results":[{"index":2,"relevance_score":0.9},{"index":0,"relevance_score":0.01},{"index":1,"relevance_score":0.5}]}"#).await;
        assert_eq!(order(url.clone(), Source::File).await, ["c", "b", "a?"]);
        // Events keep the order found: they are listed by date.
        assert_eq!(order(url, Source::Calendar).await, ["a", "b", "c"]);
    }

    #[tokio::test]
    async fn without_an_answer_the_order_found_stays() {
        assert_eq!(order("http://127.0.0.1:9/v1".into(), Source::File).await, ["a", "b", "c"]);
        // A score is missing: better no order than half of one.
        assert_eq!(order(serve(r#"{"results":[{"index":2,"relevance_score":0.9}]}"#).await, Source::File).await, ["a", "b", "c"]);
    }
}
