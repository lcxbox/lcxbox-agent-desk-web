//! Conversation removal closes every source before retaining reconciliation evidence.
use super::*;
use crate::config::connection::DatabaseTransaction;
use crate::entity::{
    agent_delegation_reservation as reservation, agent_file_recovery_cleanup as tombstone,
};
use desk_agent_data_store::{
    entity::{agent_subagent as subagent_row, agent_subagent_task as task_row},
    subagent_store,
};
use sea_orm::{QuerySelect, QueryTrait, Set, sea_query::OnConflict};

/// The cleanup queue is also the durable deletion tombstone. Completing file
/// cleanup does not permit reuse of the original conversation identity.
pub(crate) async fn deleted_on<C: ConnectionTrait + crate::config::ConfigConnection>(
    db: &C,
    conversation: &str,
) -> Result<bool, DbErr> {
    Ok(tombstone::Entity::find_by_id(conversation)
        .one(db)
        .await?
        .is_some())
}

pub(crate) async fn tombstone_on<C: ConnectionTrait + crate::config::ConfigConnection>(
    db: &C,
    conversation: &str,
    actor: &str,
    device: &str,
    now_ms: i64,
) -> Result<(), DbErr> {
    tombstone::Entity::insert(tombstone::ActiveModel {
        conversation_id: Set(conversation.into()),
        actor_id: Set(actor.into()),
        device_id: Set(device.into()),
        created_at_unix_ms: Set(now_ms),
        history_deleted_at_unix_ms: Set(None),
        next_attempt_at_unix_ms: Set(now_ms),
        attempts: Set(0),
        lease_id: Set(None),
        lease_until_unix_ms: Set(None),
        completed_at_unix_ms: Set(device.is_empty().then_some(now_ms)),
        last_error: Set(None),
    })
    .on_conflict(
        OnConflict::column(tombstone::Column::ConversationId)
            .do_nothing()
            .to_owned(),
    )
    .try_insert()
    .exec(db)
    .await?;
    let row = tombstone::Entity::find_by_id(conversation)
        .one(db)
        .await?
        .ok_or_else(|| invalid())?;
    if row.actor_id != actor || row.device_id != device {
        return Err(invalid());
    }
    desk_agent_data_store::issue_reply::lifecycle::retire_conversation_on(
        db,
        actor,
        conversation,
        now_ms,
    )
    .await
    .map_err(|error| match error {
        desk_agent_data_store::AgentStoreError::Backend(error) => error,
        _ => invalid(),
    })?;
    Ok(())
}

/// The caller holds root and child control and source schedules. No external
/// I/O occurs here; dispatchers consume the committed original native stops.
pub(crate) async fn close_root_on(
    db: &DatabaseTransaction,
    parent: &PersistedAgentSession,
    now_ms: i64,
) -> Result<desk_diagnose_core::model_observability::permission::PendingEnds, DbErr> {
    if !parent.agent_role.is_main() {
        return Err(invalid());
    }
    // Diagnostic and terminal sessions have no delegation authority or native
    // agent execution identity; retain their existing lifecycle.
    if parent.surface != AgentSessionSurface::AiAgent {
        desk_diagnose_core::future::boxed(|| async {
            tombstone_on(
                db,
                &parent.conversation_id,
                &parent.actor_id,
                &parent.device_id,
                now_ms,
            )
            .await
        })
        .await?;
        let mut ends = desk_diagnose_core::model_observability::permission::PendingEnds::default();
        ends.extend_wait_ends(
            desk_diagnose_core::model_observability::permission::PendingWaitEnds::collect_for_physical_delete(
                parent,
            ),
        );
        return Ok(ends);
    }
    let mut permission_ends =
        desk_diagnose_core::model_observability::permission::PendingEnds::waiting(
            parent,
            desk_diagnose_core::model_observability::PermissionOutcome::Cancelled,
        );
    permission_ends.extend_wait_ends(
        desk_diagnose_core::model_observability::permission::PendingWaitEnds::collect_for_physical_delete(
            parent,
        ),
    );
    permission_ends.extend(
        close_root_for_subject_on(
            db,
            &parent.conversation_id,
            &parent.actor_id,
            &parent.device_id,
            now_ms,
        )
        .await?,
    );
    Ok(permission_ends)
}

/// Removal uses durable subject and task records even when a snapshot cannot execute.
pub(crate) async fn close_root_for_subject_on(
    db: &DatabaseTransaction,
    conversation: &str,
    actor: &str,
    device: &str,
    now_ms: i64,
) -> Result<desk_diagnose_core::model_observability::permission::PendingEnds, DbErr> {
    tombstone_on(db, conversation, actor, device, now_ms).await?;
    let mut after = 0;
    loop {
        let rows = desk_diagnose_core::future::boxed(|| async {
            group_row::Entity::find()
                .filter(group_row::Column::RootConversationId.eq(conversation))
                .filter(group_row::Column::ActorId.eq(actor))
                .filter(group_row::Column::DeviceId.eq(device))
                .filter(group_row::Column::Id.gt(after))
                .order_by_asc(group_row::Column::Id)
                .limit(100)
                .all(db)
                .await
        })
        .await?;
        if rows.is_empty() {
            break;
        }
        after = rows.last().ok_or_else(|| invalid())?.id;
        for row in rows {
            let mut group = decode_group(&row)?;
            group.stop_parent().map_err(|_| invalid())?;
            if group.source_admission != SourceAdmission::Closed {
                group
                    .set_source_admission(SourceAdmission::Closed)
                    .map_err(|_| invalid())?;
            }
            desk_diagnose_core::future::boxed(|| async {
                replace_group_on(db, &row, &group, now_ms).await
            })
            .await?;
        }
    }
    let mut permission_ends =
        desk_diagnose_core::model_observability::permission::PendingEnds::default();
    // The conversation's subagents end with it: their work stops, their
    // tasks are cancelled and their conversations are removed too.
    let now = sea_orm::prelude::DateTimeUtc::from_timestamp_millis(now_ms).ok_or_else(invalid)?;
    for row in subagent_store::of_roots_on(db, &[conversation.to_owned()])
        .await
        .map_err(store_error)?
    {
        if row.actor_id != actor || row.device_id != device {
            return Err(invalid());
        }
        if row.deleted_at_ms.is_none() {
            let (_, wait_ends) = desk_diagnose_core::future::boxed(|| {
                super::deletion::stop_subagent_on(
                    db,
                    &row,
                    TaskActor::Owner,
                    "conversation_removed",
                    now,
                    super::native_cancel::Services::Stop,
                )
            })
            .await?;
            permission_ends.extend_wait_ends(wait_ends);
            let current = subagent_store::find_on(db, conversation, actor, &row.subagent_id)
                .await
                .map_err(store_error)?;
            subagent_store::delete_on(db, &current, now_ms)
                .await
                .map_err(store_error)?;
        }
        desk_diagnose_core::future::boxed(|| async {
            tombstone_on(db, &row.child_conversation_id, actor, device, now_ms).await
        })
        .await?;
    }
    desk_diagnose_core::future::boxed(|| async {
        super::native_cancel::cancel_native_actions_for_subject_on(
            db,
            conversation,
            actor,
            device,
            "conversation_removed",
            now_ms,
            super::native_cancel::Services::Stop,
        )
        .await
    })
    .await?;
    Ok(permission_ends)
}

/// Filter before LIMIT and recheck under control locks. A parent's idle state
/// does not imply its independent tasks or provider ledgers are settled.
pub(crate) fn reclaim_condition(cutoff_ms: i64) -> sea_orm::Condition {
    // Subagents with unfinished tasks or recent changes keep their main
    // conversation; a live main conversation keeps its subagents'.
    let unfinished_subagents = || {
        task_row::Entity::find()
            .select_only()
            .column(task_row::Column::SubagentId)
            .filter(task_row::Column::State.is_in(subagent_store::unfinished_states()))
            .into_query()
    };
    let live = || {
        subagent_row::Entity::find()
            .select_only()
            .column(subagent_row::Column::RootConversationId)
            .filter(subagent_row::Column::DeletedAtMs.is_null())
            .filter(
                sea_orm::Condition::any()
                    .add(subagent_row::Column::SubagentId.in_subquery(unfinished_subagents()))
                    .add(subagent_row::Column::UpdatedAt.gte(cutoff_ms)),
            )
            .into_query()
    };
    let unfinished = || {
        let roots = session_row::Entity::find()
            .select_only()
            .column(session_row::Column::ConversationId)
            .into_query();
        subagent_row::Entity::find()
            .select_only()
            .column(subagent_row::Column::ChildConversationId)
            .filter(subagent_row::Column::DeletedAtMs.is_null())
            .filter(subagent_row::Column::RootConversationId.in_subquery(roots))
            .into_query()
    };
    let unsettled_roots = || {
        reservation::Entity::find()
            .select_only()
            .column(reservation::Column::RootConversationId)
            .filter(
                sea_orm::Condition::any()
                    .add(reservation::Column::State.is_in(["reserved", "usage_unknown"]))
                    .add(
                        reservation::Column::ReservationId
                            .in_subquery(crate::agent_approval_usage::pinned_reservation_ids()),
                    ),
            )
            .into_query()
    };
    let unsettled_children = || {
        reservation::Entity::find()
            .select_only()
            .column(reservation::Column::ConversationId)
            .filter(
                sea_orm::Condition::any()
                    .add(reservation::Column::State.is_in(["reserved", "usage_unknown"]))
                    .add(
                        reservation::Column::ReservationId
                            .in_subquery(crate::agent_approval_usage::pinned_reservation_ids()),
                    ),
            )
            .into_query()
    };
    let native = || {
        crate::entity::agent_action_item::Entity::find()
            .select_only()
            .column(crate::entity::agent_action_item::Column::ConversationId)
            .filter(
                crate::entity::agent_action_item::Column::Status
                    .is_in(crate::usage_retention::UNRESOLVED_ACTION_STATES),
            )
            .into_query()
    };
    let native_roots = subagent_row::Entity::find()
        .select_only()
        .column(subagent_row::Column::RootConversationId)
        .filter(subagent_row::Column::ChildConversationId.in_subquery(native()))
        .into_query();
    let commands = crate::entity::agent_exec_task::Entity::find()
        .select_only()
        .column(crate::entity::agent_exec_task::Column::ConversationId)
        .filter(
            crate::entity::agent_exec_task::Column::Status
                .is_in(crate::usage_retention::UNRESOLVED_EXEC_STATES),
        )
        .into_query();
    let command_roots = subagent_row::Entity::find()
        .select_only()
        .column(subagent_row::Column::RootConversationId)
        .filter(subagent_row::Column::ChildConversationId.in_subquery(commands))
        .into_query();
    // The workbench shell owns its native work queue. Reclaim it only after
    // those sessions have passed their own lifetime and reconciliation checks.
    let native_sessions = session_row::Entity::find()
        .select_only()
        .column(session_row::Column::ConversationId)
        .into_query();
    let live_workbenches = group_row::Entity::find()
        .select_only()
        .column(group_row::Column::SourceWorkbenchId)
        .filter(group_row::Column::SourceWorkbenchId.is_not_null())
        .filter(group_row::Column::RootConversationId.in_subquery(native_sessions))
        .into_query();
    sea_orm::Condition::all()
        .add(session_row::Column::ConversationId.not_in_subquery(live_workbenches))
        .add(session_row::Column::ConversationId.not_in_subquery(native_roots))
        .add(session_row::Column::ConversationId.not_in_subquery(command_roots))
        .add(session_row::Column::ConversationId.not_in_subquery(live()))
        .add(session_row::Column::ConversationId.not_in_subquery(unfinished()))
        .add(session_row::Column::ConversationId.not_in_subquery(unsettled_roots()))
        .add(session_row::Column::ConversationId.not_in_subquery(unsettled_children()))
}

/// Delete content only after the normal session sweep has reclaimed both sides
/// of every child. A retained session or unknown usage keeps original evidence.
pub(crate) async fn purge_groups(db: &DatabaseConnection, cutoff_ms: i64) -> Result<u64, DbErr> {
    let live_sessions = || {
        session_row::Entity::find()
            .select_only()
            .column(session_row::Column::ConversationId)
            .into_query()
    };
    let retained_groups = || {
        task_row::Entity::find()
            .select_only()
            .column(task_row::Column::GroupId)
            .filter(task_row::Column::State.is_in(subagent_store::unfinished_states()))
            .into_query()
    };
    let reserved_groups = || {
        reservation::Entity::find()
            .select_only()
            .column(reservation::Column::GroupId)
            .filter(
                sea_orm::Condition::any()
                    .add(reservation::Column::State.is_in(["reserved", "usage_unknown"]))
                    .add(
                        reservation::Column::ReservationId
                            .in_subquery(crate::agent_approval_usage::pinned_reservation_ids()),
                    ),
            )
            .into_query()
    };
    let candidates = group_row::Entity::find()
        .filter(group_row::Column::UpdatedAt.lt(cutoff_ms))
        .filter(group_row::Column::SourceAdmission.eq("closed"))
        .filter(group_row::Column::RootConversationId.not_in_subquery(live_sessions()))
        .filter(group_row::Column::GroupId.not_in_subquery(retained_groups()))
        .filter(group_row::Column::GroupId.not_in_subquery(reserved_groups()))
        .order_by_asc(group_row::Column::Id)
        .limit(100)
        .all(db)
        .await?;
    let mut removed = purge_subagents(db).await?;
    for candidate in candidates {
        let txn = crate::db::begin_write(db, session_row::Entity).await?;

        let row = group_row::Entity::find_by_id(candidate.id)
            .filter(group_row::Column::UpdatedAt.lt(cutoff_ms))
            .filter(group_row::Column::SourceAdmission.eq("closed"))
            .filter(group_row::Column::RootConversationId.not_in_subquery(live_sessions()))
            .filter(group_row::Column::GroupId.not_in_subquery(retained_groups()))
            .filter(group_row::Column::GroupId.not_in_subquery(reserved_groups()))
            .one(&txn)
            .await?;
        let Some(row) = row else {
            txn.commit().await?;
            continue;
        };
        decode_group(&row)?;
        reservation::Entity::delete_many()
            .filter(reservation::Column::GroupId.eq(&row.group_id))
            .filter(reservation::Column::State.is_not_in(["reserved", "usage_unknown"]))
            .filter(
                reservation::Column::ReservationId
                    .not_in_subquery(crate::agent_approval_usage::pinned_reservation_ids()),
            )
            .exec(&txn)
            .await?;
        removed += group_row::Entity::delete_by_id(row.id)
            .exec(&txn)
            .await?
            .rows_affected;
        txn.commit().await?;
    }
    Ok(removed)
}

/// Goal reservations may settle after deletion; retain their budget anchor
/// until their delegation ledger has been reclaimed as well.
pub(crate) fn pinned_goal_ids() -> sea_orm::sea_query::SelectStatement {
    group_row::Entity::find()
        .select_only()
        .column(group_row::Column::SourceGoalId)
        .filter(group_row::Column::SourceGoalId.is_not_null())
        .into_query()
}

/// Keep original approval provenance while a delegation group still anchors
/// descendants or unknown provider usage, even after the root session is gone.
pub(crate) fn pinned_conversation_ids() -> sea_orm::sea_query::SelectStatement {
    group_row::Entity::find()
        .select_only()
        .column(group_row::Column::RootConversationId)
        .into_query()
}

/// Sessionless authority is kept until both the native ledger and descendants
/// have settled. Tombstones themselves contain only immutable identity metadata.
pub(crate) async fn purge_authority(db: &DatabaseConnection, cutoff_ms: i64) -> Result<(), DbErr> {
    let live = || {
        session_row::Entity::find()
            .select_only()
            .column(session_row::Column::ConversationId)
            .into_query()
    };
    static CURSOR: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
    let after = CURSOR.lock().map_err(|_| invalid())?.clone();
    let candidates = tombstone::Entity::find()
        .filter(tombstone::Column::ConversationId.gt(after))
        .filter(tombstone::Column::CreatedAtUnixMs.lt(cutoff_ms))
        .filter(tombstone::Column::ConversationId.not_in_subquery(live()))
        .order_by_asc(tombstone::Column::ConversationId)
        .limit(100)
        .all(db)
        .await?;
    let next = if candidates.len() == 100 {
        candidates
            .last()
            .ok_or_else(|| invalid())?
            .conversation_id
            .clone()
    } else {
        String::new()
    };
    for candidate in candidates {
        let txn = crate::db::begin_write(db, session_row::Entity).await?;

        if session_row::Entity::find()
            .filter(session_row::Column::ConversationId.eq(&candidate.conversation_id))
            .one(&txn)
            .await?
            .is_some()
            || reservation::Entity::find()
                .filter(
                    sea_orm::Condition::any()
                        .add(reservation::Column::RootConversationId.eq(&candidate.conversation_id))
                        .add(reservation::Column::ConversationId.eq(&candidate.conversation_id)),
                )
                .filter(
                    sea_orm::Condition::any()
                        .add(reservation::Column::State.is_in(["reserved", "usage_unknown"]))
                        .add(
                            reservation::Column::ReservationId
                                .in_subquery(crate::agent_approval_usage::pinned_reservation_ids()),
                        ),
                )
                .one(&txn)
                .await?
                .is_some()
            || subagent_row::Entity::find()
                .filter(subagent_row::Column::RootConversationId.eq(&candidate.conversation_id))
                .filter(subagent_row::Column::ChildConversationId.in_subquery(live()))
                .one(&txn)
                .await?
                .is_some()
            || crate::entity::agent_action_item::Entity::find()
                .filter(
                    crate::entity::agent_action_item::Column::ConversationId
                        .eq(&candidate.conversation_id),
                )
                .filter(
                    crate::entity::agent_action_item::Column::Status
                        .is_in(crate::usage_retention::UNRESOLVED_ACTION_STATES),
                )
                .one(&txn)
                .await?
                .is_some()
            || crate::entity::agent_exec_task::Entity::find()
                .filter(
                    crate::entity::agent_exec_task::Column::ConversationId
                        .eq(&candidate.conversation_id),
                )
                .filter(
                    crate::entity::agent_exec_task::Column::Status
                        .is_in(crate::usage_retention::UNRESOLVED_EXEC_STATES),
                )
                .one(&txn)
                .await?
                .is_some()
        {
            txn.commit().await?;
            continue;
        }
        crate::entity::agent_grant_reservation::Entity::delete_many()
            .filter(
                crate::entity::agent_grant_reservation::Column::RunId
                    .eq(&candidate.conversation_id),
            )
            .exec(&txn)
            .await?;
        crate::entity::agent_capability_grant::Entity::delete_many()
            .filter(
                crate::entity::agent_capability_grant::Column::RunId.eq(&candidate.conversation_id),
            )
            .exec(&txn)
            .await?;
        crate::entity::agent_permission_resume::Entity::delete_many()
            .filter(
                crate::entity::agent_permission_resume::Column::RunId
                    .eq(&candidate.conversation_id),
            )
            .exec(&txn)
            .await?;
        crate::entity::agent_run_event::Entity::delete_many()
            .filter(crate::entity::agent_run_event::Column::RunId.eq(&candidate.conversation_id))
            .exec(&txn)
            .await?;
        reservation::Entity::delete_many()
            .filter(reservation::Column::RootConversationId.eq(&candidate.conversation_id))
            .filter(reservation::Column::State.is_not_in(["reserved", "usage_unknown"]))
            .filter(
                reservation::Column::ReservationId
                    .not_in_subquery(crate::agent_approval_usage::pinned_reservation_ids()),
            )
            .filter(reservation::Column::CreatedAt.lt(cutoff_ms))
            .exec(&txn)
            .await?;
        txn.commit().await?;
    }
    *CURSOR.lock().map_err(|_| invalid())? = next;
    Ok(())
}

/// Unknown usage may retain budget anchors, but cannot retain chat/report bodies
/// indefinitely. Original native authority and receipt ledgers remain untouched.
pub(crate) async fn redact_deleted_content(
    db: &DatabaseConnection,
    cutoff_ms: i64,
) -> Result<u64, DbErr> {
    let live = || {
        session_row::Entity::find()
            .select_only()
            .column(session_row::Column::ConversationId)
            .into_query()
    };
    let expired_roots = || {
        tombstone::Entity::find()
            .select_only()
            .column(tombstone::Column::ConversationId)
            .filter(tombstone::Column::CreatedAtUnixMs.lt(cutoff_ms))
            .into_query()
    };
    let candidates = group_row::Entity::find()
        .filter(group_row::Column::SourceAdmission.eq("closed"))
        .filter(group_row::Column::RootConversationId.in_subquery(expired_roots()))
        .filter(group_row::Column::ContentRedactedAtMs.is_null())
        .filter(group_row::Column::RootConversationId.not_in_subquery(live()))
        .order_by_asc(group_row::Column::Id)
        .limit(100)
        .all(db)
        .await?;
    let mut redacted = 0;
    for candidate in candidates {
        let txn = crate::db::begin_write(db, session_row::Entity).await?;

        let row = group_row::Entity::find_by_id(candidate.id)
            .filter(group_row::Column::SourceAdmission.eq("closed"))
            .filter(group_row::Column::RootConversationId.in_subquery(expired_roots()))
            .filter(group_row::Column::ContentRedactedAtMs.is_null())
            .filter(group_row::Column::RootConversationId.not_in_subquery(live()))
            .one(&txn)
            .await?;
        let Some(row) = row else {
            txn.commit().await?;
            continue;
        };
        let group = decode_group(&row)?;
        // Task text, results and messages go with the subagents; a child
        // conversation still kept for its unresolved actions is emptied.
        let mut child_wait_ends =
            desk_diagnose_core::model_observability::permission::PendingWaitEnds::default();
        for subagent in
            subagent_store::of_roots_on(&txn, std::slice::from_ref(&row.root_conversation_id))
                .await
                .map_err(store_error)?
        {
            child_wait_ends.extend(redact_child_on(&txn, &subagent).await?);
            subagent_store::purge_on(&txn, &subagent.subagent_id)
                .await
                .map_err(store_error)?;
        }
        // Control receipts contain task text; cost reservations contain only IDs,
        // digests and counters and remain available for immutable late settlement.
        reservation::Entity::delete_many()
            .filter(reservation::Column::GroupId.eq(&group.group_id))
            .filter(reservation::Column::State.is_not_in(["reserved", "usage_unknown", "settled"]))
            .exec(&txn)
            .await?;
        let changed = group_row::Entity::update_many()
            .set(group_row::ActiveModel {
                creation_envelope_json: Set(String::new()),
                content_redacted_at_ms: Set(Some(jiff::Timestamp::now().as_millisecond())),
                ..Default::default()
            })
            .filter(group_row::Column::Id.eq(row.id))
            .filter(group_row::Column::Version.eq(row.version))
            .filter(group_row::Column::ContentRedactedAtMs.is_null())
            .exec(&txn)
            .await?;
        if changed.rows_affected != 1 {
            return Err(invalid());
        }
        txn.commit().await?;
        if !child_wait_ends.is_empty() {
            child_wait_ends.submit(
                desk_diagnose_core::model_observability::tool::now_ms(),
                crate::model_metrics::runtime::submit,
            );
        }
        redacted += 1;
    }
    Ok(redacted)
}

/// Remove the rows of subagents whose conversation is gone.
async fn purge_subagents(db: &DatabaseConnection) -> Result<u64, DbErr> {
    let live = session_row::Entity::find()
        .select_only()
        .column(session_row::Column::ConversationId)
        .into_query();
    let gone = subagent_row::Entity::find()
        .filter(subagent_row::Column::ChildConversationId.not_in_subquery(live))
        .limit(100)
        .all(db)
        .await?;
    let mut removed = 0;
    for row in gone {
        let txn = crate::db::begin_write(db, session_row::Entity).await?;
        if session_row::Entity::find()
            .filter(session_row::Column::ConversationId.eq(&row.child_conversation_id))
            .one(&txn)
            .await?
            .is_none()
        {
            if row.deleted_at_ms.is_none() {
                subagent_store::delete_on(&txn, &row, jiff::Timestamp::now().as_millisecond())
                    .await
                    .map_err(store_error)?;
            }
            subagent_store::purge_on(&txn, &row.subagent_id)
                .await
                .map_err(store_error)?;
            desk_agent_data_store::agent_view_clock::bump_on(&txn, &row.root_conversation_id)
                .await?;
            removed += 1;
        }
        txn.commit().await?;
    }
    Ok(removed)
}

/// Empty a child conversation that unresolved device actions still keep.
async fn redact_child_on(
    txn: &DatabaseTransaction,
    row: &subagent_row::Model,
) -> Result<desk_diagnose_core::model_observability::permission::PendingWaitEnds, DbErr> {
    let Some(child) = session_row::Entity::find()
        .filter(session_row::Column::ConversationId.eq(&row.child_conversation_id))
        .filter(session_row::Column::ActorId.eq(&row.actor_id))
        .filter(session_row::Column::DeviceId.eq(&row.device_id))
        .one(txn)
        .await?
    else {
        return Ok(Default::default());
    };
    let mut session = PersistedAgentSession::decode_json(&child.state_json)
        .map_err(|error| DbErr::Custom(format!("invalid current child snapshot: {error}")))?;
    if session.turn_state.is_active() || session.agent_role.subagent().is_none() {
        return Err(invalid());
    }
    let wait_ends =
        desk_diagnose_core::model_observability::permission::PendingWaitEnds::collect_for_physical_delete(
            &session,
        );
    session.conversation.clear();
    session.ui_references = Default::default();
    session.thinking_prefix = Default::default();
    session.latest_model_context = None;
    session.model_context_state = Default::default();
    session.context_usage_basis = None;
    session.cache_projection = None;
    session.context_notices.clear();
    session.context_attachments.clear();
    session.visual_evidence.clear();
    session.focus_epoch.selected_attachment_ids.clear();
    session.capability_disclosure = Default::default();
    session
        .capability_disclosure
        .reset_for_input(session.input_revision);
    session.pending_visual_verification = None;
    session.task_status_projection = None;
    let projection = crate::agent_session_store::AgentSessionProjection::from_session(&session);
    session.version = child.version.checked_add(1).ok_or_else(invalid)?;
    let updated = crate::agent_session_store::apply_projection_to_update(
        session_row::Entity::update_many()
            .set(session_row::ActiveModel {
                state_json: Set(session.encode_json_for_storage().map_err(|_| invalid())?),
                version: Set(session.version),
                ..Default::default()
            })
            .filter(session_row::Column::Id.eq(child.id))
            .filter(session_row::Column::Version.eq(child.version))
            .filter(session_row::Column::LeaseToken.eq(child.lease_token)),
        &projection,
    )
    .exec(txn)
    .await?;
    if updated.rows_affected != 1 {
        return Err(invalid());
    }
    Ok(wait_ends)
}
