//! Shared, in-memory state for the host's link to the OSS remote signaling server.
//!
//! Kept strictly independent from [`super::manager_link_state::ManagerLinkState`]
//! so a `126` (`CLIENT_VERSION_UNSUPPORTED`) stop-reconnect on the OSS remote
//! signaling link never suspends or blocks the central Manager link.

use serde::Serialize;
use tokio::sync::{Notify, RwLock};

/// A fatal remote-signaling registration rejection (`126`) the user must act on.
#[derive(Debug, Clone, Serialize)]
pub struct RemoteSignalingRejection {
    pub error_code: i32,
    pub message: String,
}

/// Runtime status of the host->remote-signaling link plus manual retry trigger.
#[derive(Debug)]
pub struct RemoteSignalingLinkState {
    fatal: RwLock<Option<RemoteSignalingRejection>>,
    retry: Notify,
}

impl Default for RemoteSignalingLinkState {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoteSignalingLinkState {
    pub fn new() -> Self {
        Self {
            fatal: RwLock::new(None),
            retry: Notify::new(),
        }
    }

    /// Record a fatal rejection; the OSS remote signaling proxy stops auto-reconnecting.
    pub async fn record_fatal(&self, error_code: i32, message: String) {
        *self.fatal.write().await = Some(RemoteSignalingRejection {
            error_code,
            message,
        });
    }

    /// Clear any recorded rejection (on a successful reconnect / manual retry).
    pub async fn clear(&self) {
        *self.fatal.write().await = None;
    }

    /// The current fatal rejection, if the OSS remote signaling link is blocked.
    pub async fn snapshot(&self) -> Option<RemoteSignalingRejection> {
        self.fatal.read().await.clone()
    }

    /// Wake a remote-signaling proxy loop parked in [`await_retry`].
    pub fn request_retry(&self) {
        self.retry.notify_one();
    }

    /// Park until a manual retry is requested.
    pub async fn await_retry(&self) {
        self.retry.notified().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn records_and_clears_remote_signaling_fatal() {
        let st = RemoteSignalingLinkState::new();
        assert!(st.snapshot().await.is_none());
        st.record_fatal(126, "client upgrade required".into()).await;
        let snap = st.snapshot().await.unwrap();
        assert_eq!(snap.error_code, 126);
        assert_eq!(snap.message, "client upgrade required");
        st.clear().await;
        assert!(st.snapshot().await.is_none());
    }

    #[tokio::test]
    async fn manual_retry_wakes_parked_remote_signaling_loop() {
        let st = Arc::new(RemoteSignalingLinkState::new());
        let waiter = {
            let st = st.clone();
            tokio::spawn(async move { st.await_retry().await })
        };
        tokio::task::yield_now().await;
        st.request_retry();
        waiter.await.unwrap();
    }
}
