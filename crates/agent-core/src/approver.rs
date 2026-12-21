//! Approvals come only from the user (UI or CLI), bound to a `call_id`.
//! Nothing the model or a tool outputs can resolve one.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::oneshot;
use tools::{Preview, RiskTier};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub run_id: String,
    pub call_id: String,
    pub tool: String,
    pub args: Value,
    pub risk: RiskTier,
    pub preview: Option<Preview>,
    pub untrusted_input: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum Decision {
    Allow,
    Deny { reason: Option<String> },
    /// Run the call with arguments the user changed.
    EditArgs { args: Value },
}

#[async_trait]
pub trait Approver: Send + Sync {
    async fn decide(&self, req: ApprovalRequest) -> Decision;
    /// Drops a pending request (the run was cancelled).
    fn forget(&self, _call_id: &str) {}
}

/// Approves everything (CLI `--yes`, evals).
pub struct AutoApprove;

#[async_trait]
impl Approver for AutoApprove {
    async fn decide(&self, _req: ApprovalRequest) -> Decision {
        Decision::Allow
    }
}

/// Denies everything.
pub struct DenyAll;

#[async_trait]
impl Approver for DenyAll {
    async fn decide(&self, _req: ApprovalRequest) -> Decision {
        Decision::Deny { reason: Some("approvals are disabled".into()) }
    }
}

/// Waits for `resolve(call_id, …)` from the UI. A request whose sender is
/// dropped counts as denied.
#[derive(Default)]
pub struct ChannelApprover {
    pending: Mutex<HashMap<String, oneshot::Sender<Decision>>>,
}

impl ChannelApprover {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns false when no request with that id is waiting.
    pub fn resolve(&self, call_id: &str, decision: Decision) -> bool {
        match self.pending.lock().unwrap().remove(call_id) {
            Some(tx) => tx.send(decision).is_ok(),
            None => false,
        }
    }
}

#[async_trait]
impl Approver for ChannelApprover {
    async fn decide(&self, req: ApprovalRequest) -> Decision {
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(req.call_id.clone(), tx);
        rx.await.unwrap_or(Decision::Deny { reason: Some("approval request dropped".into()) })
    }

    fn forget(&self, call_id: &str) {
        self.pending.lock().unwrap().remove(call_id);
    }
}
