//! Persistent subagents of OSS conversations: their tools, mailbox turns,
//! main-conversation wakes, budgets, stops and retention. The storage rules
//! shared with Manager live in `desk_agent_data_store::subagent_store`.

use crate::config::connection::DatabaseConnection;
pub(crate) use desk_agent_data_store::delegation_group::{
    admission_label, decode_creation, decode_group,
};
mod native_cancel;
pub(crate) use native_cancel::{Services, cancel_native_actions_for_subject_on};
mod retention;
pub(crate) use retention::{
    close_root_for_subject_on, close_root_on, deleted_on, pinned_conversation_ids, pinned_goal_ids,
    purge_authority, purge_groups, reclaim_condition, redact_deleted_content, tombstone_on,
};
mod main_save;
#[cfg(test)]
pub(crate) use main_save::save_main_delegation_session;
pub(crate) use main_save::save_main_delegation_session_with_event;
mod main_stop;
pub use main_stop::MainStopOutcome;
pub(crate) use main_stop::resume_goal_parent_on;
mod owner_attention;
pub(crate) use owner_attention::augment_owner_attention_on;
mod budget;
mod funding;
mod model_receipt;
mod review_budget;
mod validated_session;
use validated_session::{CallSession, SessionRead, TxnValidatedSession};
mod shared_approval;
pub(crate) use shared_approval::shared_approval_current_on;
mod runtime_budget;
pub(crate) use funding::{reserve_call_budget_on, settle_call_budget_on};
pub(crate) use review_budget::{
    check_goal_review_funding_on, mark_review_dispatch_on, reserve_review_attempt_on,
    reserve_review_call_on, settle_review_call_on,
};
mod claim;
pub(crate) use claim::task_context_on;
pub use claim::{ClaimedMailboxTurn, MailboxCandidate, MailboxClaimOutcome, SubAgentTurn};
mod deletion;
mod initialization;
mod scheduled_source;
mod snapshot;
mod source_timing;
mod tools;
mod wake;
pub(crate) use scheduled_source::lock_child_source_on;
use source_timing::current_group_on;
pub use wake::{ClaimedWake, WakeCandidate, WakeOutcome};
pub(crate) use wake::{deliver_to_goal_slice_on, goal_wait_ready_on};
mod scheduled_budget;
mod scheduled_control;
mod scheduled_initialization;
use desk_agent_data_store::delegation_budget::decode_reservation;
pub(crate) use desk_agent_data_store::delegation_budget::{
    BudgetAdmission, replace_group_on, settle_budget_on,
};
pub(crate) use initialization::{
    initialize_continuation_group_on, initialize_goal_group_on, initialize_input_group_on,
};
pub(crate) use session::save_child_session_with_event;
#[cfg(test)]
pub(crate) use session::write_child_session_on;
pub(crate) use snapshot::{snapshot_on, summary_on};
pub(crate) use tools::{first_dispatch_on, model_error, tool_error};
mod session;

use crate::entity::{
    agent_delegation_group as group_row, agent_goal_run as goal_row, agent_session as session_row,
};
use desk_diagnose_core::{
    goal::GoalState,
    session::{AgentSessionSurface, PersistedAgentSession},
    subagent::{
        group::{DelegationGroup, SourceAdmission},
        mailbox::TaskActor,
    },
};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set,
};

#[derive(Clone)]
pub struct SubAgentStore {
    db: DatabaseConnection,
}

/// The text stays generic for callers; the log names the rejecting check.
#[track_caller]
fn invalid() -> DbErr {
    let location = std::panic::Location::caller();
    log::warn!(
        "[subagent-store] rejected at {}:{}",
        location.file(),
        location.line()
    );
    DbErr::Custom("the subagent is unavailable or changed".into())
}

/// A storage rule's error: model-safe rules keep their text for the tool
/// result, everything else stays generic.
fn store_error(error: desk_agent_data_store::AgentStoreError) -> DbErr {
    match error {
        desk_agent_data_store::AgentStoreError::Invalid(message) => {
            DbErr::Custom(format!("{}{message}", tools::MODEL_ERROR_PREFIX))
        }
        desk_agent_data_store::AgentStoreError::Backend(error) => error,
        _ => invalid(),
    }
}

#[inline(never)]
fn parent_on<'a, C: ConnectionTrait + crate::config::ConfigConnection + 'a>(
    db: &'a C,
    root: &'a str,
    actor: &'a str,
    device: &'a str,
) -> std::pin::Pin<
    Box<impl std::future::Future<Output = Result<Box<PersistedAgentSession>, DbErr>> + 'a>,
> {
    Box::pin(async move { Ok(parent_row_on_inner(db, root, actor, device).await?.1) })
}

type ParentSessionRow = (Box<session_row::Model>, Box<PersistedAgentSession>);

#[inline(never)]
fn parent_row_on<'a, C: ConnectionTrait + crate::config::ConfigConnection + 'a>(
    db: &'a C,
    root: &'a str,
    actor: &'a str,
    device: &'a str,
) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<ParentSessionRow, DbErr>> + 'a>> {
    Box::pin(parent_row_on_inner(db, root, actor, device))
}

async fn parent_row_on_inner<C: ConnectionTrait + crate::config::ConfigConnection>(
    db: &C,
    root: &str,
    actor: &str,
    device: &str,
) -> Result<ParentSessionRow, DbErr> {
    let row = session_row::Entity::find()
        .filter(session_row::Column::ConversationId.eq(root))
        .filter(session_row::Column::ActorId.eq(actor))
        .filter(session_row::Column::DeviceId.eq(device))
        .one(db)
        .await?
        .ok_or_else(|| invalid())?;
    let session =
        PersistedAgentSession::decode_boxed_json(&row.state_json).map_err(|_| invalid())?;
    if !session.agent_role.can_create_subagents()
        || session.surface != AgentSessionSurface::AiAgent
        || session.conversation_id != root
        || session.actor_id != actor
        || session.device_id != device
        || session.version != row.version
    {
        return Err(invalid());
    }
    Ok((Box::new(row), session))
}

impl SubAgentStore {
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }
}

/// The caller holds owner/device and root conversation control. Goal
/// sources lock no child rows; their tasks change under the subagent rows.
pub(crate) async fn lock_goal_source_on<C: ConnectionTrait + crate::config::ConfigConnection>(
    _db: &C,
    _root: &str,
    _actor: &str,
    _device: &str,
    _goal_id: &str,
) -> Result<(), DbErr> {
    Ok(())
}

/// Commit a goal's source admission with the goal. When the goal ends, the
/// unfinished tasks the main agent assigned during it are cancelled and the
/// subagents are told; tasks assigned before the goal are not affected.
pub(crate) async fn apply_goal_source_on<C: ConnectionTrait + crate::config::ConfigConnection>(
    db: &C,
    root: &str,
    actor: &str,
    device: &str,
    goal_id: &str,
    goal_state: GoalState,
    now_ms: i64,
) -> Result<desk_diagnose_core::model_observability::permission::PendingEnds, DbErr> {
    let admission = match goal_state {
        GoalState::Paused(_) => SourceAdmission::Paused,
        GoalState::Queued => SourceAdmission::Open,
        GoalState::Completed | GoalState::Cancelled | GoalState::Failed => SourceAdmission::Closed,
        _ => return Ok(Default::default()),
    };
    let groups = desk_diagnose_core::future::boxed(|| async {
        group_row::Entity::find()
            .filter(group_row::Column::RootConversationId.eq(root))
            .filter(group_row::Column::ActorId.eq(actor))
            .filter(group_row::Column::DeviceId.eq(device))
            .filter(group_row::Column::SourceGoalId.eq(goal_id))
            .order_by_asc(group_row::Column::Id)
            .all(db)
            .await
    })
    .await?;
    for row in &groups {
        let mut group = current_group_on(db, row).await?;
        if group.source_admission == SourceAdmission::Closed || group.source_admission == admission
        {
            continue;
        }
        group
            .set_source_admission(admission)
            .map_err(|_| invalid())?;
        desk_diagnose_core::future::boxed(|| replace_group_on(db, row, &group, now_ms)).await?;
    }
    if admission == SourceAdmission::Closed {
        let ids: Vec<_> = groups.iter().map(|row| row.group_id.clone()).collect();
        cancel_group_tasks_on(db, root, &ids, now_ms).await?;
    }
    Ok(Default::default())
}

/// Cancel the unfinished tasks assigned under these groups: their goal or
/// scheduled run ended.
pub(crate) async fn cancel_group_tasks_on<C: ConnectionTrait>(
    db: &C,
    root: &str,
    groups: &[String],
    now_ms: i64,
) -> Result<(), DbErr> {
    use desk_agent_data_store::subagent_store;
    for subagent in subagent_store::subagents_with_group_tasks_on(db, root, groups)
        .await
        .map_err(store_error)?
    {
        subagent_store::cancel_unfinished_on(
            db,
            &subagent,
            Some(groups),
            TaskActor::SourceEnded,
            now_ms,
        )
        .await
        .map_err(store_error)?;
    }
    Ok(())
}

/// The main conversation of a conversation: its own id, or a subagent's
/// main conversation.
pub(crate) async fn root_of_on<C: ConnectionTrait>(
    db: &C,
    conversation_id: &str,
) -> Result<Option<String>, DbErr> {
    Ok(
        desk_agent_data_store::subagent_store::by_child_on(db, conversation_id)
            .await
            .map_err(store_error)?
            .map(|row| row.root_conversation_id),
    )
}

/// Final admission of a subagent's action or permission decision under the
/// caller's locks: the subagent still exists, and a scheduled run it works
/// for is still live. A main conversation's own checks are unchanged.
pub(crate) async fn check_child_action_on<C: ConnectionTrait + crate::config::ConfigConnection>(
    db: &C,
    session: &PersistedAgentSession,
) -> Result<bool, DbErr> {
    let Some(identity) = session.agent_role.subagent() else {
        return Ok(true);
    };
    let row = desk_agent_data_store::subagent_store::by_child_on(db, &session.conversation_id)
        .await
        .map_err(store_error)?;
    if !row.as_ref().is_some_and(|row| {
        row.subagent_id == identity.subagent_id
            && row.root_conversation_id == identity.root_conversation_id
            && row.actor_id == session.actor_id
            && row.deleted_at_ms.is_none()
    }) {
        return Ok(false);
    }
    root_source_live_on(db, &identity.root_conversation_id, &session.actor_id).await
}

/// A scheduled run's subagents stop with the run: its live source check
/// (cancellation, withdrawal, fixed deadline) applies to them too.
async fn root_source_live_on<C: ConnectionTrait + crate::config::ConfigConnection>(
    db: &C,
    root: &str,
    actor: &str,
) -> Result<bool, DbErr> {
    if !root.starts_with("schedule-run-") {
        return Ok(true);
    }
    let Some(creation) =
        desk_agent_data_store::delegation_group::latest_creation_on(db, root, actor).await?
    else {
        return Ok(false);
    };
    let Some(source) = creation.scheduled_source.as_ref() else {
        return Ok(false);
    };
    let owner = actor.parse::<i32>().map_err(|_| invalid())?;
    Ok(
        desk_agent_data_store::schedule::lock_delegation_source_authority(
            db,
            owner,
            &creation.device_id,
            source,
        )
        .await
        .is_ok(),
    )
}

/// Apply an issue subscription change to the works it affects: their
/// sources pause, reopen or close, and a closed work's unfinished tasks are
/// cancelled.
pub(crate) async fn apply_issue_changes_on<C: ConnectionTrait + crate::config::ConfigConnection>(
    txn: &C,
    actor: &str,
    subscription: &str,
    affected: &[desk_agent_data_store::issue_authority::settings::AffectedWork],
    now_ms: i64,
) -> Result<desk_diagnose_core::model_observability::permission::PendingEnds, DbErr> {
    for work in affected {
        let Some(row) = group_row::Entity::find()
            .filter(group_row::Column::RootConversationId.eq(&work.execution_root_id))
            .filter(group_row::Column::ActorId.eq(actor))
            .filter(group_row::Column::SourceWorkbenchId.eq(&work.workbench_id))
            .filter(group_row::Column::DeviceId.eq(""))
            .one(txn)
            .await?
        else {
            continue;
        };
        let mut group = decode_group(&row)?;
        let desk_diagnose_core::subagent::DelegationSource::IssueWork { source } = &group.source
        else {
            return Err(invalid());
        };
        if source.subscription_id != subscription || source.request_id != work.request_id {
            return Err(invalid());
        }
        if group.source_admission == SourceAdmission::Closed
            || group.source_admission == work.source_admission
        {
            continue;
        }
        group
            .set_source_admission(work.source_admission)
            .map_err(|_| invalid())?;
        replace_group_on(txn, &row, &group, now_ms).await?;
        if work.source_admission == SourceAdmission::Closed {
            cancel_group_tasks_on(
                txn,
                &row.root_conversation_id,
                std::slice::from_ref(&row.group_id),
                now_ms,
            )
            .await?;
        }
    }
    Ok(Default::default())
}
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::{assert_stop_only, seed_native_stop_test};
