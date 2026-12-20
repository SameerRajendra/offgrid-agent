//! Inference gateway: the `Backend` trait and its implementations.
//! The agent core talks to engines only through this trait.

pub mod normalize;
pub mod openai_compat;
pub mod types;

use async_trait::async_trait;
use futures::stream::BoxStream;

pub use openai_compat::{LlamaServerBackend, LlamaServerConfig};
pub use types::*;

#[async_trait]
pub trait Backend: Send + Sync {
    /// Short id recorded in traces ("lmstudio", "llama-server", …).
    fn id(&self) -> &str;
    fn model_id(&self) -> &str;

    /// Streams one completion as normalized events, ending with `Done`.
    /// Dropping the stream cancels the request.
    async fn chat_stream(&self, req: ChatRequest) -> Result<BoxStream<'static, Result<BackendEvent, BackendError>>, BackendError>;

    async fn health(&self) -> Result<HealthInfo, BackendError>;

    /// Exact token count when the engine exposes a tokenizer; `None` otherwise.
    async fn tokenize(&self, _text: &str) -> Result<Option<usize>, BackendError> {
        Ok(None)
    }
}
