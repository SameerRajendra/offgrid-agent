//! Turns text into vectors with a small embedding model on our own llama-server,
//! on its own port next to the chat model's. Nothing leaves this machine.

use std::sync::Arc;
use std::time::Duration;

use backends::ManagedServer;
use serde_json::{Value, json};

/// Inputs per request.
pub const BATCH: usize = 64;

#[derive(Debug)]
pub struct Embedder {
    base_url: String,
    model: String,
    server: Option<Arc<ManagedServer>>,
    client: reqwest::Client,
}

enum Failure {
    /// The server refused this input (too long, for one).
    Refused(String),
    Down(String),
}

impl Embedder {
    pub fn new(base_url: &str, model: &str, server: Option<Arc<ManagedServer>>) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            model: model.to_string(),
            server,
            client: reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(120)).build().unwrap_or_default(),
        }
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// nomic-embed-text wants to know which side of the search a text is on.
    pub async fn query(&self, text: &str) -> Result<Vec<f32>, String> {
        let text: String = text.chars().take(2000).collect();
        Ok(self.embed(vec![format!("search_query: {text}")]).await?.remove(0))
    }

    /// Passages as (title, text), in order.
    pub async fn passages(&self, items: &[(&str, &str)]) -> Result<Vec<Vec<f32>>, String> {
        self.embed(items.iter().map(|(title, text)| format!("search_document: {title}\n{text}")).collect()).await
    }

    async fn embed(&self, inputs: Vec<String>) -> Result<Vec<Vec<f32>>, String> {
        if let Some(s) = &self.server {
            s.ensure().await?;
        }
        let mut out = Vec::with_capacity(inputs.len());
        for batch in inputs.chunks(BATCH) {
            match self.request(batch).await {
                Ok(v) => out.extend(v),
                Err(Failure::Down(e)) => return Err(e),
                // One input is too long for the model: find it, and embed its start.
                Err(Failure::Refused(_)) => {
                    for text in batch {
                        out.push(self.shortened(text).await?);
                    }
                }
            }
        }
        Ok(out)
    }

    async fn shortened(&self, text: &str) -> Result<Vec<f32>, String> {
        let mut text = text.to_string();
        loop {
            match self.request(std::slice::from_ref(&text)).await {
                Ok(mut v) => return Ok(v.remove(0)),
                Err(Failure::Down(e)) => return Err(e),
                Err(Failure::Refused(e)) => {
                    let n = text.chars().count();
                    if n < 200 {
                        return Err(e);
                    }
                    text = text.chars().take(n / 2).collect();
                }
            }
        }
    }

    async fn request(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>, Failure> {
        let url = format!("{}/embeddings", self.base_url);
        let r = self.client.post(&url).json(&json!({"model": self.model, "input": inputs})).send().await.map_err(|e| Failure::Down(format!("embedding server at {}: {e}", self.base_url)))?;
        let status = r.status();
        let v: Value = r.json().await.map_err(|e| Failure::Down(format!("embedding server: {e}")))?;
        if !status.is_success() {
            let e = format!("embedding server: HTTP {status}: {}", v["error"]["message"].as_str().unwrap_or(""));
            return Err(if status.as_u16() == 503 { Failure::Down(e) } else { Failure::Refused(e) });
        }
        let mut out = vec![Vec::new(); inputs.len()];
        for (i, d) in v["data"].as_array().into_iter().flatten().enumerate() {
            let at = d["index"].as_u64().map_or(i, |x| x as usize);
            if let (Some(slot), Some(a)) = (out.get_mut(at), d["embedding"].as_array()) {
                *slot = a.iter().filter_map(Value::as_f64).map(|x| x as f32).collect();
            }
        }
        if out.iter().any(Vec::is_empty) {
            return Err(Failure::Down("embedding server: the answer has no vector for some input".into()));
        }
        Ok(out)
    }
}
