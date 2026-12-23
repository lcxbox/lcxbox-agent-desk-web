//! Start subagent mailbox turns and main-conversation wakes. Each turn holds
//! only its own conversation's lease.
use super::*;
use crate::agent_subagent_store::{MailboxCandidate, SubAgentStore, SubAgentTurn, WakeCandidate};
use desk_agent_data_store::subagent_store::wake;
use desk_diagnose_core::future::phase;
use std::time::Instant;

impl SignalScheduleExecutor {
    pub(super) async fn run_subagent_tasks(self) {
        let store = SubAgentStore::new(self.db.clone());
        let mut cursor = 0;
        let mut source_cleanup_cursor = 0;
        loop {
            match store
                .withdrawn_scheduled_source_candidates(source_cleanup_cursor, BATCH_SIZE)
                .await
            {
                Ok(rows) => {
                    source_cleanup_cursor = if rows.len() == BATCH_SIZE as usize {
                        rows.last().map_or(0, |row| row.id)
                    } else {
                        0
                    };
                    for row in rows {
                        if let Err(error) = store
                            .close_scheduled_source(
                                &row.root_conversation_id,
                                &row.actor_id,
                                &row.device_id,
                            )
                            .await
                        {
                            log::warn!(
                                "[subagent-executor] withdrawn source {} cleanup unavailable: {}",
                                row.group_id,
                                error
                            );
                        }
                    }
                }
                Err(error) => {
                    source_cleanup_cursor = 0;
                    log::warn!("[subagent-executor] withdrawn source scan unavailable: {error}");
                }
            }
            if self.gate.is_enabled() {
                match store.mailbox_candidates(cursor, BATCH_SIZE).await {
                    Ok((candidates, next)) => {
                        cursor = next.unwrap_or(0);
                        let mut turns =
                            stream::iter(candidates.into_iter().map(|candidate| {
                                phase(|| self.process_mailbox(&store, candidate))
                            }))
                            .buffer_unordered(LOCAL_CONCURRENCY);
                        while turns.next().await.is_some() {}
                    }
                    Err(error) => {
                        cursor = 0;
                        log::warn!("[subagent-executor] mailbox scan unavailable: {error}");
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    pub(super) async fn run_subagent_waits(self) {
        let store = SubAgentStore::new(self.db.clone());
        let mut cursor = wake::WakeCursor::default();
        loop {
            if self.gate.is_enabled() {
                let read_db = self.db.read();
                match phase(|| cursor.next_page(&read_db, BATCH_SIZE)).await {
                    Ok(candidates) => {
                        let mut wakes = stream::iter(
                            candidates
                                .into_iter()
                                .map(|candidate| phase(|| self.process_wake(&store, candidate))),
                        )
                        .buffer_unordered(LOCAL_CONCURRENCY);
                        while wakes.next().await.is_some() {}
                    }
                    Err(error) => {
                        log::warn!("[subagent-executor] wake scan unavailable: {error}");
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// Whether the device a subagent waits for is online with its agent
    /// enabled and ready.
    async fn wait_device_ready(&self, device: &str) -> bool {
        let connections = self.connections.read().await;
        let Some(connection) = connections
            .current_oss_server(device)
            .filter(|connection| !connection.lifecycle.is_retired())
        else {
            return false;
        };
        connection
            .model
            .ai_agent_settings
            .as_ref()
            .is_some_and(|settings| settings.enabled)
            && crate::computer_use_readiness::global_computer_use_readiness_cache()
                .get_fresh(&connection.model.connection_id, jiff::Timestamp::now())
                .is_some()
    }

    async fn process_mailbox(&self, store: &SubAgentStore, candidate: MailboxCandidate) {
        let key = candidate.session.conversation_id.clone();
        if !self.subagent_backoff.is_ready(&key, Instant::now()) {
            return;
        }
        let device_ready = match &candidate.waiting_device {
            Some(device) if !device.is_empty() => self.wait_device_ready(device).await,
            Some(_) => false,
            None => false,
        };
        if !candidate.has_input && !device_ready && candidate.waiting_device.as_deref() != Some("")
        {
            return;
        }
        let succeeded = self
            .drive_subagent(SubAgentTurn::Child {
                session: candidate.session,
                device_ready,
                read_context: candidate.read_context,
            })
            .await;
        if succeeded && let Err(error) = phase(|| store.notice_after_turn(&key, false)).await {
            log::warn!("[subagent-executor] subagent {key} notice unavailable: {error}");
        }
        self.settle_subagent_attempt(&key, succeeded);
    }

    async fn process_wake(&self, store: &SubAgentStore, candidate: WakeCandidate) {
        let key = candidate.root_conversation_id.clone();
        if !self.subagent_backoff.is_ready(&key, Instant::now()) {
            return;
        }
        let session = match phase(|| {
            store.main_session(
                &candidate.root_conversation_id,
                &candidate.actor_id,
                &candidate.device_id,
            )
        })
        .await
        {
            Ok(session) if wake::should_defer(&session) => return,
            Ok(session) => session,
            Err(error) => {
                log::warn!("[subagent-executor] root {key} unavailable: {error}");
                self.settle_subagent_attempt(&key, false);
                return;
            }
        };
        let succeeded = self
            .drive_subagent(SubAgentTurn::MainWake { session })
            .await;
        self.settle_subagent_attempt(&key, succeeded);
    }

    fn settle_subagent_attempt(&self, key: &str, succeeded: bool) {
        if succeeded {
            self.subagent_backoff.record_success(key);
        } else {
            self.subagent_backoff.record_failure(key, Instant::now());
        }
    }

    /// Returns whether this attempt ended without an unresolved failure. A
    /// subagent that ran out of quota tells its main agent.
    async fn drive_subagent(&self, turn: SubAgentTurn) -> bool {
        let conversation_id = turn.session().conversation_id.clone();
        let child = matches!(turn, SubAgentTurn::Child { .. });
        let connections = self.connections.clone();
        let db = self.db.clone();
        let gate = self.gate.clone();
        match owned_task::run(phase(|| async move {
            crate::ai_agent_orchestrator::resume_subagent_turn(connections, db, &gate, turn).await
        }))
        .await
        {
            Ok(Ok(_)) => true,
            Ok(Err(error)) => {
                if child
                    && matches!(
                        desk_diagnose_core::subagent::reservation::CallRejection::from_error(
                            &error
                        ),
                        Some(desk_diagnose_core::subagent::reservation::CallRejection::Budget(_))
                    )
                {
                    let store = SubAgentStore::new(self.db.clone());
                    if let Err(error) =
                        phase(|| store.notice_after_turn(&conversation_id, true)).await
                    {
                        log::warn!(
                            "[subagent-executor] subagent {conversation_id} quota notice unavailable: {error}"
                        );
                    }
                    return true;
                }
                log::warn!(
                    "[subagent-executor] turn {} deferred: {}",
                    conversation_id,
                    error.message
                );
                false
            }
            Err(error) => {
                log::warn!(
                    "[subagent-executor] turn {} interrupted: {}",
                    conversation_id,
                    error
                );
                false
            }
        }
    }
}
