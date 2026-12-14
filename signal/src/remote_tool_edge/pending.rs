use super::*;

type RemoteToolCompletion = oneshot::Sender<Result<RemoteToolOutput, RemoteToolFailure>>;

struct PendingRemoteTool {
    source_connection_id: String,
    reassembler: ByteReassembler,
    completion: RemoteToolCompletion,
}

pub enum AcceptOutcome {
    NeedMore,
    Delivered,
    Rejected(&'static str),
}

#[derive(Default)]
pub struct SignalRemoteToolPendingStore {
    inner: Mutex<HashMap<String, PendingRemoteTool>>,
}

impl SignalRemoteToolPendingStore {
    pub fn register(
        &self,
        request_id: String,
        source_connection_id: String,
        completion: RemoteToolCompletion,
    ) -> bool {
        let mut pending = self.inner.lock().expect("remote tool pending lock");
        if pending.contains_key(&request_id) {
            return false;
        }
        pending.insert(
            request_id,
            PendingRemoteTool {
                source_connection_id,
                reassembler: ByteReassembler::new(MAX_REMOTE_TOOL_RESULT_BYTES),
                completion,
            },
        );
        true
    }

    pub fn accept_chunk(
        &self,
        source_connection_id: &str,
        chunk: &RemoteToolResponseChunk,
    ) -> AcceptOutcome {
        let mut map = self.inner.lock().expect("remote tool pending lock");
        let push = {
            let Some(pending) = map.get_mut(&chunk.request_id) else {
                return AcceptOutcome::Rejected("no pending request");
            };
            if pending.source_connection_id != source_connection_id {
                return AcceptOutcome::Rejected("response source does not match target");
            }
            pending.reassembler.push(chunk)
        };
        if let Err(e) = push {
            if let Some(pending) = map.remove(&chunk.request_id) {
                let _ = pending.completion.send(Err(RemoteToolFailure::Local(error(
                    AgentErrorKind::TransportError,
                    format!("remote tool chunk rejected: {e}"),
                    false,
                    true,
                ))));
            }
            return AcceptOutcome::Delivered;
        }
        if !chunk.last {
            return AcceptOutcome::NeedMore;
        }
        let Some(pending) = map.remove(&chunk.request_id) else {
            return AcceptOutcome::Rejected("pending request vanished");
        };
        let result = pending
            .reassembler
            .finish()
            .map_err(|e| {
                error(
                    AgentErrorKind::TransportError,
                    format!("remote tool reassembly failed: {e}"),
                    false,
                    true,
                )
            })
            .and_then(|bytes| decode_output(&bytes))
            .map_err(RemoteToolFailure::Local);
        let _ = pending.completion.send(result);
        AcceptOutcome::Delivered
    }

    pub fn fail(
        &self,
        source_connection_id: &str,
        request_id: &str,
        remote_error: AgentError,
    ) -> AcceptOutcome {
        let mut map = self.inner.lock().expect("remote tool pending lock");
        let Some(pending) = map.get(request_id) else {
            return AcceptOutcome::Rejected("no pending request");
        };
        if pending.source_connection_id != source_connection_id {
            return AcceptOutcome::Rejected("error source does not match target");
        }
        let pending = map.remove(request_id).expect("pending checked above");
        let _ = pending
            .completion
            .send(Err(RemoteToolFailure::Device(remote_error)));
        AcceptOutcome::Delivered
    }

    pub fn cancel(&self, request_id: &str) {
        self.inner
            .lock()
            .expect("remote tool pending lock")
            .remove(request_id);
    }

    pub fn drain_for_connection(&self, connection_id: &str) -> usize {
        let mut map = self.inner.lock().expect("remote tool pending lock");
        let ids: Vec<_> = map
            .iter()
            .filter(|(_, pending)| pending.source_connection_id == connection_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &ids {
            if let Some(pending) = map.remove(id) {
                let _ = pending.completion.send(Err(RemoteToolFailure::Local(error(
                    AgentErrorKind::TargetOffline,
                    "the host disconnected during a AI Agent observation",
                    true,
                    true,
                ))));
            }
        }
        ids.len()
    }
}

pub fn global_remote_tool_pending() -> Arc<SignalRemoteToolPendingStore> {
    static STORE: OnceLock<Arc<SignalRemoteToolPendingStore>> = OnceLock::new();
    STORE
        .get_or_init(|| Arc::new(SignalRemoteToolPendingStore::default()))
        .clone()
}

struct PendingComputerAction {
    source_connection_id: String,
    completion: oneshot::Sender<Result<ComputerActionCompleted, AgentError>>,
}

#[derive(Default)]
pub struct SignalComputerActionPendingStore {
    inner: Mutex<HashMap<String, PendingComputerAction>>,
}

impl SignalComputerActionPendingStore {
    pub fn register(
        &self,
        generation: String,
        source_connection_id: String,
        completion: oneshot::Sender<Result<ComputerActionCompleted, AgentError>>,
    ) -> bool {
        self.inner
            .lock()
            .expect("computer action pending lock")
            .insert(
                generation,
                PendingComputerAction {
                    source_connection_id,
                    completion,
                },
            )
            .is_none()
    }

    pub fn note_started(
        &self,
        source_connection_id: &str,
        started: &ComputerActionStarted,
    ) -> bool {
        self.inner
            .lock()
            .expect("computer action pending lock")
            .get(&started.execution_generation)
            .is_some_and(|pending| pending.source_connection_id == source_connection_id)
    }

    pub fn complete(&self, source_connection_id: &str, completed: ComputerActionCompleted) -> bool {
        let mut pending = self.inner.lock().expect("computer action pending lock");
        let Some(entry) = pending.get(&completed.execution_generation) else {
            return false;
        };
        if entry.source_connection_id != source_connection_id {
            return false;
        }
        let entry = pending
            .remove(&completed.execution_generation)
            .expect("pending action checked above");
        let _ = entry.completion.send(Ok(completed));
        true
    }

    pub fn cancel(&self, generation: &str) {
        self.inner
            .lock()
            .expect("computer action pending lock")
            .remove(generation);
    }

    pub fn drain_for_connection(&self, connection_id: &str) -> usize {
        let mut pending = self.inner.lock().expect("computer action pending lock");
        let generations = pending
            .iter()
            .filter(|(_, entry)| entry.source_connection_id == connection_id)
            .map(|(generation, _)| generation.clone())
            .collect::<Vec<_>>();
        for generation in &generations {
            if let Some(entry) = pending.remove(generation) {
                let _ = entry.completion.send(Err(error(
                    AgentErrorKind::TargetOffline,
                    "the host disconnected during a Computer Action",
                    false,
                    true,
                )));
            }
        }
        generations.len()
    }
}

pub fn global_computer_action_pending() -> Arc<SignalComputerActionPendingStore> {
    static STORE: OnceLock<Arc<SignalComputerActionPendingStore>> = OnceLock::new();
    STORE
        .get_or_init(|| Arc::new(SignalComputerActionPendingStore::default()))
        .clone()
}
