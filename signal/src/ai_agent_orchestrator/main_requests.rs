//! Resume ordinary owner input independently of the submitting browser.

use super::*;
use crate::{
    agent_run_event_store, agent_session_store::SignalAgentSessionStore, entity::agent_session,
};
use desk_agent_data_store::{entity::agent_main_request, main_request::FrozenRequestInput};
use desk_agent_protocol::ai_agent::MainRequestFailure;
use desk_diagnose_core::future::{phase, send_phase};
use desk_diagnose_core::session::PersistedAgentSession;
use futures_util::{StreamExt, stream};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, TransactionTrait};
use std::{sync::Arc, time::Duration};

mod coordination;
pub(super) use coordination::fail_destination;

const BATCH_SIZE: u64 = 32;
static REQUEST_READY: tokio::sync::Notify = tokio::sync::Notify::const_new();

pub(super) fn wake() {
    REQUEST_READY.notify_one();
}

pub(super) async fn wait_for_scan() {
    tokio::select! {
        () = REQUEST_READY.notified() => {},
        () = tokio::time::sleep(Duration::from_secs(1)) => {},
    }
}

/// How one scan of a queued row ended.
enum Attempt {
    /// Deferred or closed by its own rule, device offline, or handled by a batch.
    NotStarted,
    /// The activation ran; its returned error, if any.
    Ran(Option<AgentError>),
}

pub struct SignalMainRequestExecutor {
    db: DatabaseConnection,
    connections: web::Data<SharedConnectionMap>,
    gate: Arc<crate::ai_agent_gate::AiAgentGate>,
}

impl SignalMainRequestExecutor {
    pub fn new(
        db: DatabaseConnection,
        connections: web::Data<SharedConnectionMap>,
        gate: Arc<crate::ai_agent_gate::AiAgentGate>,
    ) -> Self {
        Self {
            db,
            connections,
            gate,
        }
    }

    pub async fn run(self) {
        tokio::join!(
            phase(|| self.run_requests()),
            phase(|| self.run_adjustments()),
            phase(|| self.run_replies()),
            send_phase(|| self.run_sources()),
        );
    }

    async fn run_sources(&self) {
        let mut cursor = 0;
        let mut routing_cursor = 0;
        loop {
            let (scan, routing) = tokio::join!(
                send_phase(|| crate::issue_event_intake::scan_once(&self.db, &self.gate, cursor)),
                send_phase(|| crate::issue_event_intake::scan_routing_once(
                    &self.db,
                    &self.gate,
                    routing_cursor
                )),
            );
            cursor = scan.unwrap_or_else(|_| {
                log::warn!("[issue-source] durable scan deferred");
                0
            });
            routing_cursor = routing.unwrap_or_else(|_| {
                log::warn!("[issue-source] durable routing deferred");
                0
            });
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn run_replies(&self) {
        loop {
            let token = uuid::Uuid::new_v4().to_string();
            let delivery = if self.gate.is_enabled() {
                crate::issue_replies::deliver_next(&self.db, "local", &token).await
            } else {
                Ok(false)
            };
            if delivery.is_err() {
                log::warn!("[issue-reply] durable delivery deferred");
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn run_adjustments(&self) {
        const CONCURRENCY: usize = 4;
        let mut running = futures_util::stream::FuturesUnordered::new();
        let mut busy = std::collections::BTreeSet::new();
        let mut cursor = 0;
        loop {
            tokio::select! {
                Some(id) = running.next(), if !running.is_empty() => {
                    busy.remove(&id);
                }
                () = main_request::steering::wait_for_scan(), if running.len() < CONCURRENCY => {
                    if !self.gate.is_enabled() { continue; }
                    let Ok(rows) = main_request::steering::next_page(&self.db, cursor, BATCH_SIZE).await else {
                        log::warn!("[main-request] adjustment scan unavailable");
                        continue;
                    };
                    let last_page = rows.len() < BATCH_SIZE as usize;
                    for row in rows {
                        let id = row.id;
                        cursor = id;
                        if busy.insert(id) {
                            running.push(phase(|| async move {
                                if let Err(error) = self.process(row).await {
                                    log::debug!("[main-request] adjustment deferred: {:?}", error.kind);
                                }
                                id
                            }));
                        }
                        if running.len() >= CONCURRENCY { break; }
                    }
                    if last_page && running.len() < CONCURRENCY { cursor = 0; }
                }
            }
        }
    }

    async fn run_requests(&self) {
        let mut cursor = 0;
        loop {
            cursor = match self.scan_once(cursor).await {
                Ok(cursor) => cursor,
                Err(error) => {
                    log::warn!("[main-request] durable scan unavailable: {}", error.message);
                    0
                }
            };
            wait_for_scan().await;
        }
    }

    pub async fn scan_once(&self, cursor: i64) -> Result<i64, AgentError> {
        if !self.gate.is_enabled() {
            return Ok(0);
        }
        let rows = main_request::recovery_heads(&self.db, cursor, BATCH_SIZE)
            .await
            .map_err(|error| error.into_agent_error())?;
        let next = if rows.len() == BATCH_SIZE as usize {
            rows.last().unwrap().id
        } else {
            0
        };
        let mut work =
            stream::iter(rows.into_iter().map(|row| self.process(row))).buffer_unordered(4);
        while let Some(result) = work.next().await {
            if let Err(error) = result {
                log::debug!("[main-request] activation deferred: {:?}", error.kind);
            }
        }
        Ok(next)
    }

    /// A first activation that registered its call token and ended before
    /// native admission, without being cancelled or refused for its source,
    /// is recorded against the scanned row and retried with backoff. Errors
    /// before the registration are retried on the next scan without being
    /// recorded.
    async fn process(&self, row: agent_main_request::Model) -> Result<(), AgentError> {
        let Some(row) = main_request::steering::driver(&self.db, row)
            .await
            .map_err(|e| e.into_agent_error())?
        else {
            return Ok(());
        };
        let owner = crate::control_authorizer::SINGLE_ACCOUNT_USER_ID;
        if row.actor_id != owner.to_string() {
            return Ok(());
        }
        let progress = main_request::tracks_activation(&row)
            .then(|| Arc::new(main_request::ActivationProgress::default()));
        let Some(execution_conversation_id) = phase(|| self.ready(&row)).await? else {
            return Ok(());
        };
        // The attempt owns the request's call token from here; the turn
        // registers the same token while this one is held.
        let call = cancellation::register(
            owner,
            row.steering_head_id.as_ref().unwrap_or(&row.request_id),
        );
        if let Some(progress) = &progress {
            let call = call.clone();
            progress.attach_cancellation(move || call.is_cancelled());
            // Fence the row against a failure record of an earlier attempt.
            let Some(claim) = main_request::claim_activation(&self.db, &row)
                .await
                .map_err(|error| error.into_agent_error())?
            else {
                return Ok(());
            };
            progress.set_claim(claim);
        }
        let (result, unclaimed_reason) = main_request::steering::stream::attempt(
            &row,
            phase(|| self.owned_attempt(row.clone(), execution_conversation_id, progress.clone())),
        )
        .await;
        // Settled while the token is still registered, as the hosts share it.
        let settled =
            phase(|| self.settle(&row, progress.as_deref(), result, unclaimed_reason)).await;
        drop(call);
        settled
    }

    async fn settle(
        &self,
        row: &agent_main_request::Model,
        progress: Option<&main_request::ActivationProgress>,
        result: Result<Attempt, AgentError>,
        unclaimed_reason: MainRequestFailure,
    ) -> Result<(), AgentError> {
        if row.steering_head_id.is_some() && !matches!(result, Ok(Attempt::NotStarted)) {
            let frozen = FrozenRequestInput::decode(row).map_err(|e| e.into_agent_error())?;
            desk_diagnose_core::future::boxed(|| {
                coordination::close_unclaimed(
                    &self.db,
                    row,
                    &row.conversation_id,
                    &frozen.device_id,
                    unclaimed_reason,
                )
            })
            .await?;
        }
        let Some((progress, claim)) = progress
            .filter(|progress| progress.failed())
            .and_then(|progress| Some((progress, progress.claim()?)))
        else {
            return result.map(|_| ());
        };
        let returned = match &result {
            Ok(Attempt::NotStarted) => return Ok(()),
            Ok(Attempt::Ran(error)) => error.as_ref(),
            Err(error) => Some(error),
        };
        let outcome = main_request::record_activation_failure(
            &self.db,
            row,
            claim,
            jiff::Timestamp::now().as_millisecond(),
            progress.error_code(returned),
        )
        .await
        .map_err(|error| error.into_agent_error())?;
        log::warn!(
            "[main-request] activation of {} failed before admission: {:?} {:?}",
            row.request_id,
            outcome,
            returned.map(|error| (&error.kind, error.error_code))
        );
        Ok(())
    }

    async fn owned_attempt(
        &self,
        row: agent_main_request::Model,
        execution_conversation_id: String,
        progress: Option<Arc<main_request::ActivationProgress>>,
    ) -> Result<Attempt, AgentError> {
        let owner = crate::control_authorizer::SINGLE_ACCOUNT_USER_ID;
        let claim = progress
            .as_deref()
            .and_then(main_request::ActivationProgress::claim);
        let frozen = FrozenRequestInput::decode(&row).map_err(|error| error.into_agent_error())?;
        let now_ms = jiff::Timestamp::now().as_millisecond();
        let issue_authority = frozen
            .issue_queue_authority(&self.db, &row.actor_id, now_ms)
            .await
            .map_err(|error| error.into_agent_error())?;
        if issue_authority == main_request::IssueQueueAuthority::Paused {
            main_request::defer_paused_source(&self.db, &row, claim, now_ms)
                .await
                .map_err(|error| error.into_agent_error())?;
            return Ok(Attempt::NotStarted);
        }
        let failure = if main_request::coordination::exhausted(&row) {
            Some(MainRequestFailure::CoordinationExhausted)
        } else if issue_authority == main_request::IssueQueueAuthority::Unavailable
            || !self.targets_authorized(&row, &frozen).await?
            || !phase(|| self.materials_authorized(&row, &frozen, now_ms)).await?
        {
            Some(MainRequestFailure::SourceUnavailable)
        } else {
            None
        };
        if let Some(reason) = failure {
            if row.input_revision.is_none() {
                main_request::fail_unactivated(&self.db, &row, claim, now_ms, reason)
                    .await
                    .map_err(|error| error.into_agent_error())?;
            } else {
                coordination::close_unclaimed(
                    &self.db,
                    &row,
                    &execution_conversation_id,
                    &frozen.device_id,
                    reason,
                )
                .await?;
            }
            return Ok(Attempt::NotStarted);
        }
        let target = if frozen.device_id.is_empty() {
            String::new()
        } else {
            let map = self.connections.read().await;
            let Some(target) = map.current_oss_server(&frozen.device_id).filter(|target| {
                target
                    .model
                    .ai_agent_settings
                    .as_ref()
                    .is_some_and(|settings| settings.enabled)
            }) else {
                return Ok(Attempt::NotStarted);
            };
            target.model.connection_id.clone()
        };
        if row.input_revision.is_none()
            && !main_request::coordination::has_route(&row)
            && phase(|| self.coordinate(&row, &frozen.device_id, owner, claim)).await?
        {
            return Ok(Attempt::NotStarted);
        }
        let request_id = row
            .steering_head_id
            .unwrap_or_else(|| row.request_id.clone());
        let browser = {
            let connections = self.connections.read().await;
            row.reply_connection_id
                .filter(|id| {
                    connections
                        .get(id)
                        .is_some_and(|conn| conn.auth_context.is_browser_user(owner))
                })
                .unwrap_or_default()
        };
        let queue = Box::new(OwnerQueueTurn::Activate {
            request_id: row.request_id,
            conversation_id: row.conversation_id,
            execution_conversation_id,
            destination: frozen.destination,
            issue_source: frozen.issue_source,
            progress,
        });
        let result = compose_turn_with_queue(
            self.connections.clone(),
            self.db.clone(),
            request_id,
            browser,
            target,
            owner,
            frozen.device_id,
            frozen.ask,
            None,
            None,
            None,
            None,
            Some(queue),
            Vec::new(),
        )
        .await;
        Ok(Attempt::Ran(result.err()))
    }

    async fn materials_authorized(
        &self,
        row: &agent_main_request::Model,
        driver: &FrozenRequestInput,
        now_ms: i64,
    ) -> Result<bool, AgentError> {
        let earlier = main_request::steering::earlier_inputs(&self.db, row)
            .await
            .map_err(|error| error.into_agent_error())?;
        for input in std::iter::once(driver).chain(&earlier) {
            if input.authorization_expired(now_ms)
                || !crate::issue_connections::permits_issues(
                    &self.db,
                    &row.actor_id,
                    &input.reads.external_issues,
                )
                .await
                .map_err(|_| {
                    super::transport_error("External connection settings are unavailable")
                })?
                || !crate::agent_run_event_store::explicit_skills_available(
                    &self.db,
                    &row.actor_id,
                    input.issue_source.is_none(),
                    &input.ask.explicit_skills,
                )
                .await?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn targets_authorized(
        &self,
        row: &agent_main_request::Model,
        input: &FrozenRequestInput,
    ) -> Result<bool, AgentError> {
        let references = if input.device_id.is_empty() {
            input
                .targets
                .iter()
                .map(|target| target.device_id.clone())
                .collect::<Vec<_>>()
        } else {
            vec![input.device_id.clone()]
        };
        if references.is_empty() {
            return Ok(true);
        }
        if agent_run_event_store::eligible_request_device_ids(&self.db, &references)
            .await?
            .len()
            != references.len()
        {
            return Ok(false);
        }
        input
            .roster_matches(&self.db, &row.actor_id, &row.conversation_id)
            .await
            .map_err(|error| error.into_agent_error())
    }

    async fn ready(&self, row: &agent_main_request::Model) -> Result<Option<String>, AgentError> {
        let snapshot = agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq(&row.conversation_id))
            .filter(agent_session::Column::ActorId.eq(&row.actor_id))
            .one(&self.db)
            .await
            .map_err(|_| transport_error("queued conversation unavailable"))?;
        let Some(mut snapshot) = snapshot else {
            return Ok(row
                .input_revision
                .is_none()
                .then(|| row.conversation_id.clone()));
        };
        let mut session = PersistedAgentSession::decode_boxed_json(&snapshot.state_json)
            .map_err(|_| transport_error("queued conversation state unavailable"))?;
        let now = desk_agent_data_store::datetime::utc_now();
        let execution = main_request::workbench_execution(&session, row)
            .map_err(|error| error.into_agent_error())?;
        if let Some(execution) = &execution {
            if session.main_stopped || session.has_live_main_coordination(now.timestamp_millis()) {
                return Ok(None);
            }
            if let Some(active) =
                agent_run_event_store::main_requests::active_work_on(&self.db, &session).await?
            {
                if active.lease_deadline.is_none_or(|deadline| deadline < now) {
                    SignalAgentSessionStore::new(self.db.clone())
                        .settle_lapsed_session(&active, now)
                        .await?;
                }
                return Ok(None);
            }
            if row.input_revision.is_none() {
                return Ok(Some(execution.clone()));
            }
            snapshot = agent_session::Entity::find()
                .filter(agent_session::Column::ConversationId.eq(execution))
                .filter(agent_session::Column::ActorId.eq(&row.actor_id))
                .one(&self.db)
                .await
                .map_err(|_| transport_error("queued conversation unavailable"))?
                .ok_or_else(|| transport_error("queued conversation state unavailable"))?;
            session = PersistedAgentSession::decode_boxed_json(&snapshot.state_json)
                .map_err(|_| transport_error("queued conversation state unavailable"))?;
            if session.agent_role.workbench_id() != Some(row.conversation_id.as_str())
                || session.agent_role.workbench_request_id() != Some(row.request_id.as_str())
            {
                return Err(transport_error("queued conversation state unavailable"));
            }
        }
        let execution = execution.unwrap_or_else(|| row.conversation_id.clone());
        if row
            .input_revision
            .is_some_and(|revision| revision < session.input_revision as i64)
        {
            if row.steering_head_id.is_some() {
                return Ok(None);
            }
            main_request::retire_superseded(&self.db, row, now.timestamp_millis())
                .await
                .map_err(|error| error.into_agent_error())?;
            return Ok(None);
        }
        if session.main_stopped || session.has_live_main_coordination(now.timestamp_millis()) {
            return Ok(None);
        }
        if session.turn_state.is_active() {
            if snapshot
                .lease_deadline
                .is_none_or(|deadline| deadline < now)
            {
                SignalAgentSessionStore::new(self.db.clone())
                    .settle_lapsed_session(&snapshot, now)
                    .await?;
            }
            return Ok(None);
        }
        if let Some(revision) = row.input_revision {
            if row.steering_head_id.is_some() && session.execution_state.unknown().is_some() {
                return Ok(None);
            }
            return Ok((revision == session.input_revision as i64).then_some(execution));
        }
        let txn = self
            .db
            .begin()
            .await
            .map_err(|_| transport_error("queued conversation unavailable"))?;
        Ok(
            (!agent_run_event_store::main_requests::slot_held(&txn, &session).await?)
                .then_some(execution),
        )
    }
}
