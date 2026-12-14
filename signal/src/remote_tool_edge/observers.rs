use super::*;

pub struct SignalComputerActionObserver {
    pending: Arc<SignalComputerActionPendingStore>,
    store: SignalCapabilityGrantStore,
}

impl SignalComputerActionObserver {
    pub fn new(pending: Arc<SignalComputerActionPendingStore>, db: DatabaseConnection) -> Self {
        Self {
            pending,
            store: SignalCapabilityGrantStore::new(db),
        }
    }
}

impl ComputerActionObserver for SignalComputerActionObserver {
    fn on_computer_action_lifecycle<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            if source.auth_context.auth_kind
                != desk_signal_facade::model::auth_context::AuthKind::TokenAuth
                || source.auth_context.remote_desk_type
                    != desk_signal_facade::model::signal::RemoteDeskTypeEnum::Server
                || model.to_connection_id.is_some()
            {
                return;
            }
            let source_id = source.model.connection_id.as_str();
            match model.signaling_type {
                SignalingType::QueryComputerActionTurn => {
                    if let (Some(query), Some(device)) = (
                        desk_signal_facade::service::computer_turn::query_from_host(source, model),
                        source.client_id.as_deref(),
                    ) {
                        let state = desk_diagnose_core::future::boxed(|| async { self.store.computer_turn_state(device, &query).await }).await
                            .unwrap_or(desk_agent_protocol::computer_turn::ComputerActionTurnState::Unavailable);
                        desk_diagnose_core::future::boxed(|| async {
                            desk_signal_facade::service::computer_turn::reply(
                                source,
                                &model.request_id,
                                query,
                                state,
                            )
                            .await
                        })
                        .await;
                    }
                }
                SignalingType::ComputerActionStateReported => {
                    if !model
                        .response_state
                        .as_ref()
                        .is_some_and(|state| state.is_success())
                    {
                        return;
                    }
                    if let (Some(audience), Ok(state)) = (
                        source.client_id.as_deref(),
                        model.get_data::<ComputerActionStateReport>(),
                    ) && desk_diagnose_core::future::boxed(|| async {
                        self.store
                            .accept_computer_cancel_state(
                                source_id,
                                audience,
                                &model.request_id,
                                &state,
                            )
                            .await
                    })
                    .await
                    .is_err()
                    {
                        log::warn!("[computer-action] rejected inconsistent stop observation");
                    }
                }
                SignalingType::ComputerActionStarted => {
                    if let Ok(started) = model.get_data::<ComputerActionStarted>() {
                        let Some(audience) = source.client_id.as_deref() else {
                            return;
                        };
                        if desk_diagnose_core::future::boxed(|| async {
                            self.store
                                .accept_computer_started(
                                    source_id,
                                    audience,
                                    &model.request_id,
                                    &started,
                                )
                                .await
                        })
                        .await
                        .is_err()
                        {
                            log::warn!(
                                "[computer-action] rejected inconsistent executor acceptance"
                            );
                            return;
                        }
                        let _ = self.pending.note_started(source_id, &started);
                    }
                }
                SignalingType::ComputerActionCompleted => {
                    if let Ok(completed) = model.get_data::<ComputerActionCompleted>() {
                        let Some(audience) = source.client_id.as_deref() else {
                            return;
                        };
                        use crate::capability_grant_store::computer_completion::CompletionObservation;
                        match desk_diagnose_core::future::boxed(|| async {
                            self.store
                                .accept_computer_completion(
                                    source_id,
                                    audience,
                                    &model.request_id,
                                    &completed,
                                )
                                .await
                        })
                        .await
                        {
                            Ok(
                                CompletionObservation::Stored
                                | CompletionObservation::Unknown
                                | CompletionObservation::Duplicate
                                | CompletionObservation::InlineOrLegacy,
                            ) => {
                                let _ = self.pending.complete(source_id, completed);
                            }
                            Ok(CompletionObservation::Stale) => {}
                            Err(_) => {
                                log::warn!("[computer-action] rejected inconsistent completion")
                            }
                        }
                    }
                }
                _ => {}
            }
        })
    }
}

pub struct SignalRemoteToolObserver {
    pending: Arc<SignalRemoteToolPendingStore>,
}

impl SignalRemoteToolObserver {
    pub fn new(pending: Arc<SignalRemoteToolPendingStore>) -> Self {
        Self { pending }
    }
}

impl RemoteToolObserver for SignalRemoteToolObserver {
    fn on_remote_tool_response<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let response = match model.get_data::<RemoteToolResponse>() {
                Ok(response) => response,
                Err(e) => {
                    log::warn!("[ai-agent] malformed remote tool response: {e}");
                    return;
                }
            };
            let source_id = source.model.connection_id.as_str();
            let outcome = match response {
                RemoteToolResponse::Chunk(chunk) => self.pending.accept_chunk(source_id, &chunk),
                RemoteToolResponse::Error(remote_error) => {
                    self.pending
                        .fail(source_id, &remote_error.request_id, remote_error.error)
                }
            };
            if let AcceptOutcome::Rejected(reason) = outcome {
                log::warn!("[ai-agent] dropped remote tool response from {source_id}: {reason}");
            }
        })
    }
}
