//! Immutable permission receipts, independent of current grants and readiness.

use std::collections::{BTreeMap, BTreeSet};

use super::*;
use desk_diagnose_core::dynamic_run::{
    AgentRunEvent, AgentRunEventKind, PermissionDecidedEvent, PermissionDecisionItem,
    PermissionRequestState,
};
use sea_orm::ConnectionTrait;

/// Explicit session subject, independently checked against stored owner/device.
#[derive(Clone, Copy)]
pub struct PermissionDecisionSubject<'a> {
    pub conversation_id: &'a str,
    pub actor_id: &'a str,
    pub device_id: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermissionDecisionOutcome {
    pub state: PermissionRequestState,
    pub newly_recorded: bool,
}

fn invalid() -> AgentError {
    internal("The original permission receipt or subject is inconsistent; refresh the session")
}

pub(super) fn session(
    row: &agent_session::Model,
    run_id: &str,
    actor_id: &str,
    device_id: &str,
) -> Result<Box<PersistedAgentSession>, AgentError> {
    let mut session =
        PersistedAgentSession::decode_boxed_json(&row.state_json).map_err(|_| invalid())?;
    if row.conversation_id != run_id
        || row.actor_id != actor_id
        || row.device_id != device_id
        || session.conversation_id != run_id
        || session.actor_id != actor_id
        || session.device_id != device_id
        || session.surface != AgentSessionSurface::AiAgent
        || row.version < 0
    {
        return Err(invalid());
    }
    session.version = row.version;
    Ok(session)
}

async fn event_row(
    db: &impl ConnectionTrait,
    run_id: &str,
    request_id: &str,
    kind: AgentRunEventKind,
) -> Result<Option<agent_run_event::Model>, AgentError> {
    let mut rows = agent_run_event::Entity::find()
        .filter(agent_run_event::Column::RunId.eq(run_id))
        .filter(agent_run_event::Column::CorrelationId.eq(request_id))
        .filter(agent_run_event::Column::Kind.eq(kind.as_str()))
        .limit(2)
        .all(db)
        .await
        .map_err(|_| internal("permission receipt storage is unavailable"))?;
    if rows.len() > 1 {
        return Err(invalid());
    }
    Ok(rows.pop())
}

#[derive(Clone, Copy)]
struct EventSessionFence<'a> {
    conversation_id: &'a str,
    actor_id: &'a str,
    last_event_seq: u64,
    input_revision: u64,
}

impl<'a> EventSessionFence<'a> {
    fn from_session(session: &'a PersistedAgentSession) -> Self {
        Self {
            conversation_id: &session.conversation_id,
            actor_id: &session.actor_id,
            last_event_seq: session.last_event_seq,
            input_revision: session.input_revision,
        }
    }
}

fn validate_event_with_fence(
    row: &agent_run_event::Model,
    event: &AgentRunEvent,
    fence: EventSessionFence<'_>,
    request_id: &str,
) -> Result<(), AgentError> {
    event.validate().map_err(|_| invalid())?;
    let sources: Vec<String> =
        serde_json::from_str(&row.source_envelope_ids_json).map_err(|_| invalid())?;
    let results: Vec<String> =
        serde_json::from_str(&row.result_envelope_ids_json).map_err(|_| invalid())?;
    let created_at = desk_utils::datetime::parse_rfc3339(&event.created_at)
        .map(desk_agent_data_store::datetime::to_database)
        .map_err(|_| invalid())?;
    if row.event_id != event.event_id
        || row.run_id != fence.conversation_id
        || event.run_id != fence.conversation_id
        || row.actor_id.as_deref() != Some(fence.actor_id)
        || row.kind != event.kind.as_str()
        || row.correlation_id.as_deref() != Some(request_id)
        || event.correlation_id.as_deref() != Some(request_id)
        || row.event_seq != i64::try_from(event.event_seq).map_err(|_| invalid())?
        || row.input_revision != i64::try_from(event.input_revision).map_err(|_| invalid())?
        || row.payload_schema_version != i32::from(AGENT_RUN_EVENT_SCHEMA_VERSION)
        || row.input_seq.is_some()
        || sources != event.source_envelope_ids
        || results != event.result_envelope_ids
        || created_at != row.created_at
        || event.event_seq > fence.last_event_seq
        || event.input_revision > fence.input_revision
    {
        return Err(invalid());
    }
    Ok(())
}

fn validate_requested_row(
    row: &agent_run_event::Model,
    fence: EventSessionFence<'_>,
    request_id: &str,
) -> Result<PermissionRequestedEvent, AgentError> {
    let requested: PermissionRequestedEvent =
        serde_json::from_str(&row.payload_json).map_err(|_| invalid())?;
    requested.validate().map_err(|_| invalid())?;
    validate_event_with_fence(row, &requested.event, fence, request_id)?;
    if requested.request.state != PermissionRequestState::Pending {
        return Err(invalid());
    }
    Ok(requested)
}

pub(super) async fn requested_on(
    db: &impl ConnectionTrait,
    session: &PersistedAgentSession,
    request_id: &str,
) -> Result<PermissionRequestedEvent, AgentError> {
    let row = event_row(
        db,
        &session.conversation_id,
        request_id,
        AgentRunEventKind::PermissionRequested,
    )
    .await?
    .ok_or_else(invalid)?;
    validate_requested_row(&row, EventSessionFence::from_session(session), request_id)
}

pub(super) async fn decided_on(
    db: &impl ConnectionTrait,
    session: &PersistedAgentSession,
    request_id: &str,
) -> Result<Option<PermissionDecidedEvent>, AgentError> {
    let Some(row) = event_row(
        db,
        &session.conversation_id,
        request_id,
        AgentRunEventKind::PermissionDecided,
    )
    .await?
    else {
        return Ok(None);
    };
    let fence = EventSessionFence::from_session(session);
    let event: PermissionDecidedEvent =
        serde_json::from_str(&row.payload_json).map_err(|_| invalid())?;
    event.validate().map_err(|_| invalid())?;
    validate_event_with_fence(&row, &event.event, fence, request_id)?;
    let requested = requested_on(db, session, request_id).await?;
    validate_decision_record_with_fence(&row, fence, &requested, &event)?;
    Ok(Some(event))
}

fn validate_decision_record_with_fence(
    row: &agent_run_event::Model,
    fence: EventSessionFence<'_>,
    original: &PermissionRequestedEvent,
    event: &PermissionDecidedEvent,
) -> Result<(), AgentError> {
    let request_id = original.request.request_id.as_str();
    let mut requested = original.clone();
    if requested.request.input_revision != event.request_input_revision
        || requested.event.event_seq >= event.event.event_seq
        || requested
            .request
            .apply_user_decision(&event.items)
            .map_err(|_| invalid())?
            != event.resulting_state
        || row.event_id
            != stable_event_id(
                "permission-decision",
                &format!(
                    "{}:{}:{}",
                    fence.conversation_id, event.event.event_seq, request_id
                ),
            )
    {
        return Err(invalid());
    }
    Ok(())
}

pub(super) async fn replay_on(
    db: &impl ConnectionTrait,
    session: &PersistedAgentSession,
    request_id: &str,
    decisions: &[PermissionDecisionItem],
) -> Result<Option<PermissionRequestState>, AgentError> {
    let Some(event) = decided_on(db, session, request_id).await? else {
        return Ok(None);
    };
    if decisions.len() != event.items.len()
        || !event.items.iter().all(|item| {
            decisions
                .iter()
                .filter(|other| other.item_id == item.item_id)
                .count()
                == 1
                && decisions.contains(item)
        })
    {
        return Err(invalid());
    }
    Ok(Some(event.resulting_state))
}

impl SignalAgentSessionStore {
    /// Read the validated decision for one owner-scoped request. A missing
    /// receipt conveys no authority to resume or to describe an AI decision.
    pub async fn permission_decision_event(
        &self,
        subject: PermissionDecisionSubject<'_>,
        request_id: &str,
    ) -> Result<Option<PermissionDecidedEvent>, AgentError> {
        let row = find(&self.db, subject.conversation_id)
            .await
            .map_err(|_| invalid())?
            .ok_or_else(invalid)?;
        let session = session(
            &row,
            subject.conversation_id,
            subject.actor_id,
            subject.device_id,
        )?;
        decided_on(&self.db, &session, request_id).await
    }

    /// Batch-read validated permission decisions using the snapshot's already verified fences,
    /// avoiding repeated session deserialization and N+1 event queries.
    pub async fn permission_decision_events_for_snapshot(
        &self,
        subject: PermissionDecisionSubject<'_>,
        last_event_seq: u64,
        input_revision: u64,
        request_ids: &[&str],
    ) -> Result<BTreeMap<String, PermissionDecidedEvent>, AgentError> {
        let unique_ids: Vec<&str> = request_ids
            .iter()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if unique_ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let fence = EventSessionFence {
            conversation_id: subject.conversation_id,
            actor_id: subject.actor_id,
            last_event_seq,
            input_revision,
        };
        let requested_kind = AgentRunEventKind::PermissionRequested.as_str();
        let decided_kind = AgentRunEventKind::PermissionDecided.as_str();
        let rows = agent_run_event::Entity::find()
            .filter(agent_run_event::Column::RunId.eq(subject.conversation_id))
            .filter(
                agent_run_event::Column::CorrelationId
                    .is_in(unique_ids.iter().map(|id| (*id).to_owned())),
            )
            .filter(agent_run_event::Column::Kind.is_in([requested_kind, decided_kind]))
            .all(&self.db.read())
            .await
            .map_err(|_| internal("permission receipt storage is unavailable"))?;

        let mut requested_rows: BTreeMap<String, agent_run_event::Model> = BTreeMap::new();
        let mut decided_rows: BTreeMap<String, agent_run_event::Model> = BTreeMap::new();
        for row in rows {
            let Some(request_id) = row.correlation_id.clone() else {
                return Err(invalid());
            };
            if row.kind == requested_kind {
                if requested_rows.insert(request_id, row).is_some() {
                    return Err(invalid());
                }
            } else if row.kind == decided_kind {
                if decided_rows.insert(request_id, row).is_some() {
                    return Err(invalid());
                }
            } else {
                return Err(invalid());
            }
        }

        let mut decisions = BTreeMap::new();
        for (request_id, row) in decided_rows {
            let event: PermissionDecidedEvent =
                serde_json::from_str(&row.payload_json).map_err(|_| invalid())?;
            event.validate().map_err(|_| invalid())?;
            validate_event_with_fence(&row, &event.event, fence, &request_id)?;
            let req_row = requested_rows.get(&request_id).ok_or_else(invalid)?;
            let requested = validate_requested_row(req_row, fence, &request_id)?;
            validate_decision_record_with_fence(&row, fence, &requested, &event)?;
            decisions.insert(request_id, event);
        }
        Ok(decisions)
    }

    #[cfg(test)]
    /// Current caller/target authorization is the caller's responsibility. This
    /// reads an immutable receipt, not renewed authority or a new resume trigger.
    pub async fn replay_permission_decision(
        &self,
        run_id: &str,
        actor_id: &str,
        device_id: &str,
        request_id: &str,
        decisions: &[PermissionDecisionItem],
    ) -> Result<Option<PermissionRequestState>, AgentError> {
        self.replay_permission_decision_with_expected_request(
            run_id, actor_id, device_id, request_id, decisions, None,
        )
        .await
    }

    pub async fn replay_permission_decision_with_expected_request(
        &self,
        run_id: &str,
        actor_id: &str,
        device_id: &str,
        request_id: &str,
        decisions: &[PermissionDecisionItem],
        expected_run_request_id: Option<&str>,
    ) -> Result<Option<PermissionRequestState>, AgentError> {
        let txn = self.db.begin().await.map_err(|_| invalid())?;
        let row = find(&txn, run_id)
            .await
            .map_err(|_| invalid())?
            .ok_or_else(invalid)?;
        let session = session(&row, run_id, actor_id, device_id)?;
        check_expected_request(&session, expected_run_request_id)?;
        let state = replay_on(&txn, &session, request_id, decisions).await?;
        txn.commit().await.map_err(|_| invalid())?;
        Ok(state)
    }
}

/// This fence is caller intent, never authority derived from a historical run.
pub(super) fn check_expected_request(
    session: &PersistedAgentSession,
    expected: Option<&str>,
) -> Result<(), AgentError> {
    if expected.is_some_and(|expected| {
        expected.is_empty()
            || expected.len() > 256
            || session.current_request_id.as_deref() != Some(expected)
    }) {
        return Err(internal(
            "permission decision no longer matches the displayed run",
        ));
    }
    Ok(())
}
