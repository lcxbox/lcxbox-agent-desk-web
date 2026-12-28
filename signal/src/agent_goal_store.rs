//! SQLite projection and fenced writes for an AI Agent goal.
//!
//! Main-segment mutations lock the session first and commit both rows and the
//! run event together. Independent-call budget updates retain the original
//! owner/root fences without claiming or reactivating a main planning lease.

use crate::config::connection::{DatabaseConnection, DatabaseTransaction};
use crate::entity::{
    agent_attachment as attachment_row, agent_goal_run as goal_row,
    agent_permission_resume as resume_row, agent_run_event, agent_session,
};
use desk_diagnose_core::dynamic_run::{AGENT_RUN_EVENT_SCHEMA_VERSION, AgentRunEventKind};
use desk_diagnose_core::goal::{
    GoalControl, GoalLedgerEvent, GoalOwnerAction, GoalPauseReason, GoalPermissionWake,
    GoalRemovalReason, GoalRun, GoalSegmentEnd, GoalState, GoalUsage, GoalWaitReason,
};
use desk_diagnose_core::seam::ClaimTurnParams;
use desk_diagnose_core::session::{
    AgentSessionSurface, PersistedAgentSession, TriggerOrigin, TurnState,
};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, QueryFilter,
    QueryOrder, QuerySelect, Set,
};

fn invalid() -> DbErr {
    DbErr::Custom("AI Agent goal state is inconsistent".into())
}

fn as_i64(value: u64) -> Result<i64, DbErr> {
    value.try_into().map_err(|_| invalid())
}

async fn active_deadline_cutoff<C: crate::config::ConfigConnection>(
    db: &C,
    now_ms: u64,
) -> Result<i64, DbErr> {
    let policy = crate::goal_budget_policy::read(db).await?;
    as_i64(
        policy
            .limits
            .deadline_ms
            .map_or(0, |duration| now_ms.saturating_sub(duration)),
    )
}

fn project(goal: &GoalRun) -> Result<goal_row::ActiveModel, DbErr> {
    goal.validate().map_err(|_| invalid())?;
    Ok(goal_row::ActiveModel {
        goal_id: Set(goal.goal_id.clone()),
        conversation_id: Set(goal.conversation_id.clone()),
        actor_id: Set(goal.owner_id.clone()),
        device_id: Set(goal.device_id.clone()),
        status: Set(goal.status_code().into()),
        state_json: Set(serde_json::to_string(goal).map_err(|_| invalid())?),
        state_version: Set(as_i64(goal.state_version)?),
        goal_revision: Set(as_i64(goal.goal_revision)?),
        input_revision: Set(as_i64(goal.input_revision)?),
        slice_seq: Set(i32::try_from(goal.slice_seq).map_err(|_| invalid())?),
        lease_epoch: Set(as_i64(goal.lease_epoch)?),
        lease_owner: Set(None),
        lease_deadline: Set(None),
        next_attempt_at: Set(goal.next_attempt_unix_ms.map(as_i64).transpose()?),
        absolute_deadline: Set(as_i64(goal.deadline_unix_ms)?),
        created_at: Set(as_i64(goal.created_at_unix_ms)?),
        updated_at: Set(as_i64(goal.updated_at_unix_ms)?),
        ..Default::default()
    })
}

#[inline(never)]
pub(crate) fn decode_boxed(row: &goal_row::Model) -> Result<Box<GoalRun>, DbErr> {
    let goal: Box<GoalRun> = serde_json::from_str(&row.state_json).map_err(|_| invalid())?;
    goal.validate().map_err(|_| invalid())?;
    if row.goal_id != goal.goal_id
        || row.conversation_id != goal.conversation_id
        || row.actor_id != goal.owner_id
        || row.device_id != goal.device_id
        || row.status != goal.status_code()
        || row.state_version != as_i64(goal.state_version)?
        || row.goal_revision != as_i64(goal.goal_revision)?
        || row.input_revision != as_i64(goal.input_revision)?
        || row.slice_seq != i32::try_from(goal.slice_seq).map_err(|_| invalid())?
        || row.lease_epoch != as_i64(goal.lease_epoch)?
        || row.next_attempt_at != goal.next_attempt_unix_ms.map(as_i64).transpose()?
        || row.absolute_deadline != as_i64(goal.deadline_unix_ms)?
        || row.created_at != as_i64(goal.created_at_unix_ms)?
        || row.updated_at != as_i64(goal.updated_at_unix_ms)?
    {
        return Err(invalid());
    }
    Ok(goal)
}

pub(crate) fn decode(row: &goal_row::Model) -> Result<GoalRun, DbErr> {
    decode_boxed(row).map(|goal| *goal)
}

pub(crate) async fn load_completed_on(
    txn: &DatabaseTransaction,
    goal_id: &str,
    conversation_id: &str,
    actor_id: &str,
    device_id: &str,
) -> Result<GoalRun, DbErr> {
    let row = goal_row::Entity::find()
        .filter(goal_row::Column::GoalId.eq(goal_id))
        .filter(goal_row::Column::ConversationId.eq(conversation_id))
        .filter(goal_row::Column::ActorId.eq(actor_id))
        .filter(goal_row::Column::DeviceId.eq(device_id))
        .filter(goal_row::Column::Status.eq("completed"))
        .one(txn)
        .await?
        .ok_or_else(invalid)?;
    decode(&row)
}

pub(crate) async fn insert_on(txn: &DatabaseTransaction, goal: &GoalRun) -> Result<(), DbErr> {
    project(goal)?.insert(txn).await?;
    Ok(())
}

pub(crate) async fn replace_on(
    txn: &DatabaseTransaction,
    goal: &GoalRun,
    expected_state_version: u64,
    expected_lease_epoch: u64,
    lease_owner: Option<&str>,
    lease_deadline: Option<u64>,
) -> Result<bool, DbErr> {
    let mut next = project(goal)?;
    next.lease_owner = Set(lease_owner.map(str::to_owned));
    next.lease_deadline = Set(lease_deadline.map(as_i64).transpose()?);
    let result = goal_row::Entity::update_many()
        .set(next)
        .filter(goal_row::Column::GoalId.eq(&goal.goal_id))
        .filter(goal_row::Column::StateVersion.eq(as_i64(expected_state_version)?))
        .filter(goal_row::Column::LeaseEpoch.eq(as_i64(expected_lease_epoch)?))
        .exec(txn)
        .await?;
    Ok(result.rows_affected == 1)
}

const TERMINAL_STATUS_CODES: [&str; 3] = ["completed", "failed", "cancelled"];

/// Terminalize every non-terminal goal of a conversation for a system reason,
/// inside the caller's write transaction. A running segment is fenced by the
/// state transition; see [`settle_slice`] for its idempotent late settlement.
pub(crate) async fn cancel_conversation_goals_on(
    txn: &DatabaseTransaction,
    conversation_id: &str,
    reason: GoalRemovalReason,
    now_ms: u64,
) -> Result<Vec<GoalRun>, DbErr> {
    let rows = goal_row::Entity::find()
        .filter(goal_row::Column::ConversationId.eq(conversation_id))
        .filter(goal_row::Column::Status.is_not_in(TERMINAL_STATUS_CODES))
        .order_by_asc(goal_row::Column::Id)
        .all(txn)
        .await?;
    let mut cancelled = Vec::new();
    for row in rows {
        let mut goal = decode(&row)?;
        let previous = (goal.state_version, goal.lease_epoch);
        goal.cancel_for_removal(reason, now_ms)
            .map_err(|_| invalid())?;
        if !replace_on(txn, &goal, previous.0, previous.1, None, None).await? {
            return Err(invalid());
        }
        cancelled.push(goal);
    }
    Ok(cancelled)
}

/// A worker settling a segment whose goal the system already ended receives
/// that terminal goal instead of an error.
async fn settled_by_removal(txn: &DatabaseTransaction, goal_id: &str) -> Result<GoalRun, DbErr> {
    let row = goal_row::Entity::find()
        .filter(goal_row::Column::GoalId.eq(goal_id))
        .one(txn)
        .await?
        .ok_or_else(invalid)?;
    let goal = decode(&row)?;
    let removed = [
        GoalRemovalReason::ConversationRemoved,
        GoalRemovalReason::SubjectRemoved,
        GoalRemovalReason::OwnerDisabled,
        GoalRemovalReason::DeviceUnavailableTimeout,
    ]
    .iter()
    .any(|reason| goal.status_reason.as_deref() == Some(reason.as_str()));
    if goal.state == GoalState::Cancelled && removed {
        Ok(goal)
    } else {
        Err(invalid())
    }
}

pub async fn load_for_subject<C: ConnectionTrait + crate::config::ConfigConnection>(
    db: &C,
    conversation_id: &str,
    actor_id: &str,
    device_id: &str,
) -> Result<Option<GoalRun>, DbErr> {
    let row = goal_row::Entity::find()
        .filter(goal_row::Column::ConversationId.eq(conversation_id))
        .filter(goal_row::Column::ActorId.eq(actor_id))
        .filter(goal_row::Column::DeviceId.eq(device_id))
        .filter(goal_row::Column::Status.is_not_in(["completed", "failed", "cancelled"]))
        .one(db)
        .await?;
    row.as_ref().map(decode).transpose()
}

/// Owner-visible latest goal, including a terminal goal that the user may
/// inspect after the agent has stopped running.
pub async fn load_latest_for_subject<C: ConnectionTrait + crate::config::ConfigConnection>(
    db: &C,
    conversation_id: &str,
    actor_id: &str,
    device_id: &str,
) -> Result<Option<GoalRun>, DbErr> {
    let row = goal_row::Entity::find()
        .filter(goal_row::Column::ConversationId.eq(conversation_id))
        .filter(goal_row::Column::ActorId.eq(actor_id))
        .filter(goal_row::Column::DeviceId.eq(device_id))
        .order_by_desc(goal_row::Column::CreatedAt)
        .order_by_desc(goal_row::Column::Id)
        .one(db)
        .await?;
    row.as_ref().map(decode).transpose()
}

pub async fn load_latest_completed_for_subject(
    db: &DatabaseConnection,
    conversation_id: &str,
    actor_id: &str,
    device_id: &str,
) -> Result<Option<GoalRun>, DbErr> {
    let row = goal_row::Entity::find()
        .filter(goal_row::Column::ConversationId.eq(conversation_id))
        .filter(goal_row::Column::ActorId.eq(actor_id))
        .filter(goal_row::Column::DeviceId.eq(device_id))
        .filter(goal_row::Column::Status.eq("completed"))
        .order_by_desc(goal_row::Column::CreatedAt)
        .order_by_desc(goal_row::Column::Id)
        .one(db)
        .await?;
    row.as_ref().map(decode).transpose()
}

/// Apply an owner action only between segments. The session version and goal
/// state change together, so a concurrent coordinator claim cannot observe a
/// paused or cancelled goal with a still-claimable old conversation state.
#[allow(clippy::too_many_arguments)]
pub async fn apply_owner_action(
    db: &DatabaseConnection,
    conversation_id: &str,
    actor_id: &str,
    device_id: &str,
    goal_id: &str,
    expected_state_version: u64,
    action: GoalOwnerAction,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<Option<GoalRun>, crate::error::DeskSignalError> {
    let now_ms = u64::try_from(now.timestamp_millis()).map_err(|_| invalid())?;
    let txn = crate::db::begin_write(db, agent_session::Entity).await?;
    let history = desk_diagnose_core::future::boxed(|| {
        crate::agent_data_store::native_scope_on(&txn, actor_id, device_id, conversation_id)
    })
    .await?;
    crate::agent_subagent_store::lock_goal_source_on(
        &txn,
        conversation_id,
        actor_id,
        device_id,
        goal_id,
    )
    .await?;
    let Some(session_row) = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq(conversation_id))
        .filter(agent_session::Column::ActorId.eq(actor_id))
        .filter(agent_session::Column::DeviceId.eq(device_id))
        .one(&txn)
        .await?
    else {
        return Ok(None);
    };
    let mut session =
        PersistedAgentSession::decode_json(&session_row.state_json).map_err(|_| invalid())?;
    if !session.agent_role.is_main()
        || session.surface != AgentSessionSurface::AiAgent
        || !(session.turn_state.can_claim() || session.turn_state == TurnState::AwaitingApproval)
        || session_row
            .lease_deadline
            .as_ref()
            .is_some_and(|deadline| deadline >= &now)
    {
        return Ok(None);
    }
    let Some(row) = goal_row::Entity::find()
        .filter(goal_row::Column::GoalId.eq(goal_id))
        .filter(goal_row::Column::ConversationId.eq(conversation_id))
        .filter(goal_row::Column::ActorId.eq(actor_id))
        .filter(goal_row::Column::DeviceId.eq(device_id))
        .one(&txn)
        .await?
    else {
        return Ok(None);
    };
    let mut goal = decode(&row)?;
    if goal.state_version != expected_state_version
        || goal.input_revision != session.input_revision
        || goal.state == GoalState::Running
    {
        return Ok(None);
    }
    if matches!(
        action,
        GoalOwnerAction::Resume | GoalOwnerAction::RetryStalled
    ) && desk_diagnose_core::agent_policy::require_current_policy(session.policy_revision)
        .is_err()
    {
        return Err(crate::error::DeskSignalError::new_custom_error(
            desk_utils::error::DeskErrorCode::PRECONDITION_FAILED,
            "The agent policy changed. Cancel this goal and send it again.",
        ));
    }
    if action == GoalOwnerAction::Resume
        && goal.state == GoalState::Paused(GoalPauseReason::Recovery)
        && (desk_diagnose_core::goal_continuation::unresolved_work(&session)
            || !crate::goal_work::all_tracked_on(&txn, &session).await?
            || session.permission_requests.iter().any(|request| {
                request.state == desk_diagnose_core::dynamic_run::PermissionRequestState::Pending
            }))
    {
        return Ok(None);
    }
    let previous_lease_epoch = goal.lease_epoch;
    goal.apply_budget_policy(&crate::goal_budget_policy::read(&txn).await?)
        .map_err(|_| invalid())?;
    goal.apply_owner_action(action, now_ms)
        .map_err(|_| invalid())?;
    if matches!(action, GoalOwnerAction::Cancel | GoalOwnerAction::Pause) {
        desk_agent_data_store::owner_question::withdraw_goal_on(
            &txn,
            &mut session,
            &goal.goal_id,
            now.timestamp_millis(),
        )
        .await?;
    }
    if action == GoalOwnerAction::Cancel {
        goal.settle_cancelled_input(&mut session);
    }
    let permission_ends = crate::agent_subagent_store::apply_goal_source_on(
        &txn,
        conversation_id,
        actor_id,
        device_id,
        &goal.goal_id,
        goal.state,
        now.timestamp_millis(),
    )
    .await?;
    if action == GoalOwnerAction::Resume {
        if desk_diagnose_core::owner_question::directed_goal_reply(&session).is_some()
            && session
                .owner_question
                .as_ref()
                .and_then(|w| w.goal.as_ref())
                .is_some_and(|g| g.goal_id == goal.goal_id && g.goal_revision == goal.goal_revision)
        {
            desk_diagnose_core::future::send_phase(|| {
                bind_clarified_goal_on(&txn, &mut session, &goal, now.timestamp_millis())
            })
            .await?;
        }
        crate::agent_subagent_store::resume_goal_parent_on(
            &txn,
            &mut session,
            &goal.goal_id,
            now.timestamp_millis(),
        )
        .await?;
    }
    session.last_event_seq = session.last_event_seq.checked_add(1).ok_or_else(invalid)?;
    session.version = session_row.version.checked_add(1).ok_or_else(invalid)?;
    let ledger = GoalLedgerEvent::new(
        &goal,
        AgentRunEventKind::GoalRevised,
        session.last_event_seq,
        now.to_rfc3339(),
    )
    .map_err(|_| invalid())?;
    let projection = crate::agent_session_store::AgentSessionProjection::from_session(&session);
    let changed = crate::agent_session_store::apply_projection_to_update(
        agent_session::Entity::update_many()
            .set(agent_session::ActiveModel {
                state_json: Set(session.encode_json_for_storage().map_err(|_| invalid())?),
                version: Set(session.version),
                updated_at: Set(now),
                ..Default::default()
            })
            .filter(agent_session::Column::Id.eq(session_row.id))
            .filter(agent_session::Column::Version.eq(session_row.version))
            .filter(agent_session::Column::LeaseToken.eq(session_row.lease_token)),
        &projection,
    )
    .exec(&txn)
    .await?;
    if changed.rows_affected != 1
        || !replace_on(
            &txn,
            &goal,
            expected_state_version,
            previous_lease_epoch,
            None,
            None,
        )
        .await?
    {
        return Err(invalid().into());
    }
    agent_run_event::ActiveModel {
        event_id: Set(ledger.event.event_id.clone()),
        run_id: Set(goal.conversation_id.clone()),
        event_seq: Set(as_i64(ledger.event.event_seq)?),
        input_revision: Set(as_i64(goal.input_revision)?),
        kind: Set(ledger.event.kind.as_str().into()),
        correlation_id: Set(Some(goal.goal_id.clone())),
        input_seq: Set(None),
        actor_id: Set(Some(goal.owner_id.clone())),
        source_envelope_ids_json: Set("[]".into()),
        result_envelope_ids_json: Set("[]".into()),
        payload_json: Set(serde_json::to_string(&ledger).map_err(|_| invalid())?),
        payload_schema_version: Set(i32::from(AGENT_RUN_EVENT_SCHEMA_VERSION)),
        created_at: Set(now),
        ..Default::default()
    }
    .insert(&txn)
    .await?;
    if let Some(history) = &history {
        desk_diagnose_core::future::boxed(|| history.capture_on(&txn)).await?;
    }
    txn.commit().await?;
    permission_ends.submit(
        now.timestamp_millis(),
        crate::model_metrics::runtime::submit,
    );
    Ok(Some(goal))
}

/// Route a decided permission through its goal before the ordinary permission
/// resume scanner can claim it. The resume row, goal and session version are
/// fenced in one write transaction; a paused goal is never restarted here.
pub async fn wake_for_permission_decision(
    db: &DatabaseConnection,
    conversation_id: &str,
    actor_id: &str,
    device_id: &str,
    request_id: &str,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<GoalPermissionWake, DbErr> {
    let now_ms = u64::try_from(now.timestamp_millis()).map_err(|_| invalid())?;
    let txn = crate::db::begin_write(db, agent_session::Entity).await?;
    let history = desk_diagnose_core::future::boxed(|| {
        crate::agent_data_store::native_scope_on(&txn, actor_id, device_id, conversation_id)
    })
    .await?;
    let Some(session_row) = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq(conversation_id))
        .filter(agent_session::Column::ActorId.eq(actor_id))
        .filter(agent_session::Column::DeviceId.eq(device_id))
        .one(&txn)
        .await?
    else {
        return Ok(GoalPermissionWake::NoGoal);
    };
    let mut session =
        PersistedAgentSession::decode_json(&session_row.state_json).map_err(|_| invalid())?;
    if !session.agent_role.is_main() || session.surface != AgentSessionSurface::AiAgent {
        return Ok(GoalPermissionWake::NoGoal);
    }
    let Some(goal_record) = goal_row::Entity::find()
        .filter(goal_row::Column::ConversationId.eq(conversation_id))
        .filter(goal_row::Column::ActorId.eq(actor_id))
        .filter(goal_row::Column::DeviceId.eq(device_id))
        .order_by_desc(goal_row::Column::CreatedAt)
        .order_by_desc(goal_row::Column::Id)
        .one(&txn)
        .await?
    else {
        return Ok(GoalPermissionWake::NoGoal);
    };
    let mut goal = decode(&goal_record)?;
    if goal.state.is_terminal()
        && !goal
            .checkpoint
            .as_ref()
            .is_some_and(|checkpoint| checkpoint.evidence_ids.iter().any(|id| id == request_id))
    {
        return Ok(GoalPermissionWake::NoGoal);
    }
    if goal.input_revision != session.input_revision
        || !session.permission_requests.iter().any(|request| {
            request.request_id == request_id && request.input_revision == goal.input_revision
        })
    {
        return Ok(GoalPermissionWake::NoGoal);
    }
    if !session
        .permission_requests
        .iter()
        .any(|request| request.request_id == request_id && request.state.is_terminal())
        || !session.permission_decisions.iter().any(|decision| {
            decision.request_id == request_id && decision.input_revision == goal.input_revision
        })
    {
        return Err(invalid());
    }
    let Some(resume) = resume_row::Entity::find()
        .filter(resume_row::Column::RunId.eq(conversation_id))
        .filter(resume_row::Column::ActorId.eq(actor_id))
        .filter(resume_row::Column::DeviceId.eq(device_id))
        .filter(resume_row::Column::RequestId.eq(request_id))
        .one(&txn)
        .await?
    else {
        return Err(invalid());
    };
    if resume.state == "goal_handled" {
        return Ok(GoalPermissionWake::Held);
    }
    if resume.state != "pending" || resume.input_revision != as_i64(goal.input_revision)? {
        return Ok(GoalPermissionWake::Held);
    }
    if goal.state == GoalState::Running {
        // The decision can arrive before the model segment has atomically
        // settled into waiting_approval. Keep the durable resume pending so
        // the scanner retries after that settlement instead of losing it.
        return Ok(GoalPermissionWake::Held);
    }
    // The goal waits for the request it paused on and, when that request is
    // in an approval group, for the whole group: any member's decision wakes
    // it, but only once every member is decided.
    let waited_group = goal
        .status_reason
        .as_deref()
        .and_then(|waited| {
            session
                .permission_requests
                .iter()
                .find(|request| request.request_id == waited)
        })
        .and_then(|request| request.group.as_ref())
        .map(|group| group.group_id.clone());
    let in_waited_group = waited_group.as_deref().is_some_and(|group_id| {
        session.permission_requests.iter().any(|request| {
            request.request_id == request_id
                && request
                    .group
                    .as_ref()
                    .is_some_and(|group| group.group_id == group_id)
        })
    });
    let waiting_for_this_request = goal.state == GoalState::Waiting(GoalWaitReason::Approval)
        && (goal.status_reason.as_deref() == Some(request_id) || in_waited_group);
    if waiting_for_this_request
        && waited_group
            .as_deref()
            .is_some_and(|group_id| !session.permission_group_settled(group_id))
    {
        // Other cards of the step are still undecided: keep this decision's
        // resume pending until the last one wakes the goal.
        return Ok(GoalPermissionWake::Held);
    }
    if waiting_for_this_request
        && (!session.turn_state.can_claim()
            || session_row
                .lease_deadline
                .is_some_and(|deadline| deadline >= now))
    {
        // The segment has not settled yet. Leave the durable resume pending so
        // its scanner can wake this goal after the lease is released.
        return Ok(GoalPermissionWake::Held);
    }
    let can_wake = waiting_for_this_request;
    let outcome = if can_wake {
        let previous_state_version = goal.state_version;
        let previous_lease_epoch = goal.lease_epoch;
        goal.wake_from(GoalWaitReason::Approval, now_ms)
            .map_err(|_| invalid())?;
        session.last_event_seq = session.last_event_seq.checked_add(1).ok_or_else(invalid)?;
        session.version = session_row.version.checked_add(1).ok_or_else(invalid)?;
        let ledger = GoalLedgerEvent::new(
            &goal,
            AgentRunEventKind::GoalRevised,
            session.last_event_seq,
            now.to_rfc3339(),
        )
        .map_err(|_| invalid())?;
        let projection = crate::agent_session_store::AgentSessionProjection::from_session(&session);
        let changed = crate::agent_session_store::apply_projection_to_update(
            agent_session::Entity::update_many()
                .set(agent_session::ActiveModel {
                    state_json: Set(session.encode_json_for_storage().map_err(|_| invalid())?),
                    version: Set(session.version),
                    updated_at: Set(now),
                    ..Default::default()
                })
                .filter(agent_session::Column::Id.eq(session_row.id))
                .filter(agent_session::Column::Version.eq(session_row.version))
                .filter(agent_session::Column::LeaseToken.eq(session_row.lease_token)),
            &projection,
        )
        .exec(&txn)
        .await?;
        if changed.rows_affected != 1
            || !replace_on(
                &txn,
                &goal,
                previous_state_version,
                previous_lease_epoch,
                None,
                None,
            )
            .await?
        {
            return Err(invalid());
        }
        agent_run_event::ActiveModel {
            event_id: Set(ledger.event.event_id.clone()),
            run_id: Set(goal.conversation_id.clone()),
            event_seq: Set(as_i64(ledger.event.event_seq)?),
            input_revision: Set(as_i64(goal.input_revision)?),
            kind: Set(ledger.event.kind.as_str().into()),
            correlation_id: Set(Some(goal.goal_id.clone())),
            input_seq: Set(None),
            actor_id: Set(Some(goal.owner_id.clone())),
            source_envelope_ids_json: Set("[]".into()),
            result_envelope_ids_json: Set("[]".into()),
            payload_json: Set(serde_json::to_string(&ledger).map_err(|_| invalid())?),
            payload_schema_version: Set(i32::from(AGENT_RUN_EVENT_SCHEMA_VERSION)),
            created_at: Set(now),
            ..Default::default()
        }
        .insert(&txn)
        .await?;
        // The woken goal continues the whole group's step; the other
        // members' resumes are handled with it.
        if let Some(group_id) = &waited_group {
            for member in session.permission_requests.iter().filter(|request| {
                request.request_id != request_id
                    && request
                        .group
                        .as_ref()
                        .is_some_and(|group| &group.group_id == group_id)
            }) {
                resume_row::Entity::update_many()
                    .col_expr(resume_row::Column::State, Expr::value("goal_handled"))
                    .col_expr(
                        resume_row::Column::Version,
                        sea_orm::ExprTrait::add(Expr::col(resume_row::Column::Version), 1),
                    )
                    .col_expr(resume_row::Column::UpdatedAt, Expr::value(now))
                    .filter(resume_row::Column::RunId.eq(&goal.conversation_id))
                    .filter(resume_row::Column::RequestId.eq(&member.request_id))
                    .filter(resume_row::Column::State.eq("pending"))
                    .exec(&txn)
                    .await?;
            }
        }
        GoalPermissionWake::Queued
    } else {
        GoalPermissionWake::Held
    };
    let changed = resume_row::Entity::update_many()
        .col_expr(resume_row::Column::State, Expr::value("goal_handled"))
        .col_expr(
            resume_row::Column::Version,
            Expr::value(resume.version.checked_add(1).ok_or_else(invalid)?),
        )
        .col_expr(resume_row::Column::UpdatedAt, Expr::value(now))
        .filter(resume_row::Column::Id.eq(resume.id))
        .filter(resume_row::Column::Version.eq(resume.version))
        .filter(resume_row::Column::State.eq("pending"))
        .exec(&txn)
        .await?;
    if changed.rows_affected != 1 {
        return Err(invalid());
    }
    if let Some(history) = &history {
        desk_diagnose_core::future::boxed(|| history.capture_on(&txn)).await?;
    }
    txn.commit().await?;
    Ok(outcome)
}

async fn bind_clarified_goal_on(
    txn: &DatabaseTransaction,
    session: &mut PersistedAgentSession,
    goal: &GoalRun,
    now_ms: i64,
) -> Result<(), DbErr> {
    let original = session
        .conversation
        .iter()
        .find(|m| m.message_id == goal.source_message_id)
        .cloned()
        .ok_or_else(invalid)?;
    let targets = session
        .agent_request_targets()
        .ok_or_else(invalid)?
        .to_vec();
    let work = session.agent_role.workbench_request_id().map(str::to_owned);
    desk_diagnose_core::future::send_phase(|| {
        super::agent_subagent_store::initialize_input_group_on(
            txn,
            session,
            original,
            None,
            Some(goal),
            now_ms,
            desk_diagnose_core::subagent::creation::AcceptedOwnerSource {
                targets: &targets,
                main_request_id: work.as_deref(),
            },
        )
    })
    .await?;
    Ok(())
}

/// Wakes the goal whose segment paused on the decided proposal or directory
/// request of `record`, clears the pause and ends the record. `NoGoal` leaves
/// an ordinary conversation to the decision resume.
pub async fn wake_for_decision(
    db: &DatabaseConnection,
    session: &PersistedAgentSession,
    record: &desk_agent_data_store::entity::agent_decision_resume::Model,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<GoalPermissionWake, DbErr> {
    let now_ms = u64::try_from(now.timestamp_millis()).map_err(|_| invalid())?;
    if !session.agent_role.is_main() || session.surface != AgentSessionSurface::AiAgent {
        return Ok(GoalPermissionWake::NoGoal);
    }
    let txn = crate::db::begin_write(db, agent_session::Entity).await?;
    let history = desk_diagnose_core::future::boxed(|| {
        crate::agent_data_store::native_scope_on(
            &txn,
            &record.actor_id,
            &record.device_id,
            &record.conversation_id,
        )
    })
    .await?;
    let Some(session_row) = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq(&record.conversation_id))
        .filter(agent_session::Column::ActorId.eq(&record.actor_id))
        .filter(agent_session::Column::DeviceId.eq(&record.device_id))
        .one(&txn)
        .await?
    else {
        return Ok(GoalPermissionWake::NoGoal);
    };
    let mut session =
        PersistedAgentSession::decode_json(&session_row.state_json).map_err(|_| invalid())?;
    use sea_orm::QueryTrait;
    if i64::try_from(session.input_revision).ok() != Some(record.input_revision) {
        return Ok(GoalPermissionWake::Held);
    }
    let question = record.kind == "owner_question";
    let binding = session
        .owner_question
        .as_ref()
        .filter(|w| w.view.wait_id == record.request_id)
        .and_then(|w| w.goal.as_ref());
    if question && binding.is_none() {
        return Ok(GoalPermissionWake::NoGoal);
    }
    let completed_clarification = record.state == desk_agent_data_store::decision_resume::STARTED
        && desk_diagnose_core::owner_question::finished_goal_clarification(
            &session,
            &record.request_id,
        );
    let wait_reason = if completed_clarification {
        GoalWaitReason::User
    } else if question {
        GoalWaitReason::OwnerQuestion
    } else {
        GoalWaitReason::Approval
    };
    let unavailable = if question {
        GoalPermissionWake::Held
    } else {
        GoalPermissionWake::NoGoal
    };
    let Some(goal_record) = goal_row::Entity::find()
        .filter(goal_row::Column::ConversationId.eq(&record.conversation_id))
        .filter(goal_row::Column::ActorId.eq(&record.actor_id))
        .filter(goal_row::Column::DeviceId.eq(&record.device_id))
        .apply_if(binding.filter(|_| question), |query, source| {
            query.filter(goal_row::Column::GoalId.eq(&source.goal_id))
        })
        .order_by_desc(goal_row::Column::CreatedAt)
        .order_by_desc(goal_row::Column::Id)
        .one(&txn)
        .await?
    else {
        return Ok(unavailable);
    };
    let mut goal = decode(&goal_record)?;
    if binding.filter(|_| question).is_some_and(|b| {
        goal.goal_revision != b.goal_revision
            || goal.slice_seq != b.segment_seq
            || goal.source_message_id != b.source_message_id
    }) || goal.state.is_terminal()
        || goal.input_revision != session.input_revision
    {
        return Ok(unavailable);
    }
    let directed =
        question && desk_diagnose_core::owner_question::directed_goal_reply(&session).is_some();
    if directed
        && !completed_clarification
        && goal.can_propose_revision(session.input_revision).is_ok()
    {
        return Ok(GoalPermissionWake::NoGoal);
    }
    if goal.state == GoalState::Running {
        // The segment may not have settled into waiting yet.
        return Ok(GoalPermissionWake::Held);
    }
    if goal.state != GoalState::Waiting(wait_reason)
        || if completed_clarification {
            goal.can_propose_revision(session.input_revision).is_err()
        } else {
            goal.status_reason.as_deref() != Some(record.request_id.as_str())
        }
    {
        return Ok(unavailable);
    }
    if !session.turn_state.can_claim()
        || session_row
            .lease_deadline
            .is_some_and(|deadline| deadline >= now)
    {
        return Ok(GoalPermissionWake::Held);
    }
    let previous_state_version = goal.state_version;
    let previous_lease_epoch = goal.lease_epoch;
    if directed && !completed_clarification {
        desk_diagnose_core::future::send_phase(|| {
            super::agent_run_event_store::record_goal_reply_on(&txn, &mut session, &mut goal, now)
        })
        .await?;
    } else {
        if completed_clarification {
            desk_diagnose_core::future::send_phase(|| {
                bind_clarified_goal_on(&txn, &mut session, &goal, now.timestamp_millis())
            })
            .await?;
        }
        goal.wake_from(wait_reason, now_ms).map_err(|_| invalid())?;
        session.decision_pause = None;
    }
    session.last_event_seq = session.last_event_seq.checked_add(1).ok_or_else(invalid)?;
    session.version = session_row.version.checked_add(1).ok_or_else(invalid)?;
    let ledger = GoalLedgerEvent::new(
        &goal,
        AgentRunEventKind::GoalRevised,
        session.last_event_seq,
        now.to_rfc3339(),
    )
    .map_err(|_| invalid())?;
    let projection = crate::agent_session_store::AgentSessionProjection::from_session(&session);
    let changed = crate::agent_session_store::apply_projection_to_update(
        agent_session::Entity::update_many()
            .set(agent_session::ActiveModel {
                state_json: Set(session.encode_json_for_storage().map_err(|_| invalid())?),
                version: Set(session.version),
                updated_at: Set(now),
                ..Default::default()
            })
            .filter(agent_session::Column::Id.eq(session_row.id))
            .filter(agent_session::Column::Version.eq(session_row.version))
            .filter(agent_session::Column::LeaseToken.eq(session_row.lease_token)),
        &projection,
    )
    .exec(&txn)
    .await?;
    if changed.rows_affected != 1
        || !replace_on(
            &txn,
            &goal,
            previous_state_version,
            previous_lease_epoch,
            None,
            None,
        )
        .await?
    {
        return Err(invalid());
    }
    agent_run_event::ActiveModel {
        event_id: Set(ledger.event.event_id.clone()),
        run_id: Set(goal.conversation_id.clone()),
        event_seq: Set(as_i64(ledger.event.event_seq)?),
        input_revision: Set(as_i64(goal.input_revision)?),
        kind: Set(ledger.event.kind.as_str().into()),
        correlation_id: Set(Some(goal.goal_id.clone())),
        input_seq: Set(None),
        actor_id: Set(Some(goal.owner_id.clone())),
        source_envelope_ids_json: Set("[]".into()),
        result_envelope_ids_json: Set("[]".into()),
        payload_json: Set(serde_json::to_string(&ledger).map_err(|_| invalid())?),
        payload_schema_version: Set(i32::from(AGENT_RUN_EVENT_SCHEMA_VERSION)),
        created_at: Set(now),
        ..Default::default()
    }
    .insert(&txn)
    .await?;
    if directed && !completed_clarification {
        use desk_agent_data_store::entity::agent_decision_resume as resume;
        let changed = resume::Entity::update_many()
            .col_expr(
                resume::Column::InputRevision,
                sea_orm::sea_query::Expr::value(as_i64(session.input_revision)?),
            )
            .filter(resume::Column::Id.eq(record.id))
            .filter(resume::Column::InputRevision.eq(record.input_revision))
            .filter(resume::Column::State.eq(desk_agent_data_store::decision_resume::PENDING))
            .exec(&txn)
            .await?;
        if changed.rows_affected != 1 {
            return Err(invalid());
        }
    } else if !desk_agent_data_store::decision_resume::transition_on(
        &txn,
        record.id,
        &record.state,
        desk_agent_data_store::decision_resume::DONE,
        now.timestamp_millis(),
    )
    .await
    .map_err(|_| invalid())?
    {
        return Err(invalid());
    }
    if let Some(history) = &history {
        desk_diagnose_core::future::boxed(|| history.capture_on(&txn)).await?;
    }
    txn.commit().await?;
    Ok(if directed && !completed_clarification {
        GoalPermissionWake::Held
    } else {
        GoalPermissionWake::Queued
    })
}

/// Keyset position in the FIFO of runnable goals.
pub type ContinuationCursor = (i64, String);

/// Bounded, durable FIFO scan. A candidate is rechecked and fenced by
/// `claim_slice`; this read by itself never owns a planning turn. `after`
/// resumes behind the previous page so candidates that keep failing cannot
/// occupy every page; callers wrap to `None` after a short page.
pub async fn continuation_candidates(
    db: &DatabaseConnection,
    now_unix_ms: u64,
    limit: u64,
    after: Option<&ContinuationCursor>,
) -> Result<Vec<GoalRun>, DbErr> {
    let now = as_i64(now_unix_ms)?;
    let read_db = db.read();
    let mut query = goal_row::Entity::find()
        .filter(goal_row::Column::Status.eq("queued"))
        .filter(
            goal_row::Column::CreatedAt.gt(active_deadline_cutoff(&read_db, now_unix_ms).await?),
        )
        .filter(
            Condition::any()
                .add(goal_row::Column::NextAttemptAt.is_null())
                .add(goal_row::Column::NextAttemptAt.lte(now)),
        );
    if let Some((updated_at, goal_id)) = after {
        query = query.filter(
            Condition::any()
                .add(goal_row::Column::UpdatedAt.gt(*updated_at))
                .add(
                    Condition::all()
                        .add(goal_row::Column::UpdatedAt.eq(*updated_at))
                        .add(goal_row::Column::GoalId.gt(goal_id.as_str())),
                ),
        );
    }
    let rows = query
        .order_by_asc(goal_row::Column::UpdatedAt)
        .order_by_asc(goal_row::Column::GoalId)
        .limit(limit.min(128))
        .all(&read_db)
        .await?;
    rows.iter().map(decode).collect()
}

/// Device waits have their own due-time queue so offline goals cannot occupy
/// the runnable FIFO indefinitely.
pub async fn waiting_device_candidates(
    db: &DatabaseConnection,
    now_unix_ms: u64,
    limit: u64,
) -> Result<Vec<GoalRun>, DbErr> {
    let now = as_i64(now_unix_ms)?;
    let read_db = db.read();
    let rows = goal_row::Entity::find()
        .filter(goal_row::Column::Status.eq("waiting_device"))
        .filter(
            goal_row::Column::CreatedAt.gt(active_deadline_cutoff(&read_db, now_unix_ms).await?),
        )
        .filter(goal_row::Column::NextAttemptAt.lte(now))
        .order_by_asc(goal_row::Column::NextAttemptAt)
        .order_by_asc(goal_row::Column::Id)
        .limit(limit.min(128))
        .all(&read_db)
        .await?;
    rows.iter().map(decode).collect()
}

pub async fn waiting_model_candidates(
    db: &DatabaseConnection,
    now_unix_ms: u64,
    limit: u64,
) -> Result<Vec<GoalRun>, DbErr> {
    let now = as_i64(now_unix_ms)?;
    let read_db = db.read();
    let rows = goal_row::Entity::find()
        .filter(goal_row::Column::Status.eq("waiting_model"))
        .filter(
            goal_row::Column::CreatedAt.gt(active_deadline_cutoff(&read_db, now_unix_ms).await?),
        )
        .filter(goal_row::Column::NextAttemptAt.lte(now))
        .order_by_asc(goal_row::Column::NextAttemptAt)
        .order_by_asc(goal_row::Column::Id)
        .limit(limit.min(128))
        .all(&read_db)
        .await?;
    rows.iter().map(decode).collect()
}

/// Completed background work is detected from the server-written completion
/// message, then fenced against the goal and session in `scheduler_transition`.
pub async fn waiting_work_candidates(
    db: &DatabaseConnection,
    now_unix_ms: u64,
    limit: u64,
) -> Result<Vec<GoalRun>, DbErr> {
    let read_db = db.read();
    let rows = goal_row::Entity::find()
        .filter(goal_row::Column::Status.eq("waiting_work"))
        .filter(
            goal_row::Column::CreatedAt.gt(active_deadline_cutoff(&read_db, now_unix_ms).await?),
        )
        .filter(
            Condition::any()
                .add(goal_row::Column::NextAttemptAt.is_null())
                .add(goal_row::Column::NextAttemptAt.lte(as_i64(now_unix_ms)?)),
        )
        .order_by_asc(goal_row::Column::NextAttemptAt)
        .order_by_asc(goal_row::Column::UpdatedAt)
        .order_by_asc(goal_row::Column::Id)
        .limit(limit.min(128))
        .all(&read_db)
        .await?;
    rows.iter().map(decode).collect()
}

/// Expired settled goals are terminalized independently of the runnable FIFO.
/// Running slices are left to the lease/orphan reconciler, which must first
/// fence their session and account for any dispatched or unknown work.
pub async fn expire_due(
    db: &DatabaseConnection,
    now: sea_orm::prelude::DateTimeUtc,
    limit: u64,
) -> Result<(), DbErr> {
    let now_ms = u64::try_from(now.timestamp_millis()).map_err(|_| invalid())?;
    let read_db = db.read();
    let policy = crate::goal_budget_policy::read(&read_db).await?;
    let Some(deadline_ms) = policy.limits.deadline_ms else {
        return Ok(());
    };
    let rows = goal_row::Entity::find()
        .filter(goal_row::Column::CreatedAt.lte(as_i64(now_ms.saturating_sub(deadline_ms))?))
        .filter(goal_row::Column::Status.is_not_in(["completed", "failed", "cancelled", "running"]))
        .order_by_asc(goal_row::Column::AbsoluteDeadline)
        .limit(limit.min(128))
        .all(&read_db)
        .await?;
    for row in rows {
        let goal = decode(&row)?;
        if let Err(error) = expire_settled(db, &goal, now).await {
            log::warn!(
                "[ai-agent-goal] failed to expire goal {}: {error}",
                goal.goal_id
            );
        }
    }
    Ok(())
}

async fn expire_settled(
    db: &DatabaseConnection,
    expected: &GoalRun,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<Option<GoalRun>, DbErr> {
    let now_ms = u64::try_from(now.timestamp_millis()).map_err(|_| invalid())?;
    let txn = crate::db::begin_write(db, agent_session::Entity).await?;
    let history = desk_diagnose_core::future::boxed(|| {
        crate::agent_data_store::native_scope_on(
            &txn,
            &expected.owner_id,
            &expected.device_id,
            &expected.conversation_id,
        )
    })
    .await?;
    let Some(row) = goal_row::Entity::find()
        .filter(goal_row::Column::GoalId.eq(&expected.goal_id))
        .one(&txn)
        .await?
    else {
        return Ok(None);
    };
    let mut goal = decode(&row)?;
    goal.apply_budget_policy(&crate::goal_budget_policy::read(&txn).await?)
        .map_err(|_| invalid())?;
    if goal.state_version != expected.state_version
        || goal.state.is_terminal()
        || goal.state == GoalState::Running
        || now_ms < goal.deadline_unix_ms
    {
        return Ok(None);
    }
    let Some(session_row) = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq(&goal.conversation_id))
        .filter(agent_session::Column::ActorId.eq(&goal.owner_id))
        .filter(agent_session::Column::DeviceId.eq(&goal.device_id))
        .one(&txn)
        .await?
    else {
        // The conversation is gone: end the orphan goal.
        let previous = (goal.state_version, goal.lease_epoch);
        goal.cancel_for_removal(GoalRemovalReason::ConversationRemoved, now_ms)
            .map_err(|_| invalid())?;
        if !replace_on(&txn, &goal, previous.0, previous.1, None, None).await? {
            return Err(invalid());
        }
        if let Some(history) = &history {
            desk_diagnose_core::future::boxed(|| history.capture_on(&txn)).await?;
        }
        txn.commit().await?;
        return Ok(Some(goal));
    };
    let mut session =
        PersistedAgentSession::decode_json(&session_row.state_json).map_err(|_| invalid())?;
    if !session.agent_role.is_main()
        || session.surface != AgentSessionSurface::AiAgent
        || session.input_revision != goal.input_revision
        || !(session.turn_state.can_claim() || session.turn_state == TurnState::AwaitingApproval)
        || session_row
            .lease_deadline
            .as_ref()
            .is_some_and(|deadline| deadline >= &now)
    {
        return Ok(None);
    }
    let previous_version = goal.state_version;
    let previous_epoch = goal.lease_epoch;
    goal.fail_expired_settled(now_ms).map_err(|_| invalid())?;
    desk_agent_data_store::owner_question::withdraw_goal_on(
        &txn,
        &mut session,
        &goal.goal_id,
        now.timestamp_millis(),
    )
    .await?;
    session.last_event_seq = session.last_event_seq.checked_add(1).ok_or_else(invalid)?;
    session.version = session_row.version.checked_add(1).ok_or_else(invalid)?;
    session.updated_at = now.to_rfc3339();
    let ledger = GoalLedgerEvent::new(
        &goal,
        AgentRunEventKind::GoalRevised,
        session.last_event_seq,
        now.to_rfc3339(),
    )
    .map_err(|_| invalid())?;
    let projection = crate::agent_session_store::AgentSessionProjection::from_session(&session);
    let changed = crate::agent_session_store::apply_projection_to_update(
        agent_session::Entity::update_many()
            .col_expr(
                agent_session::Column::StateJson,
                Expr::value(session.encode_json_for_storage().map_err(|_| invalid())?),
            )
            .col_expr(agent_session::Column::Version, Expr::value(session.version))
            .col_expr(agent_session::Column::UpdatedAt, Expr::value(now))
            .filter(agent_session::Column::Id.eq(session_row.id))
            .filter(agent_session::Column::Version.eq(session_row.version))
            .filter(agent_session::Column::LeaseToken.eq(session_row.lease_token)),
        &projection,
    )
    .exec(&txn)
    .await?;
    if changed.rows_affected != 1
        || !replace_on(&txn, &goal, previous_version, previous_epoch, None, None).await?
    {
        return Err(invalid());
    }
    agent_run_event::ActiveModel {
        event_id: Set(ledger.event.event_id.clone()),
        run_id: Set(goal.conversation_id.clone()),
        event_seq: Set(as_i64(ledger.event.event_seq)?),
        input_revision: Set(as_i64(goal.input_revision)?),
        kind: Set(ledger.event.kind.as_str().into()),
        correlation_id: Set(Some(goal.goal_id.clone())),
        input_seq: Set(None),
        actor_id: Set(Some(goal.owner_id.clone())),
        source_envelope_ids_json: Set("[]".into()),
        result_envelope_ids_json: Set("[]".into()),
        payload_json: Set(serde_json::to_string(&ledger).map_err(|_| invalid())?),
        payload_schema_version: Set(i32::from(AGENT_RUN_EVENT_SCHEMA_VERSION)),
        created_at: Set(now),
        ..Default::default()
    }
    .insert(&txn)
    .await?;
    if let Some(history) = &history {
        desk_diagnose_core::future::boxed(|| history.capture_on(&txn)).await?;
    }
    txn.commit().await?;
    Ok(Some(goal))
}

/// Change only the scheduler-visible device wait state. The goal, conversation
/// revision and event share one SQLite write transaction.
pub async fn update_device_availability(
    db: &DatabaseConnection,
    expected: &GoalRun,
    available: bool,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<Option<GoalRun>, DbErr> {
    scheduler_transition(db, expected, SchedulerTransition::Device(available), now).await
}

pub async fn wait_for_model(
    db: &DatabaseConnection,
    expected: &GoalRun,
    retry_after_unix_ms: Option<u64>,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<Option<GoalRun>, DbErr> {
    scheduler_transition(
        db,
        expected,
        SchedulerTransition::ModelWait(retry_after_unix_ms),
        now,
    )
    .await
}

pub async fn wake_model_due(
    db: &DatabaseConnection,
    expected: &GoalRun,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<Option<GoalRun>, DbErr> {
    scheduler_transition(db, expected, SchedulerTransition::ModelWake, now).await
}

pub async fn block_model_before_claim(
    db: &DatabaseConnection,
    expected: &GoalRun,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<Option<GoalRun>, DbErr> {
    scheduler_transition(db, expected, SchedulerTransition::ModelBlock, now).await
}

pub async fn wake_for_work_completion(
    db: &DatabaseConnection,
    expected: &GoalRun,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<Option<GoalRun>, DbErr> {
    scheduler_transition(db, expected, SchedulerTransition::WorkWake, now).await
}

pub async fn pause_if_unresolved_work(
    db: &DatabaseConnection,
    expected: &GoalRun,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<Option<GoalRun>, DbErr> {
    scheduler_transition(db, expected, SchedulerTransition::RecoveryPause, now).await
}

/// Pause a queued goal whose next segment cannot start for its current input.
/// Child requests of the goal stop being admitted in the same transaction.
pub async fn pause_for_start_failure(
    db: &DatabaseConnection,
    expected: &GoalRun,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<Option<GoalRun>, DbErr> {
    scheduler_transition(db, expected, SchedulerTransition::StartFailurePause, now).await
}

/// Defer the next start of the exact queued goal a failed start observed.
/// Only the goal row is read and written; a changed goal makes this a no-op.
pub async fn defer_start(
    db: &DatabaseConnection,
    expected: &GoalRun,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<Option<GoalRun>, DbErr> {
    let now_ms = u64::try_from(now.timestamp_millis()).map_err(|_| invalid())?;
    let txn = crate::db::begin_write(db, goal_row::Entity).await?;
    let Some(row) = goal_row::Entity::find()
        .filter(goal_row::Column::GoalId.eq(&expected.goal_id))
        .one(&txn)
        .await?
    else {
        return Ok(None);
    };
    let mut goal = decode(&row)?;
    if !goal.is_observed_queued(expected, now_ms) {
        return Ok(None);
    }
    goal.defer_start(now_ms).map_err(|_| invalid())?;
    let changed = goal_row::Entity::update_many()
        .set(goal_row::ActiveModel {
            state_json: Set(serde_json::to_string(&goal).map_err(|_| invalid())?),
            next_attempt_at: Set(goal.next_attempt_unix_ms.map(as_i64).transpose()?),
            updated_at: Set(as_i64(goal.updated_at_unix_ms)?),
            ..Default::default()
        })
        .filter(goal_row::Column::Id.eq(row.id))
        .filter(goal_row::Column::StateVersion.eq(row.state_version))
        .filter(goal_row::Column::UpdatedAt.eq(row.updated_at))
        .exec(&txn)
        .await?;
    if changed.rows_affected != 1 {
        return Ok(None);
    }
    desk_agent_data_store::agent_view_clock::bump_on(&txn, &expected.conversation_id).await?;
    txn.commit().await?;
    Ok(Some(goal))
}

pub async fn pause_if_goal_context_invalid(
    db: &DatabaseConnection,
    expected: &GoalRun,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<Option<GoalRun>, DbErr> {
    scheduler_transition(db, expected, SchedulerTransition::ContextCheck, now).await
}

async fn attachments_available_on(
    txn: &DatabaseTransaction,
    goal: &GoalRun,
    session: &PersistedAgentSession,
) -> Result<bool, DbErr> {
    let mut required = std::collections::BTreeSet::new();
    required.extend(session.focus_epoch.selected_attachment_ids.iter().cloned());
    if let Some(checkpoint) = &goal.checkpoint {
        required.extend(checkpoint.protected_attachment_ids.iter().cloned());
    }
    if let Some(previous) = &goal.previous_completion {
        required.extend(previous.protected_attachment_ids.iter().cloned());
    }
    if required.is_empty() {
        return Ok(true);
    }
    let available = attachment_row::Entity::find()
        .select_only()
        .column(attachment_row::Column::Id)
        .filter(attachment_row::Column::ConversationId.eq(&goal.conversation_id))
        .filter(attachment_row::Column::ActorId.eq(&goal.owner_id))
        .filter(attachment_row::Column::DeviceId.eq(&goal.device_id))
        .filter(attachment_row::Column::Available.eq(true))
        .filter(attachment_row::Column::Id.is_in(required.iter().cloned()))
        .into_tuple::<String>()
        .all(txn)
        .await?;
    Ok(required.len() == available.len() && available.iter().all(|id| required.contains(id)))
}

#[derive(Clone, Copy)]
enum SchedulerTransition {
    BudgetPause,
    Device(bool),
    ModelWait(Option<u64>),
    ModelWake,
    ModelBlock,
    WorkWake,
    RecoveryPause,
    ContextCheck,
    StartFailurePause,
}

async fn scheduler_transition(
    db: &DatabaseConnection,
    expected: &GoalRun,
    transition: SchedulerTransition,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<Option<GoalRun>, DbErr> {
    let now_ms = u64::try_from(now.timestamp_millis()).map_err(|_| invalid())?;
    let txn = crate::db::begin_write(db, agent_session::Entity).await?;
    let history = desk_diagnose_core::future::boxed(|| {
        crate::agent_data_store::native_scope_on(
            &txn,
            &expected.owner_id,
            &expected.device_id,
            &expected.conversation_id,
        )
    })
    .await?;
    let Some(goal_record) = goal_row::Entity::find()
        .filter(goal_row::Column::GoalId.eq(&expected.goal_id))
        .one(&txn)
        .await?
    else {
        return Ok(None);
    };
    let mut goal = decode(&goal_record)?;
    let policy = crate::goal_budget_policy::read(&txn).await?;
    goal.apply_budget_policy(&policy).map_err(|_| invalid())?;
    if now_ms >= goal.deadline_unix_ms {
        return Ok(None);
    }
    if goal.state_version != expected.state_version
        || goal.input_revision != expected.input_revision
        || goal.goal_revision != expected.goal_revision
        || goal.owner_id != expected.owner_id
        || goal.device_id != expected.device_id
    {
        return Ok(None);
    }
    let Some(session_row) = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq(&goal.conversation_id))
        .one(&txn)
        .await?
    else {
        // An orphan goal can never run again; end it rather than letting it
        // hold the head of the queue.
        if goal.state == GoalState::Running {
            return Ok(None);
        }
        let previous = (goal.state_version, goal.lease_epoch);
        goal.cancel_for_removal(GoalRemovalReason::ConversationRemoved, now_ms)
            .map_err(|_| invalid())?;
        if !replace_on(&txn, &goal, previous.0, previous.1, None, None).await? {
            return Err(invalid());
        }
        if let Some(history) = &history {
            desk_diagnose_core::future::boxed(|| history.capture_on(&txn)).await?;
        }
        txn.commit().await?;
        return Ok(Some(goal));
    };
    let mut session = Box::new(
        PersistedAgentSession::decode_json(&session_row.state_json).map_err(|_| invalid())?,
    );
    if session.actor_id != goal.owner_id
        || session.device_id != goal.device_id
        || session.input_revision != goal.input_revision
        || !session.turn_state.can_claim()
        || session_row
            .lease_deadline
            .is_some_and(|deadline| deadline >= now)
    {
        return Ok(None);
    }
    let previous_state_version = goal.state_version;
    let previous_lease_epoch = goal.lease_epoch;
    let native_event_ids = if goal
        .work_wait
        .as_ref()
        .is_some_and(|wait| goal.status_reason.as_deref() == Some(wait.wait_id.as_str()))
    {
        desk_diagnose_core::future::boxed(|| {
            crate::goal_work::delivered_event_ids_on(&txn, &goal, &session)
        })
        .await?
    } else {
        vec![]
    };
    let subagent_wait_ready = desk_diagnose_core::future::boxed(|| {
        crate::agent_subagent_store::goal_wait_ready_on(&txn, &session, &goal)
    })
    .await?;
    match (goal.state, transition) {
        (GoalState::Waiting(GoalWaitReason::Device), SchedulerTransition::Device(false))
            if goal.device_unavailable_exceeded(policy.device_unavailable_max_ms, now_ms) =>
        {
            goal.cancel_for_removal(GoalRemovalReason::DeviceUnavailableTimeout, now_ms)
        }
        (GoalState::Queued, SchedulerTransition::BudgetPause)
            if !goal.next_slice_budget_available() =>
        {
            goal.pause_settled(GoalPauseReason::Budget, now_ms)
                .and_then(|_| {
                    goal.status_reason = Some("budget_exhausted".into());
                    goal.validate()
                })
        }
        (GoalState::Queued, SchedulerTransition::Device(false)) => goal.wait_for_device(now_ms),
        (GoalState::Waiting(GoalWaitReason::Device), SchedulerTransition::Device(false)) => {
            goal.defer_device_recheck(now_ms)
        }
        (GoalState::Waiting(GoalWaitReason::Device), SchedulerTransition::Device(true)) => {
            goal.wake_from(GoalWaitReason::Device, now_ms)
        }
        (GoalState::Queued, SchedulerTransition::ModelWait(retry_after))
            if goal.is_observed_queued(expected, now_ms) =>
        {
            goal.wait_for_model(now_ms, retry_after)
        }
        (GoalState::Queued, SchedulerTransition::ModelBlock)
            if goal.is_observed_queued(expected, now_ms) =>
        {
            goal.block_model_before_claim(now_ms)
        }
        (GoalState::Waiting(GoalWaitReason::Model), SchedulerTransition::ModelWake)
            if goal.next_attempt_unix_ms.is_some_and(|due| due <= now_ms) =>
        {
            goal.wake_from(GoalWaitReason::Model, now_ms)
        }
        (GoalState::Waiting(GoalWaitReason::Work), SchedulerTransition::WorkWake)
            if goal.work_wait.as_ref().is_some_and(|wait| {
                goal.status_reason.as_deref() == Some(wait.wait_id.as_str())
            }) && desk_diagnose_core::future::boxed(|| {
                crate::goal_work::unresolved_wait_on(&txn, &goal, &session)
            })
            .await? =>
        {
            goal.pause_settled(GoalPauseReason::Recovery, now_ms)
                .and_then(|_| {
                    goal.status_reason = Some("reconcile_interrupted_work".into());
                    goal.validate()
                })
        }
        (GoalState::Waiting(GoalWaitReason::Work), SchedulerTransition::WorkWake)
            if subagent_wait_ready || !native_event_ids.is_empty() =>
        {
            if !native_event_ids.is_empty()
                && let Some(wait) = &mut goal.work_wait
            {
                for event_id in &native_event_ids {
                    session.record_pending_model_event(
                        event_id.clone(),
                        desk_diagnose_core::session::PendingModelEventKind::GoalReadyEvent,
                    );
                }
                wait.ready = true;
                wait.ready_event_ids = native_event_ids;
            }
            goal.wake_from(GoalWaitReason::Work, now_ms)
        }
        (GoalState::Waiting(GoalWaitReason::Work), SchedulerTransition::WorkWake) => {
            goal.defer_work_recheck(now_ms)
        }
        (GoalState::Queued, SchedulerTransition::RecoveryPause)
            if desk_diagnose_core::goal_continuation::unresolved_work(&session)
                || !desk_diagnose_core::future::boxed(|| {
                    crate::goal_work::all_tracked_on(&txn, &session)
                })
                .await? =>
        {
            goal.pause_for_unresolved_work(now_ms)
        }
        (GoalState::Queued, SchedulerTransition::ContextCheck)
            if !desk_diagnose_core::future::boxed(|| {
                attachments_available_on(&txn, &goal, &session)
            })
            .await? =>
        {
            goal.pause_settled(GoalPauseReason::AttachmentMissing, now_ms)
                .and_then(|_| {
                    goal.status_reason = Some("attachment_missing".into());
                    goal.validate()
                })
        }
        (GoalState::Queued, SchedulerTransition::StartFailurePause)
            if goal.is_observed_queued(expected, now_ms) =>
        {
            goal.pause_for_start_failure(now_ms)
        }
        (GoalState::Queued, SchedulerTransition::ContextCheck)
            if desk_diagnose_core::agent_policy::require_current_policy(
                session.policy_revision,
            )
            .is_err() =>
        {
            goal.pause_for_changed_policy(now_ms)
        }
        _ => return Ok(None),
    }
    .map_err(|_| invalid())?;
    let event_seq = session.last_event_seq.checked_add(1).ok_or_else(invalid)?;
    session.last_event_seq = event_seq;
    session.version = session_row.version.checked_add(1).ok_or_else(invalid)?;
    let ledger = GoalLedgerEvent::new(
        &goal,
        AgentRunEventKind::GoalRevised,
        event_seq,
        now.to_rfc3339(),
    )
    .map_err(|_| invalid())?;
    let projection = crate::agent_session_store::AgentSessionProjection::from_session(&session);
    desk_diagnose_core::future::send_phase(|| async {
        let changed = crate::agent_session_store::apply_projection_to_update(
            agent_session::Entity::update_many()
                .set(agent_session::ActiveModel {
                    state_json: Set(session.encode_json_for_storage().map_err(|_| invalid())?),
                    version: Set(session.version),
                    updated_at: Set(now),
                    ..Default::default()
                })
                .filter(agent_session::Column::Id.eq(session_row.id))
                .filter(agent_session::Column::ActorId.eq(&session_row.actor_id))
                .filter(agent_session::Column::DeviceId.eq(&session_row.device_id))
                .filter(agent_session::Column::Version.eq(session_row.version))
                .filter(agent_session::Column::LeaseToken.eq(session_row.lease_token)),
            &projection,
        )
        .exec(&txn)
        .await?;
        if changed.rows_affected != 1
            || !replace_on(
                &txn,
                &goal,
                previous_state_version,
                previous_lease_epoch,
                None,
                None,
            )
            .await?
        {
            return Err(invalid());
        }
        Ok::<(), DbErr>(())
    })
    .await?;
    desk_diagnose_core::future::send_phase(|| async {
        agent_run_event::ActiveModel {
            event_id: Set(ledger.event.event_id.clone()),
            run_id: Set(goal.conversation_id.clone()),
            event_seq: Set(as_i64(event_seq)?),
            input_revision: Set(as_i64(goal.input_revision)?),
            kind: Set(ledger.event.kind.as_str().into()),
            correlation_id: Set(Some(goal.goal_id.clone())),
            input_seq: Set(None),
            actor_id: Set(Some(goal.owner_id.clone())),
            source_envelope_ids_json: Set("[]".into()),
            result_envelope_ids_json: Set("[]".into()),
            payload_json: Set(serde_json::to_string(&ledger).map_err(|_| invalid())?),
            payload_schema_version: Set(i32::from(AGENT_RUN_EVENT_SCHEMA_VERSION)),
            created_at: Set(now),
            ..Default::default()
        }
        .insert(&txn)
        .await?;
        Ok::<(), DbErr>(())
    })
    .await?;
    // A paused source admits no child request until its owner resumes it.
    let permission_ends = if matches!(transition, SchedulerTransition::StartFailurePause) {
        desk_diagnose_core::future::boxed(|| {
            crate::agent_subagent_store::apply_goal_source_on(
                &txn,
                &goal.conversation_id,
                &goal.owner_id,
                &goal.device_id,
                &goal.goal_id,
                goal.state,
                now.timestamp_millis(),
            )
        })
        .await?
    } else {
        Default::default()
    };
    if let Some(history) = &history {
        desk_diagnose_core::future::boxed(|| history.capture_on(&txn)).await?;
    }
    txn.commit().await?;
    permission_ends.submit(
        now.timestamp_millis(),
        crate::model_metrics::runtime::submit,
    );
    Ok(Some(goal))
}

pub async fn load_claimed(
    db: &DatabaseConnection,
    session: &PersistedAgentSession,
) -> Result<GoalRun, DbErr> {
    let segment = session
        .focus_epoch
        .goal_segment
        .as_ref()
        .ok_or_else(invalid)?;
    let row = goal_row::Entity::find()
        .filter(goal_row::Column::GoalId.eq(&segment.goal_id))
        .filter(goal_row::Column::ConversationId.eq(&session.conversation_id))
        .filter(goal_row::Column::ActorId.eq(&session.actor_id))
        .filter(goal_row::Column::DeviceId.eq(&session.device_id))
        .filter(goal_row::Column::Status.eq("running"))
        .one(db)
        .await?
        .ok_or_else(invalid)?;
    let mut goal = decode(&row)?;
    let now_ms = jiff::Timestamp::now().as_millisecond();
    if session.trigger_origin != TriggerOrigin::GoalContinuation
        || goal.input_revision != session.input_revision
        || goal.slice_seq != segment.segment_seq
        || goal.source_message_id != segment.source_message_id
        || goal
            .require_fence(
                session.input_revision,
                segment.goal_revision,
                segment.lease_epoch,
            )
            .is_err()
        || row.lease_owner.is_none()
        || row.lease_deadline.is_none_or(|deadline| deadline < now_ms)
    {
        return Err(invalid());
    }
    goal.apply_budget_policy(&crate::goal_budget_policy::read(db).await?)
        .map_err(|_| invalid())?;
    Ok(goal)
}

enum BudgetMutation {
    Reserve(GoalUsage),
    Settle(GoalUsage),
}

async fn mutate_budget(
    db: &DatabaseConnection,
    session: &PersistedAgentSession,
    identity: &str,
    mutation: BudgetMutation,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<bool, DbErr> {
    let segment = session
        .focus_epoch
        .goal_segment
        .as_ref()
        .ok_or_else(invalid)?;
    let txn = crate::db::begin_write(db, agent_session::Entity).await?;
    let session_row = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq(&session.conversation_id))
        .one(&txn)
        .await?
        .ok_or_else(invalid)?;
    if session_row.lease_token != as_i64(session.lease_token)?
        || session_row
            .lease_deadline
            .is_none_or(|deadline| deadline < now)
    {
        return Err(invalid());
    }
    let goal_record = goal_row::Entity::find()
        .filter(goal_row::Column::GoalId.eq(&segment.goal_id))
        .filter(goal_row::Column::ConversationId.eq(&session.conversation_id))
        .filter(goal_row::Column::ActorId.eq(&session.actor_id))
        .filter(goal_row::Column::DeviceId.eq(&session.device_id))
        .one(&txn)
        .await?
        .ok_or_else(invalid)?;
    let mut goal = decode(&goal_record)?;
    let now_ms = u64::try_from(now.timestamp_millis()).map_err(|_| invalid())?;
    if goal
        .require_fence(
            session.input_revision,
            segment.goal_revision,
            segment.lease_epoch,
        )
        .is_err()
        || goal.slice_seq != segment.segment_seq
        || goal.source_message_id != segment.source_message_id
        || goal_record.lease_owner.is_none()
        || goal_record
            .lease_deadline
            .is_none_or(|deadline| deadline < now.timestamp_millis())
    {
        return Err(invalid());
    }
    let prior_version = goal.state_version;
    let prior_epoch = goal.lease_epoch;
    goal.apply_budget_policy(&crate::goal_budget_policy::read(&txn).await?)
        .map_err(|_| invalid())?;
    let changed = match mutation {
        BudgetMutation::Reserve(delta) => goal.reserve_with_id(identity, delta, now_ms),
        BudgetMutation::Settle(actual) => goal.settle_with_id(identity, actual, now_ms),
    }
    .map_err(|_| invalid())?;
    if !changed {
        return Ok(false);
    }
    if !replace_on(
        &txn,
        &goal,
        prior_version,
        prior_epoch,
        goal_record.lease_owner.as_deref(),
        goal_record
            .lease_deadline
            .map(|value| u64::try_from(value).map_err(|_| invalid()))
            .transpose()?,
    )
    .await?
    {
        return Err(invalid());
    }
    desk_agent_data_store::agent_view_clock::bump_on(&txn, &session.conversation_id).await?;
    txn.commit().await?;
    Ok(true)
}

pub async fn reserve_budget(
    db: &DatabaseConnection,
    session: &PersistedAgentSession,
    identity: &str,
    upper: GoalUsage,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<bool, DbErr> {
    mutate_budget(db, session, identity, BudgetMutation::Reserve(upper), now).await
}

pub async fn settle_budget(
    db: &DatabaseConnection,
    session: &PersistedAgentSession,
    identity: &str,
    actual: GoalUsage,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<bool, DbErr> {
    mutate_budget(db, session, identity, BudgetMutation::Settle(actual), now).await
}

pub struct ClaimedGoalSlice {
    pub goal: GoalRun,
    pub session: PersistedAgentSession,
}

/// Claim both leases in one SQLite write transaction. A busy conversation is
/// left untouched; orphan recovery is performed by the existing session/work
/// reconciler before the coordinator tries another claim.
pub fn claim_slice<'a>(
    db: &'a DatabaseConnection,
    params: &'a ClaimTurnParams,
    expected_goal_id: &'a str,
    expected_state_version: Option<u64>,
    coordinator_id: &'a str,
    // The owner's current model; a continued goal moves to it in this claim.
    model_binding: Option<&'a desk_diagnose_core::goal::GoalModelBinding>,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Option<ClaimedGoalSlice>, DbErr>> + Send + 'a>,
> {
    desk_diagnose_core::future::send_phase(|| async move {
        if params.trigger_origin != TriggerOrigin::GoalContinuation
            || expected_goal_id.is_empty()
            || coordinator_id.is_empty()
        {
            return Err(invalid());
        }
        let now = desk_utils::datetime::parse_rfc3339(&params.now)
            .map(desk_agent_data_store::datetime::to_database)
            .map_err(|_| invalid())?;
        let now_ms = u64::try_from(now.timestamp_millis()).map_err(|_| invalid())?;
        let txn = crate::db::begin_write(db, agent_session::Entity).await?;
        let history = desk_diagnose_core::future::boxed(|| {
            crate::agent_data_store::native_scope_on(
                &txn,
                &params.actor_id,
                &params.device_id,
                &params.conversation_id,
            )
        })
        .await?;
        let Some(mut prepared) = desk_diagnose_core::future::send_phase(|| {
            claim_slice_source_on(&txn, params, expected_goal_id, expected_state_version, now)
        })
        .await?
        else {
            return Ok(None);
        };
        if !desk_diagnose_core::future::send_phase(|| {
            claim_slice_readiness_on(&txn, &mut prepared, now_ms)
        })
        .await?
        {
            return Ok(None);
        }
        let PreparedGoalClaim {
            session_row,
            mut session,
            mut goal,
            original_goal_version: previous_state_version,
            original_goal_epoch: previous_lease_epoch,
        } = *prepared;
        if !goal.next_slice_budget_available() {
            txn.rollback().await?;
            desk_diagnose_core::future::boxed(|| {
                scheduler_transition(db, &goal, SchedulerTransition::BudgetPause, now)
            })
            .await?;
            return Ok(None);
        }
        let begin_turn_wait_ends = desk_diagnose_core::future::send_phase(|| async {
            crate::agent_subagent_store::initialize_goal_group_on(
                &txn,
                &mut session,
                &goal,
                now_ms as i64,
            )
            .await?;
            if let Some(binding) = model_binding {
                goal.rebind_model(binding).map_err(|_| invalid())?;
            }
            let (slice_seq, _) = goal.claim_slice(now_ms).map_err(|_| invalid())?;
            session
                .begin_goal_segment(
                    &goal.goal_id,
                    &goal.source_message_id,
                    slice_seq,
                    goal.goal_revision,
                    goal.lease_epoch,
                )
                .map_err(|_| invalid())?;
            // An approved held call is released, not closed by the new turn: the
            // slice runs it without the model repeating it.
            if let Some(request_id) = session
                .awaiting_permission
                .as_ref()
                .filter(|waiting| match &waiting.group_id {
                    // A step waiting for an approval group continues only once
                    // every card of the group is decided.
                    Some(group_id) => session.permission_group_settled(group_id),
                    None => session.permission_requests.iter().any(|request| {
                        request.request_id == waiting.request_id
                            && matches!(
                                request.state,
                                desk_diagnose_core::dynamic_run::PermissionRequestState::Approved
                                    | desk_diagnose_core::dynamic_run::PermissionRequestState::PartiallyApproved
                                    | desk_diagnose_core::dynamic_run::PermissionRequestState::Denied
                            )
                    }),
                })
                .map(|waiting| waiting.request_id.clone())
            {
                session
                    .release_awaiting_permission(&request_id)
                    .map_err(|_| invalid())?;
            }
            let pre_begin_turn =
                desk_diagnose_core::model_observability::permission::PendingWaitEnds::snapshot_from_markers(
                    &session,
                );
            let closed_in_begin_turn = session
                .begin_turn(
                    params.turn_id.clone(),
                    params.request_id.clone(),
                    params.connection_id.clone(),
                    params.policy_revision,
                    params.current_pdp_scope.clone(),
                    params.now.clone(),
                )
                .map_err(|_| invalid())?;
            session.adopt_trigger(TriggerOrigin::GoalContinuation, &params.turn_id);
            // The segment takes the subagents' updates and ends their wait.
            desk_diagnose_core::future::boxed(|| {
                crate::agent_subagent_store::deliver_to_goal_slice_on(
                    &txn,
                    &mut session,
                    &params.turn_id,
                    now_ms as i64,
                )
            })
            .await?;
            desk_diagnose_core::future::boxed(||desk_agent_data_store::snapshot_input::claim_goal(&txn,&session,&mut goal)).await?;
            session.last_event_seq = session.last_event_seq.checked_add(1).ok_or_else(invalid)?;
            Ok::<_, DbErr>(pre_begin_turn.retain_closed(&closed_in_begin_turn))
        })
        .await?;
        let mut ledger = GoalLedgerEvent::new(
            &goal,
            AgentRunEventKind::GoalSliceClaimed,
            session.last_event_seq,
            params.now.clone(),
        )
        .map_err(|_| invalid())?;
        ledger.bind_claim(&goal, &session).map_err(|_| invalid())?;
        session.version = session_row.version.checked_add(1).ok_or_else(invalid)?;
        let projection = crate::agent_session_store::AgentSessionProjection::from_session(&session);
        let session_state = session.encode_json_for_storage().map_err(|_| invalid())?;
        let deadline = now
            + desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_secs(
                90,
            ));
        desk_diagnose_core::future::send_phase(|| async {
            let changed = crate::agent_session_store::apply_projection_to_update(
                agent_session::Entity::update_many()
                    .set(agent_session::ActiveModel {
                        state_json: Set(session_state),
                        version: Set(session.version),
                        lease_token: Set(as_i64(session.lease_token)?),
                        lease_deadline: Set(Some(deadline)),
                        updated_at: Set(now),
                        ..Default::default()
                    })
                    .filter(agent_session::Column::Id.eq(session_row.id))
                    .filter(agent_session::Column::ActorId.eq(&session_row.actor_id))
                    .filter(agent_session::Column::DeviceId.eq(&session_row.device_id))
                    .filter(agent_session::Column::Version.eq(session_row.version))
                    .filter(agent_session::Column::LeaseToken.eq(session_row.lease_token)),
                &projection,
            )
            .exec(&txn)
            .await?;
            if changed.rows_affected != 1
                || !replace_on(
                    &txn,
                    &goal,
                    previous_state_version,
                    previous_lease_epoch,
                    Some(coordinator_id),
                    Some(u64::try_from(deadline.timestamp_millis()).map_err(|_| invalid())?),
                )
                .await?
            {
                return Err(invalid());
            }
            Ok::<(), DbErr>(())
        })
        .await?;
        desk_diagnose_core::future::send_phase(|| async {
            agent_run_event::ActiveModel {
                event_id: Set(ledger.event.event_id.clone()),
                run_id: Set(goal.conversation_id.clone()),
                event_seq: Set(as_i64(ledger.event.event_seq)?),
                input_revision: Set(as_i64(goal.input_revision)?),
                kind: Set(ledger.event.kind.as_str().into()),
                correlation_id: Set(Some(goal.goal_id.clone())),
                input_seq: Set(None),
                actor_id: Set(Some(goal.owner_id.clone())),
                source_envelope_ids_json: Set("[]".into()),
                result_envelope_ids_json: Set("[]".into()),
                payload_json: Set(serde_json::to_string(&ledger).map_err(|_| invalid())?),
                payload_schema_version: Set(i32::from(AGENT_RUN_EVENT_SCHEMA_VERSION)),
                created_at: Set(now),
                ..Default::default()
            }
            .insert(&txn)
            .await?;
            Ok::<(), DbErr>(())
        })
        .await?;
        if let Some(history) = &history {
            desk_diagnose_core::future::boxed(|| history.capture_on(&txn)).await?;
        }
        txn.commit().await?;
        if !begin_turn_wait_ends.is_empty() {
            begin_turn_wait_ends.submit(
                desk_diagnose_core::model_observability::tool::now_ms(),
                crate::model_metrics::runtime::submit,
            );
        }
        Ok(Some(ClaimedGoalSlice {
            goal,
            session: *session,
        }))
    })
}

struct PreparedGoalClaim {
    session_row: agent_session::Model,
    session: Box<PersistedAgentSession>,
    goal: GoalRun,
    original_goal_version: u64,
    original_goal_epoch: u64,
}

// Each stage borrows the original transaction. Original selectors, complete
// decodes and the final raw-row CAS retain their original order and ownership.
async fn claim_slice_source_on(
    txn: &DatabaseTransaction,
    params: &ClaimTurnParams,
    expected_goal_id: &str,
    expected_state_version: Option<u64>,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<Option<Box<PreparedGoalClaim>>, DbErr> {
    let Some(session_row) = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq(&params.conversation_id))
        .filter(agent_session::Column::ActorId.eq(&params.actor_id))
        .filter(agent_session::Column::DeviceId.eq(&params.device_id))
        .one(txn)
        .await?
    else {
        return Ok(None);
    };
    let session = Box::new(
        PersistedAgentSession::decode_json(&session_row.state_json).map_err(|_| invalid())?,
    );
    if !session.agent_role.is_main()
        || session.surface != AgentSessionSurface::AiAgent
        || !session.turn_state.can_claim()
        || desk_diagnose_core::goal_continuation::unresolved_work(&session)
        || desk_diagnose_core::goal_continuation::pending_approval(&session)
        || !desk_diagnose_core::future::boxed(|| crate::goal_work::all_tracked_on(txn, &session))
            .await?
        // A scheduled run holds the conversation until it settles.
        || session.scheduled_request.is_some()
        || session_row
            .lease_deadline
            .as_ref()
            .is_some_and(|deadline| deadline >= &now)
    {
        return Ok(None);
    }
    let Some(row) = goal_row::Entity::find()
        .filter(goal_row::Column::GoalId.eq(expected_goal_id))
        .filter(goal_row::Column::ConversationId.eq(&params.conversation_id))
        .filter(goal_row::Column::Status.eq("queued"))
        .one(txn)
        .await?
    else {
        return Ok(None);
    };
    let goal = decode(&row)?;
    desk_diagnose_core::agent_policy::validate_goal_claim(&session, &goal, params)
        .map_err(|_| invalid())?;
    if expected_state_version.is_some_and(|version| goal.state_version != version) {
        return Ok(None);
    }
    if goal.owner_id != params.actor_id
        || goal.device_id != params.device_id
        || goal.input_revision != session.input_revision
    {
        return Err(invalid());
    }
    Ok(Some(Box::new(PreparedGoalClaim {
        original_goal_version: goal.state_version,
        original_goal_epoch: goal.lease_epoch,
        session_row,
        session,
        goal,
    })))
}

async fn claim_slice_readiness_on(
    txn: &DatabaseTransaction,
    prepared: &mut PreparedGoalClaim,
    now_ms: u64,
) -> Result<bool, DbErr> {
    let session = &prepared.session;
    let goal = &mut prepared.goal;
    if !desk_diagnose_core::future::boxed(|| attachments_available_on(txn, goal, session)).await? {
        return Ok(false);
    }
    if goal_row::Entity::find()
        .filter(goal_row::Column::Status.eq("running"))
        .filter(
            Condition::any()
                .add(goal_row::Column::ActorId.eq(&goal.owner_id))
                .add(goal_row::Column::DeviceId.eq(&goal.device_id)),
        )
        .one(txn)
        .await?
        .is_some()
    {
        return Ok(false);
    }
    goal.apply_budget_policy(&crate::goal_budget_policy::read(txn).await?)
        .map_err(|_| invalid())?;
    Ok(now_ms < goal.deadline_unix_ms)
}

/// Renew the goal and session deadlines together. `None` means this is an
/// ordinary turn; `Some(false)` means a goal turn lost its fence and the caller
/// must stop using the claimed session.
pub async fn heartbeat_goal_if_running(
    db: &DatabaseConnection,
    conversation_id: &str,
    session_lease_token: u64,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<Option<bool>, DbErr> {
    let running = goal_row::Entity::find()
        .filter(goal_row::Column::ConversationId.eq(conversation_id))
        .filter(goal_row::Column::Status.eq("running"))
        .one(db)
        .await?;
    if running.is_none() {
        return Ok(None);
    }
    let txn = crate::db::begin_write(db, agent_session::Entity).await?;
    let Some(goal_record) = goal_row::Entity::find()
        .filter(goal_row::Column::ConversationId.eq(conversation_id))
        .filter(goal_row::Column::Status.eq("running"))
        .one(&txn)
        .await?
    else {
        return Ok(Some(false));
    };
    let goal = decode(&goal_record)?;
    let Some(session_row) = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq(conversation_id))
        .one(&txn)
        .await?
    else {
        return Ok(Some(false));
    };
    let session =
        PersistedAgentSession::decode_json(&session_row.state_json).map_err(|_| invalid())?;
    if session_row.lease_token != as_i64(session_lease_token)?
        || !session.turn_state.is_active()
        || session
            .focus_epoch
            .goal_segment
            .as_ref()
            .is_none_or(|segment| {
                segment.goal_id != goal.goal_id
                    || segment.segment_seq != goal.slice_seq
                    || segment.source_message_id != goal.source_message_id
                    || segment.goal_revision != goal.goal_revision
                    || segment.lease_epoch != goal.lease_epoch
            })
        || goal_record.lease_owner.is_none()
        || goal_record.lease_deadline.is_none()
        || goal_record.lease_epoch != as_i64(goal.lease_epoch)?
    {
        return Ok(Some(false));
    }
    let deadline = now
        + desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_secs(90));
    let deadline_ms = as_i64(u64::try_from(deadline.timestamp_millis()).map_err(|_| invalid())?)?;
    let session_changed = agent_session::Entity::update_many()
        .col_expr(
            agent_session::Column::LeaseDeadline,
            Expr::value(Some(deadline)),
        )
        .filter(agent_session::Column::Id.eq(session_row.id))
        .filter(agent_session::Column::LeaseToken.eq(as_i64(session_lease_token)?))
        .exec(&txn)
        .await?;
    let goal_changed = goal_row::Entity::update_many()
        .col_expr(
            goal_row::Column::LeaseDeadline,
            Expr::value(Some(deadline_ms)),
        )
        .filter(goal_row::Column::GoalId.eq(&goal.goal_id))
        .filter(goal_row::Column::StateVersion.eq(as_i64(goal.state_version)?))
        .filter(goal_row::Column::LeaseEpoch.eq(as_i64(goal.lease_epoch)?))
        .filter(
            goal_row::Column::LeaseOwner.eq(goal_record.lease_owner.as_deref().unwrap_or_default()),
        )
        .filter(goal_row::Column::Status.eq("running"))
        .exec(&txn)
        .await?;
    if session_changed.rows_affected != 1 || goal_changed.rows_affected != 1 {
        return Ok(Some(false));
    }
    txn.commit().await?;
    Ok(Some(true))
}

fn no_pending_work(session: &PersistedAgentSession) -> bool {
    use desk_diagnose_core::dynamic_run::PermissionRequestState;
    session.unclosed_tool_call_ids().is_empty()
        && session.execution_state.awaited_tasks().is_empty()
        && !session.execution_state.has_unresolved_outcome()
        && !session
            .permission_requests
            .iter()
            .any(|request| request.state == PermissionRequestState::Pending)
}

fn control_has_required_fact(session: &PersistedAgentSession, control: &GoalControl) -> bool {
    use desk_diagnose_core::dynamic_run::PermissionRequestState;
    match control {
        GoalControl::Wait {
            reason: GoalWaitReason::OwnerQuestion,
            reference_id,
        } => session.owner_question.as_ref().is_some_and(|wait| {
            wait.view.wait_id == *reference_id
                && wait.goal.is_some()
                && wait.goal == session.focus_epoch.goal_segment
        }),
        GoalControl::Wait {
            reason: GoalWaitReason::Approval,
            reference_id,
        } => session.permission_requests.iter().any(|request| {
            request.request_id == *reference_id && request.state == PermissionRequestState::Pending
        }),
        GoalControl::Wait {
            reason: GoalWaitReason::Work,
            reference_id,
        } => {
            session
                .execution_state
                .awaited_tasks()
                .iter()
                .any(|task| task.action_request_id == *reference_id)
                || session
                    .subagent_wait
                    .as_ref()
                    .is_some_and(|wait| wait.wait_id == *reference_id && wait.validate().is_ok())
        }
        GoalControl::WaitForWork { wait, .. } => {
            wait.control_revision == session.control_revision
                && wait.input_revision == session.input_revision
                && wait.validate().is_ok()
        }
        GoalControl::Complete { .. } => no_pending_work(session) && session.subagent_wait.is_none(),
        _ => true,
    }
}

/// Commit the end of one segment, its session transition, and its ledger event
/// in one SQLite transaction. The caller has already closed the in-memory turn
/// and passes server-derived progress, never the model's self-assessment.
pub async fn settle_slice(
    db: &DatabaseConnection,
    session: &mut PersistedAgentSession,
    end: &GoalSegmentEnd,
    result_fingerprints: &[String],
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<GoalRun, DbErr> {
    let mut updated = session.clone_boxed();
    let goal = desk_diagnose_core::future::send_phase(|| {
        settle_slice_afterimage(db, &mut updated, end, result_fingerprints, now)
    })
    .await?;
    *session = *updated;
    Ok(goal)
}

async fn settle_slice_afterimage(
    db: &DatabaseConnection,
    session: &mut PersistedAgentSession,
    end: &GoalSegmentEnd,
    result_fingerprints: &[String],
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<GoalRun, DbErr> {
    let segment = session
        .focus_epoch
        .goal_segment
        .as_ref()
        .ok_or_else(invalid)?
        .clone();
    if session.trigger_origin != TriggerOrigin::GoalContinuation
        || !session.turn_state.is_settled()
        || matches!(end, GoalSegmentEnd::Control(control) if !control_has_required_fact(session, control))
    {
        return Err(invalid());
    }
    let txn = crate::db::begin_write(db, agent_session::Entity).await?;
    let history = desk_diagnose_core::future::boxed(|| {
        crate::agent_data_store::native_scope_on(
            &txn,
            &session.actor_id,
            &session.device_id,
            &session.conversation_id,
        )
    })
    .await?;

    let Some(session_row) = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq(&session.conversation_id))
        .one(&txn)
        .await?
    else {
        return settled_by_removal(&txn, &segment.goal_id).await;
    };
    if let Ok(goal) = settled_by_removal(&txn, &segment.goal_id).await {
        return Ok(goal);
    }
    desk_diagnose_core::future::send_phase(|| {
        validate_slice_session_on(&txn, session, &session_row, &segment, now)
    })
    .await?;
    let goal_record = goal_row::Entity::find()
        .filter(goal_row::Column::GoalId.eq(&segment.goal_id))
        .one(&txn)
        .await?
        .ok_or_else(invalid)?;
    let mut goal = decode(&goal_record)?;
    let now_ms = u64::try_from(now.timestamp_millis()).map_err(|_| invalid())?;
    let now_ms_i64 = as_i64(now_ms)?;
    if goal.conversation_id != session.conversation_id
        || goal_record.lease_owner.is_none()
        || goal_record
            .lease_deadline
            .is_none_or(|deadline| deadline < now_ms_i64)
        || goal.slice_seq != segment.segment_seq
        || goal.source_message_id != segment.source_message_id
        || goal
            .require_fence(
                session.input_revision,
                segment.goal_revision,
                segment.lease_epoch,
            )
            .is_err()
    {
        return Err(invalid());
    }

    let previous_state_version = goal.state_version;
    let previous_lease_epoch = goal.lease_epoch;
    goal.apply_budget_policy(&crate::goal_budget_policy::read(&txn).await?)
        .map_err(|_| invalid())?;
    let progressed = goal
        .observe_result_fingerprints(result_fingerprints)
        .map_err(|_| invalid())?;
    if let GoalSegmentEnd::Control(GoalControl::WaitForWork { wait, .. }) = end {
        crate::goal_work::validate_wait_on(&txn, &goal, session, wait).await?;
    } else if matches!(end, GoalSegmentEnd::Control(_))
        && goal.work_wait.as_ref().is_some_and(|wait| wait.ready)
    {
        goal.work_wait = None;
    }
    let event_seq = session.last_event_seq.checked_add(1).ok_or_else(invalid)?;
    match end {
        GoalSegmentEnd::Yield => goal.finish_slice(
            session.input_revision,
            segment.goal_revision,
            segment.lease_epoch,
            &GoalControl::Continue {
                progress: "Planning segment yielded at its step limit".into(),
                next_step: "Continue the approved goal".into(),
            },
            progressed,
            no_pending_work(session),
            event_seq,
            session.focus_epoch.selected_attachment_ids.clone(),
            now_ms,
        ),
        GoalSegmentEnd::Control(control) => goal.finish_slice(
            session.input_revision,
            segment.goal_revision,
            segment.lease_epoch,
            control,
            progressed,
            no_pending_work(session),
            event_seq,
            session.focus_epoch.selected_attachment_ids.clone(),
            now_ms,
        ),
        GoalSegmentEnd::Pause(reason) => goal.finish_paused_slice(
            session.input_revision,
            segment.goal_revision,
            segment.lease_epoch,
            *reason,
            event_seq,
            session.focus_epoch.selected_attachment_ids.clone(),
            now_ms,
        ),
        GoalSegmentEnd::AdmissionRejected(reason) => goal.finish_admission_rejected_slice(
            session.input_revision,
            segment.goal_revision,
            segment.lease_epoch,
            *reason,
            event_seq,
            session.focus_epoch.selected_attachment_ids.clone(),
            now_ms,
        ),
        GoalSegmentEnd::WaitForModel {
            retry_after_unix_ms,
        } => goal.finish_model_wait_slice(
            session.input_revision,
            segment.goal_revision,
            segment.lease_epoch,
            *retry_after_unix_ms,
            event_seq,
            session.focus_epoch.selected_attachment_ids.clone(),
            now_ms,
        ),
        GoalSegmentEnd::BlockModel => goal.finish_blocked_model_slice(
            session.input_revision,
            segment.goal_revision,
            segment.lease_epoch,
            event_seq,
            session.focus_epoch.selected_attachment_ids.clone(),
            now_ms,
        ),
    }
    .map_err(|_| invalid())?;
    // A control's checkpoint repeats that output's arguments; a yield's is
    // fixed server text.
    match end {
        GoalSegmentEnd::Yield
        | GoalSegmentEnd::Control(GoalControl::Wait {
            reason: GoalWaitReason::OwnerQuestion,
            ..
        }) => {
            goal.text_sources.checkpoint = desk_diagnose_core::goal::CheckpointSource::Server;
        }
        GoalSegmentEnd::Control(_) => {
            if let Some(source) = match desk_diagnose_core::goal::latest_call_output(
                &session.conversation,
                desk_agent_protocol::tool_names::GOAL_CONTROL,
            ) {
                Some(output) => crate::schedule_store::ScheduleStore::model_output_source_on(
                    &txn, session, output,
                )
                .await
                .ok()
                .flatten()
                .and_then(|(_, model_source)| {
                    desk_diagnose_core::model_content::StoredTextSource::model_output(
                        &session.actor_id,
                        model_source,
                        Vec::new(),
                    )
                }),
                None => None,
            } {
                goal.text_sources.checkpoint =
                    desk_diagnose_core::goal::CheckpointSource::Model { source };
            }
        }
        _ => {}
    }
    session.last_event_seq = event_seq;
    desk_diagnose_core::future::send_phase(|| {
        persist_slice_on(
            &txn,
            session,
            &session_row,
            &goal,
            previous_state_version,
            previous_lease_epoch,
            now,
        )
    })
    .await?;
    if let Some(history) = &history {
        desk_diagnose_core::future::boxed(|| history.capture_on(&txn)).await?;
    }
    if goal.state.is_terminal() {
        desk_diagnose_core::future::boxed(|| {
            desk_agent_data_store::snapshot_input::close(&txn, session)
        })
        .await?;
    }
    txn.commit().await?;
    Ok(goal)
}

/// Validate the original root snapshot of a goal segment.
async fn validate_slice_session_on(
    txn: &DatabaseTransaction,
    session: &mut PersistedAgentSession,
    session_row: &agent_session::Model,
    segment: &desk_diagnose_core::focus_epoch::GoalSegmentIdentity,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<Box<PersistedAgentSession>, DbErr> {
    let persisted = Box::new(
        PersistedAgentSession::decode_json(&session_row.state_json).map_err(|_| invalid())?,
    );
    if !crate::goal_work::rebase_background_events_on(txn, &persisted, session).await?
        || session_row.lease_token != as_i64(session.lease_token)?
        || session_row
            .lease_deadline
            .is_none_or(|deadline| deadline < now)
    {
        return Err(invalid());
    }
    if !persisted.turn_state.is_active()
        || persisted.input_revision != session.input_revision
        || persisted.focus_epoch.goal_segment.as_ref() != Some(segment)
    {
        return Err(invalid());
    }
    Ok(persisted)
}

/// Persist all slice projections under the caller's original transaction and row fence.
async fn persist_slice_on(
    txn: &DatabaseTransaction,
    session: &mut PersistedAgentSession,
    session_row: &agent_session::Model,
    goal: &GoalRun,
    previous_state_version: u64,
    previous_lease_epoch: u64,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<(), DbErr> {
    desk_diagnose_core::owner_question::anchor_deadline(
        session,
        jiff::Timestamp::now().as_millisecond() as u64,
    )
    .map_err(|_| invalid())?;
    desk_agent_data_store::owner_question::publish_on(txn, session).await?;
    let ledger = GoalLedgerEvent::new(
        goal,
        AgentRunEventKind::GoalSliceSettled,
        session.last_event_seq,
        now.to_rfc3339(),
    )
    .map_err(|_| invalid())?;
    session.version = session_row.version.checked_add(1).ok_or_else(invalid)?;
    let projection = crate::agent_session_store::AgentSessionProjection::from_session(session);
    let changed = crate::agent_session_store::apply_projection_to_update(
        agent_session::Entity::update_many()
            .set(agent_session::ActiveModel {
                state_json: Set(session.encode_json_for_storage().map_err(|_| invalid())?),
                version: Set(session.version),
                lease_deadline: Set(None),
                updated_at: Set(now),
                ..Default::default()
            })
            .filter(agent_session::Column::Id.eq(session_row.id))
            .filter(agent_session::Column::ActorId.eq(&session_row.actor_id))
            .filter(agent_session::Column::DeviceId.eq(&session_row.device_id))
            .filter(agent_session::Column::Version.eq(session_row.version))
            .filter(agent_session::Column::LeaseToken.eq(as_i64(session.lease_token)?)),
        &projection,
    )
    .exec(txn)
    .await?;
    if changed.rows_affected != 1
        || !replace_on(
            txn,
            goal,
            previous_state_version,
            previous_lease_epoch,
            None,
            None,
        )
        .await?
    {
        return Err(invalid());
    }
    agent_run_event::ActiveModel {
        event_id: Set(ledger.event.event_id.clone()),
        run_id: Set(goal.conversation_id.clone()),
        event_seq: Set(as_i64(session.last_event_seq)?),
        input_revision: Set(as_i64(goal.input_revision)?),
        kind: Set(ledger.event.kind.as_str().into()),
        correlation_id: Set(Some(goal.goal_id.clone())),
        input_seq: Set(None),
        actor_id: Set(Some(goal.owner_id.clone())),
        source_envelope_ids_json: Set("[]".into()),
        result_envelope_ids_json: Set("[]".into()),
        payload_json: Set(serde_json::to_string(&ledger).map_err(|_| invalid())?),
        payload_schema_version: Set(i32::from(AGENT_RUN_EVENT_SCHEMA_VERSION)),
        created_at: Set(now),
        ..Default::default()
    }
    .insert(txn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod lifecycle_tests {
    mod continuation;
    mod permission_group;
    use super::*;

    async fn db() -> DatabaseConnection {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        db
    }

    fn goal(conversation_id: &str, created_at: u64) -> GoalRun {
        GoalRun::new(
            format!("goal-{conversation_id}"),
            conversation_id.into(),
            "1".into(),
            desk_diagnose_core::dynamic_run::AgentInputTarget::fixed("device-1".into()),
            "device-1".into(),
            "Finish the report".into(),
            "message-1".into(),
            desk_diagnose_core::goal::GoalOpening::OwnerRequest,
            desk_diagnose_core::goal::GoalModelBinding {
                connection_id: "gateway".into(),
                connection_revision: 1,
                profile_revision: 1,
                model_id: "model".into(),
            },
            1,
            created_at,
            desk_diagnose_core::goal::GoalLimits::default(),
        )
        .unwrap()
    }

    async fn insert(db: &DatabaseConnection, goal: &GoalRun) {
        let txn = crate::db::begin_write(db, agent_session::Entity)
            .await
            .unwrap();
        insert_on(&txn, goal).await.unwrap();
        txn.commit().await.unwrap();
    }

    async fn seed_session(db: &DatabaseConnection, conversation_id: &str) {
        let mut session = PersistedAgentSession::new(
            conversation_id,
            "1",
            "device-1",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
        );
        session.surface = AgentSessionSurface::AiAgent;
        session.begin_focus_epoch(1, Vec::<String>::new()).unwrap();
        session.input_revision = 1;
        session
            .bind_agent_request_targets(vec![session.device_id.clone()])
            .unwrap();
        let projection = crate::agent_session_store::AgentSessionProjection::from_session(&session);
        let mut active = agent_session::ActiveModel {
            conversation_id: Set(conversation_id.into()),
            actor_id: Set("1".into()),
            device_id: Set("device-1".into()),
            state_json: Set(session.encode_json_for_storage().unwrap()),
            version: Set(0),
            lease_token: Set(0),
            created_at: Set(desk_agent_data_store::datetime::utc_now()),
            updated_at: Set(desk_agent_data_store::datetime::utc_now()),
            ..Default::default()
        };
        crate::agent_session_store::apply_projection_to_active(&mut active, &projection);
        active.insert(db).await.unwrap();
    }

    #[tokio::test]
    async fn native_inventory_owner_goal_transition_commits_without_a_model_or_optional_history_capacity()
     {
        use crate::agent_data_store as data;
        use crate::entity::{agent_history as history, agent_quota as quota};
        use sea_orm::PaginatorTrait;
        for mode in 0..3 {
            let db = db().await;
            seed_session(&db, "native-status-direct").await;
            let original = agent_session::Entity::find()
                .one(&db)
                .await
                .unwrap()
                .unwrap();
            let mut session = PersistedAgentSession::decode_json(&original.state_json).unwrap();
            let now = desk_agent_data_store::datetime::utc_now();
            let task = goal("native-status-direct", now.timestamp_millis() as u64);
            let txn = crate::db::begin_write(&db, agent_session::Entity)
                .await
                .unwrap();

            let policy = {
                use crate::config::ConfigConnection;
                txn.config_read().await.agent_data_policy.clone()
            };
            data::accept_input_on(
                &txn,
                &mut session,
                "UTC",
                Some(mode == 2),
                now.timestamp_millis() as u64,
            )
            .await
            .unwrap();
            session.latest_input_seq = 1;
            session.conversation.push(
                desk_diagnose_core::model_message_labels::model_bound_user_message(
                    "message-1".into(),
                    "Finish the report".into(),
                    desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                        connection_id: task.model_binding.connection_id.clone(),
                        connection_revision: task.model_binding.connection_revision,
                        model_id: task.model_binding.model_id.clone(),
                        profile_revision: task.model_binding.profile_revision as i64,
                    },
                )
                .unwrap(),
            );
            if mode != 2 {
                desk_diagnose_core::ai_agent::data_access::bind_opened_task(
                    &mut session,
                    &task.goal_id,
                    task.deadline_unix_ms,
                )
                .unwrap();
            }
            let projection =
                crate::agent_session_store::AgentSessionProjection::from_session(&session);
            crate::agent_session_store::apply_projection_to_update(
                agent_session::Entity::update_many()
                    .col_expr(
                        agent_session::Column::StateJson,
                        Expr::value(session.encode_json_for_storage().unwrap()),
                    )
                    .filter(agent_session::Column::Id.eq(original.id))
                    .filter(agent_session::Column::Version.eq(original.version)),
                &projection,
            )
            .exec(&txn)
            .await
            .unwrap();
            data::history::capture_user_input_on(
                &txn,
                &session,
                &session.conversation[0],
                now.timestamp_millis() as u64,
            )
            .await
            .unwrap();
            data::ensure_quota_on(&txn, "1").await.unwrap();
            if mode == 1 {
                quota::Entity::update_many()
                    .col_expr(
                        quota::Column::MetadataBytes,
                        Expr::value(policy.max_metadata_bytes as i64),
                    )
                    .filter(quota::Column::ActorId.eq("1"))
                    .exec(&txn)
                    .await
                    .unwrap();
            }
            txn.commit().await.unwrap();
            insert(&db, &task).await;
            let transcript = session.conversation;
            let ended = apply_owner_action(
                &db,
                &task.conversation_id,
                "1",
                "device-1",
                &task.goal_id,
                task.state_version,
                GoalOwnerAction::Cancel,
                desk_agent_data_store::datetime::utc_now(),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(ended.state, GoalState::Cancelled);
            assert_eq!(
                crate::entity::model_egress_receipt::Entity::find()
                    .count(&db)
                    .await
                    .unwrap(),
                0
            );
            let saved = agent_session::Entity::find()
                .one(&db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                PersistedAgentSession::decode_json(&saved.state_json)
                    .unwrap()
                    .conversation,
                transcript
            );
            let rows = history::Entity::find()
                .filter(history::Column::Kind.eq("native_status"))
                .all(&db)
                .await
                .unwrap();
            if mode == 0 {
                assert_eq!(rows.len(), 1);
                let snapshot = data::read_native_history(&rows[0])
                    .unwrap()
                    .unwrap()
                    .status_snapshot
                    .unwrap();
                assert!(
                    snapshot
                        .items
                        .iter()
                        .any(|item| item.native_id == task.goal_id
                            && item.state == "cancelled"
                            && item.revision == Some(ended.state_version))
                );
                assert!(!rows[0].content.contains("Finish the report"));
            } else {
                assert!(rows.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn orphan_goal_is_cancelled_instead_of_holding_the_queue() {
        let db = db().await;
        let now = desk_agent_data_store::datetime::utc_now();
        let orphan = goal("missing", now.timestamp_millis() as u64 - 1_000);
        insert(&db, &orphan).await;
        let cancelled = update_device_availability(&db, &orphan, true, now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cancelled.state, GoalState::Cancelled);
        assert_eq!(
            cancelled.status_reason.as_deref(),
            Some("conversation_removed")
        );
        assert!(
            continuation_candidates(&db, now.timestamp_millis() as u64, 8, None)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn device_outage_longer_than_the_maximum_cancels_the_goal() {
        let db = db().await;
        seed_session(&db, "conversation-1").await;
        let start = desk_agent_data_store::datetime::utc_now();
        let queued = goal("conversation-1", start.timestamp_millis() as u64 - 1_000);
        insert(&db, &queued).await;
        let waiting = update_device_availability(&db, &queued, false, start)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(waiting.state, GoalState::Waiting(GoalWaitReason::Device));
        let max = crate::goal_budget_policy::read(&db)
            .await
            .unwrap()
            .device_unavailable_max_ms as i64;
        // Still inside the maximum: only a deferred recheck.
        let recheck = update_device_availability(
            &db,
            &waiting,
            false,
            start
                + desk_agent_data_store::datetime::database_interval(
                    jiff::SignedDuration::from_millis(max - 1),
                ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(recheck.state, GoalState::Waiting(GoalWaitReason::Device));
        let ended = update_device_availability(
            &db,
            &recheck,
            false,
            start
                + desk_agent_data_store::datetime::database_interval(
                    jiff::SignedDuration::from_millis(max),
                ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(ended.state, GoalState::Cancelled);
        assert_eq!(
            ended.status_reason.as_deref(),
            Some("device_unavailable_timeout")
        );
    }

    /// A running background command is a resident service: it does not keep
    /// a goal from completing and is not work to wait for, while a foreground
    /// task still is; an unknown outcome still blocks completion.
    #[test]
    fn a_resident_service_does_not_hold_up_goal_completion() {
        use desk_agent_protocol::exec::ExecRunMode;
        use desk_diagnose_core::session::{ActionIdentity, ExecutionState};
        let complete = GoalControl::Complete {
            evidence_ids: vec![],
            summary: "done".into(),
        };
        let wait = |reference: &str| GoalControl::Wait {
            reason: GoalWaitReason::Work,
            reference_id: reference.into(),
        };
        let mut session = PersistedAgentSession::new(
            "service-goal",
            "1",
            "device-1",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "now",
        );
        let service = ActionIdentity::agent_exec(1, "service", "service-generation");
        let short = ActionIdentity::agent_exec(2, "short", "short-generation");
        session.execution_state = ExecutionState::Executing {
            action: service.clone(),
            run_mode: ExecRunMode::Background,
        };
        assert!(control_has_required_fact(&session, &complete));
        assert!(!control_has_required_fact(&session, &wait("service")));
        session.execution_state.insert(ExecutionState::Executing {
            action: short.clone(),
            run_mode: ExecRunMode::Foreground,
        });
        assert!(!control_has_required_fact(&session, &complete));
        assert!(control_has_required_fact(&session, &wait("short")));
        assert!(!control_has_required_fact(&session, &wait("service")));
        session.execution_state.remove(&short);
        session
            .execution_state
            .insert(ExecutionState::OutcomeUnknown {
                action: short,
                placeholder_message_id: "placeholder".into(),
                since: "now".into(),
            });
        assert!(!control_has_required_fact(&session, &complete));
    }
}
