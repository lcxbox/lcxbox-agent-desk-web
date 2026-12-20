//! Start the next planning round of a scheduled run that waits for its
//! subagent tasks, once updates for them arrived. Each round has its own turn
//! id, written to the occurrence and the session together; the occurrence,
//! its budget and its deadline stay the original ones.
use super::{
    CurrentDelegationSourceAuthority, FreshTaskClaim, ScheduleStoreError,
    authority::authority_now,
    lock_delegation_source_authority, lock_run_authority,
    session::{OrgMode, ScheduleHostStores, SessionGuard, SessionKey, SessionPatch, SessionRow},
};
use crate::entity::agent_schedule_run as run;
use desk_diagnose_core::{
    future::boxed,
    session::{PersistedAgentSession, TriggerOrigin, TurnState},
    subagent::{
        creation::CreationEnvelope,
        mailbox::{self, MailboxDirection},
    },
};
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, Set};

// The original rows stay owned across sequential phases of one transaction.
struct ChildrenClaim<R> {
    work: Box<run::Model>,
    row: Box<SessionRow<R>>,
    session: Box<PersistedAgentSession>,
}

// The source and its locked current authority.
struct ChildrenSource {
    source: Box<CreationEnvelope>,
    authority: CurrentDelegationSourceAuthority,
}

/// Caller holds current owner/device and root control. The updates grant no
/// operation and no new occurrence quota.
pub async fn claim_fresh_children_on<C: ConnectionTrait, H: ScheduleHostStores<C>>(
    host: &H,
    txn: &C,
    input: FreshTaskClaim<'_>,
) -> Result<PersistedAgentSession, ScheduleStoreError> {
    if input.owner <= 0 || input.node_id.is_empty() || !(30..=300).contains(&input.lease_seconds) {
        return Err(ScheduleStoreError::Invalid);
    }
    // Each phase runs on the heap in the original transaction and lock order.
    let claim = boxed(|| load_children_claim(host, txn, &input)).await?;
    let source = boxed(|| resolve_children_source(host, txn, &input, &claim)).await?;
    boxed(|| persist_children_claim(host, txn, &input, claim, source)).await
}

async fn load_children_claim<C: ConnectionTrait, H: ScheduleHostStores<C>>(
    host: &H,
    txn: &C,
    input: &FreshTaskClaim<'_>,
) -> Result<Box<ChildrenClaim<H::Row>>, ScheduleStoreError> {
    let work = run::Entity::find()
        .filter(run::Column::RunId.eq(input.run_id))
        .filter(run::Column::OwnerUserId.eq(input.owner))
        .one(txn)
        .await?
        .ok_or(ScheduleStoreError::NotFound)?;
    let row = host
        .find_session(
            txn,
            SessionKey::Conversation {
                conversation: input.run_id,
                actor: None,
                device: None,
            },
            OrgMode::Any,
            false,
        )
        .await?
        .ok_or(ScheduleStoreError::NotFound)?;
    let session = PersistedAgentSession::decode_json(&row.state_json)
        .map_err(|_| ScheduleStoreError::Invalid)?;
    if work.status != "awaiting_children"
        || work.failure_accounted
        || work.finished_at.is_some()
        || work.cancel_requested_at.is_some()
        || work.lease_owner.is_some()
        || work.lease_deadline.is_some()
        || work.attempt != 1
        || work.started_at.is_none()
        || session.actor_id != input.owner.to_string()
        || !row.personal
        || row.actor_id != session.actor_id
        || row.device_id != session.device_id
        || row.version != session.version
        || row.lease_token != session.lease_token as i64
        || row.lease_deadline_ms.is_some()
        || session.turn_state != TurnState::Idle
        || !session.agent_role.is_main()
        || session.trigger_origin != TriggerOrigin::ScheduledTask
        || session.policy_revision != input.policy_revision
        || session.main_stopped
        || session.input_revision != 1
        || session.terminal_error.is_some()
        || session.terminal_permission_request_id.is_some()
        || !session.unclosed_tool_call_ids().is_empty()
        || !session.execution_state.states().is_empty()
        || session
            .permission_requests
            .iter()
            .any(|request| !request.state.is_terminal())
        || session.current_request_id.as_deref() != Some(input.run_id)
        || session.current_turn_id.as_deref() != Some(work.turn_id.as_str())
    {
        return Err(ScheduleStoreError::Conflict);
    }
    Ok(Box::new(ChildrenClaim {
        work: Box::new(work),
        row: Box::new(row),
        session: Box::new(session),
    }))
}

async fn resolve_children_source<C: ConnectionTrait, H: ScheduleHostStores<C>>(
    host: &H,
    txn: &C,
    input: &FreshTaskClaim<'_>,
    claim: &ChildrenClaim<H::Row>,
) -> Result<ChildrenSource, ScheduleStoreError> {
    let ChildrenClaim { work, row, session } = claim;
    let group_id = session
        .delegation_group_id
        .as_deref()
        .ok_or(ScheduleStoreError::Conflict)?;
    let source_row = crate::entity::agent_delegation_group::Entity::find()
        .filter(crate::entity::agent_delegation_group::Column::GroupId.eq(group_id))
        .filter(crate::entity::agent_delegation_group::Column::RootConversationId.eq(input.run_id))
        .one(txn)
        .await?
        .ok_or(ScheduleStoreError::Conflict)?;
    let group = crate::delegation_group::decode_group(&source_row)?;
    if !matches!(&group.source, desk_diagnose_core::subagent::DelegationSource::ScheduledOccurrence {
            schedule_id, occurrence_id,
        } if schedule_id == &work.schedule_id && occurrence_id == input.run_id)
    {
        return Err(ScheduleStoreError::Conflict);
    }
    let source = host.decode_creation(&source_row)?;
    let frozen = source
        .scheduled_source
        .as_ref()
        .ok_or(ScheduleStoreError::Invalid)?;
    let authority =
        lock_delegation_source_authority(txn, input.owner, &session.device_id, frozen).await?;
    // Task -> session lock order agrees with cancellation and native dispatch.
    let locked = host
        .find_session(txn, SessionKey::Id(row.id), OrgMode::Any, true)
        .await?
        .ok_or(ScheduleStoreError::NotFound)?;
    if locked != **row {
        return Err(ScheduleStoreError::Conflict);
    }
    Ok(ChildrenSource {
        source: Box::new(source),
        authority,
    })
}

async fn persist_children_claim<C: ConnectionTrait, H: ScheduleHostStores<C>>(
    host: &H,
    txn: &C,
    input: &FreshTaskClaim<'_>,
    claim: Box<ChildrenClaim<H::Row>>,
    resolved: ChildrenSource,
) -> Result<PersistedAgentSession, ScheduleStoreError> {
    let ChildrenClaim {
        work,
        row,
        mut session,
    } = *claim;
    let ChildrenSource { source, authority } = resolved;
    let frozen = source
        .scheduled_source
        .as_ref()
        .ok_or(ScheduleStoreError::Invalid)?;
    let pending = crate::subagent_store::pending_on(
        txn,
        MailboxDirection::ToMain,
        input.run_id,
        desk_diagnose_core::subagent::MAX_CLAIMED_ENTRIES as u64,
    )
    .await
    .map_err(|_| ScheduleStoreError::Conflict)?;
    let entries = crate::subagent_store::claimed_entries_on(txn, &pending)
        .await
        .map_err(|_| ScheduleStoreError::Conflict)?;
    let entries = mailbox::page(&entries);
    // An explicit wait ends only on a matching update.
    if entries.is_empty()
        || session.subagent_wait.as_ref().is_some_and(|wait| {
            !entries
                .iter()
                .any(|entry| wait.matches_update(entry.payload.content.task_id()))
        })
    {
        return Err(ScheduleStoreError::Conflict);
    }
    let rows = &pending[..entries.len()];
    let now = authority_now(txn).await?;
    let until = now
        .checked_add(i64::from(input.lease_seconds) * 1_000)
        .ok_or(ScheduleStoreError::Invalid)?
        .min(authority.deadline_ms())
        .min(
            frozen
                .deadline_ms()
                .map_err(|_| ScheduleStoreError::Invalid)?,
        );
    if now < authority.verified_at() || until <= now {
        return Err(ScheduleStoreError::Conflict);
    }
    let timestamp = sea_orm::prelude::DateTimeUtc::from_timestamp_millis(now)
        .ok_or(ScheduleStoreError::Invalid)?;
    let epoch = work
        .lease_epoch
        .checked_add(1)
        .ok_or(ScheduleStoreError::Invalid)?;
    // A new planning round has its own turn id, so its model and tool budget
    // keys are new while the occurrence's budget stays the same.
    let turn_id = format!("{}-turn-{epoch}", input.run_id);
    if session.subagent_wait.is_some() {
        desk_diagnose_core::subagent::wait::resolve(
            &mut session,
            desk_diagnose_core::subagent::wait::WaitStatus::Ready,
        )
        .map_err(|_| ScheduleStoreError::Conflict)?;
    }
    session
        .begin_turn(
            &turn_id,
            Some(input.run_id.into()),
            None,
            input.policy_revision,
            input.scope.clone(),
            timestamp.to_rfc3339(),
        )
        .map_err(|_| ScheduleStoreError::Conflict)?;
    session.adopt_trigger(TriggerOrigin::ScheduledTask, &turn_id);
    let first = entries.first().ok_or(ScheduleStoreError::Conflict)?;
    session.append_subagent_notification(
        mailbox::main_notification(&mailbox::claim_message_id(input.run_id, first.id), entries)
            .map_err(|_| ScheduleStoreError::Invalid)?
            .with_turn_id(&turn_id),
    );
    crate::subagent_store::consume_on(txn, rows, &turn_id, now)
        .await
        .map_err(|_| ScheduleStoreError::Conflict)?;
    session.version = row
        .version
        .checked_add(1)
        .ok_or(ScheduleStoreError::Invalid)?;
    session.updated_at = timestamp.to_rfc3339();
    let changed = run::Entity::update_many()
        .set(run::ActiveModel {
            status: Set("running".into()),
            turn_id: Set(turn_id),
            lease_owner: Set(Some(input.node_id.into())),
            lease_epoch: Set(epoch),
            lease_deadline: Set(Some(until)),
            updated_at: Set(now),
            ..Default::default()
        })
        .filter(run::Column::Id.eq(work.id))
        .filter(run::Column::LeaseEpoch.eq(work.lease_epoch))
        .filter(run::Column::Status.eq("awaiting_children"))
        .filter(run::Column::LeaseOwner.is_null())
        .filter(run::Column::CancelRequestedAt.is_null())
        .filter(run::Column::FailureAccounted.eq(false))
        .exec(txn)
        .await?;
    if changed.rows_affected != 1 {
        return Err(ScheduleStoreError::Conflict);
    }
    let projection = crate::session_projection::AgentSessionProjection::from_session(&session);
    let state_json = session
        .encode_json_for_storage()
        .map_err(|_| ScheduleStoreError::Invalid)?;
    let changed = host
        .write_session(
            txn,
            SessionGuard {
                id: Some(row.id),
                version: Some(row.version),
                lease_token: Some(row.lease_token),
                lease_deadline_null: true,
                ..SessionGuard::any()
            },
            SessionPatch {
                state_json: Some(&state_json),
                version: Some(session.version),
                lease_token: Some(session.lease_token as i64),
                lease_deadline_ms: Some(Some(until)),
                updated_at_ms: Some(now),
                turn_state: Some(TurnState::Running.as_str()),
                projection: Some(&projection),
            },
        )
        .await?;
    if changed != 1 {
        return Err(ScheduleStoreError::Conflict);
    }
    let after = lock_run_authority(
        txn,
        input.owner,
        &session.device_id,
        input.run_id,
        input.node_id,
        epoch,
    )
    .await?;
    if after.provenance() != &frozen.provenance {
        return Err(ScheduleStoreError::Conflict);
    }
    crate::snapshot_input::admit(txn, &session, "scheduled_children", &first.id.to_string())
        .await?;
    Ok(*session)
}
