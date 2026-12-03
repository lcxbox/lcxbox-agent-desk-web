//! Output reads the daemon has asked a worker for and not yet heard back on.
//!
//! Each read has an id of its own, so concurrent reads of one execution (or a
//! late reply to a read that already gave up) never answer one another.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use desk_agent_protocol::exec_lifecycle::ExecOutputTail;
use desk_ipc_protocol::message::ExecOutputReadPayload;
use tokio::sync::oneshot;

/// How long a read waits for the worker before answering with state only.
pub const READ_TIMEOUT: Duration = Duration::from_secs(5);

type Waiter = oneshot::Sender<Option<ExecOutputTail>>;

#[derive(Default)]
pub struct ExecOutputReads {
    pending: Mutex<HashMap<String, Waiter>>,
}

impl ExecOutputReads {
    /// Register a read under a fresh id; the id goes to the worker.
    pub fn register(&self) -> (String, oneshot::Receiver<Option<ExecOutputTail>>) {
        let id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        self.lock().insert(id.clone(), tx);
        (id, rx)
    }

    /// Hand a worker's reply to the read that asked for it, if it still waits.
    pub fn complete(&self, reply: ExecOutputReadPayload) {
        match self.lock().remove(&reply.request_id) {
            Some(waiter) => {
                let _ = waiter.send(reply.tail);
            }
            None => log::debug!(
                "[exec] dropping an output read nobody waits for: generation={} request_id={}",
                reply.execution_generation,
                reply.request_id
            ),
        }
    }

    /// Stop waiting for `id`.
    pub fn forget(&self, id: &str) {
        self.lock().remove(id);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Waiter>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reply completes only its own read; a stale reply finds nobody.
    #[tokio::test]
    async fn replies_complete_only_their_own_read() {
        let reads = ExecOutputReads::default();
        let (first, first_rx) = reads.register();
        let (second, second_rx) = reads.register();
        assert_ne!(first, second);
        let tail = ExecOutputTail {
            stdout: "two".into(),
            ..Default::default()
        };
        reads.complete(ExecOutputReadPayload {
            request_id: second.clone(),
            execution_generation: "gen".into(),
            tail: Some(tail.clone()),
        });
        assert_eq!(second_rx.await.unwrap(), Some(tail));
        reads.forget(&first);
        reads.complete(ExecOutputReadPayload {
            request_id: first,
            execution_generation: "gen".into(),
            tail: None,
        });
        assert!(first_rx.await.is_err(), "a forgotten read was answered");
    }
}
