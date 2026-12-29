//! What the owner sees of subagents, and the owner's own controls: list a
//! subagent's tasks, cancel one, delete a subagent and mark its ended tasks
//! read. Each control runs under the main conversation's owner scope.
use super::*;
use desk_agent_data_store::subagent_store::{self, TaskChange, TaskScope};
use desk_agent_protocol::ai_agent::subagent::{
    AiAgentDelegationSnapshot, AiAgentSubAgentSummary, AiAgentSubAgentTaskCancelResult,
    AiAgentSubAgentTaskPage, MAX_SUBAGENT_TASK_PAGE_SIZE, SubAgentTaskState,
};
use desk_diagnose_core::subagent::tools::TaskQuery;
use sea_orm::TransactionTrait;

/// A subagent session's own subagent row, live or deleted.
pub(crate) async fn summary_on<C: ConnectionTrait>(
    db: &C,
    row: &desk_agent_data_store::entity::agent_subagent::Model,
) -> Result<AiAgentSubAgentSummary, DbErr> {
    let child = tools::child_session_on(db, row).await?;
    Ok(AiAgentSubAgentSummary {
        subagent_id: row.subagent_id.clone(),
        child_session_id: row.child_conversation_id.clone(),
        name: row.name.clone(),
        device_refs: subagent_store::devices(row).map_err(store_error)?,
        version: u64::try_from(row.version).map_err(|_| invalid())?,
        unfinished_tasks: u32::try_from(
            subagent_store::unfinished_count_on(db, &row.subagent_id)
                .await
                .map_err(store_error)?,
        )
        .unwrap_or(u32::MAX),
        active_turn: child.turn_state.is_active(),
        pending_question: child
            .owner_question
            .as_ref()
            .is_some_and(|question| question.open),
        pending_approval: child.terminal_permission_request_id.is_some()
            || child.decision_pause.is_some(),
        waiting_device_ref: desk_diagnose_core::subagent::wait::waiting_device_ref(&child),
        unread_tasks: u32::try_from(
            subagent_store::unread_count_on(db, row)
                .await
                .map_err(store_error)?,
        )
        .unwrap_or(u32::MAX),
        created_at: subagent_store::rfc3339(row.created_at),
        updated_at: subagent_store::rfc3339(row.updated_at),
    })
}

/// The subagent tab bar of a main conversation, or a child session's link
/// back to its main conversation.
pub(crate) async fn snapshot_on<C: ConnectionTrait>(
    db: &C,
    session: &PersistedAgentSession,
) -> Result<AiAgentDelegationSnapshot, DbErr> {
    if let Some(identity) = session.agent_role.subagent() {
        return Ok(AiAgentDelegationSnapshot {
            parent_session_id: Some(identity.root_conversation_id.clone()),
            subagent_id: Some(identity.subagent_id.clone()),
            subagents: Vec::new(),
        });
    }
    if !session.agent_role.can_create_subagents() {
        return Ok(Default::default());
    }
    let mut subagents = Vec::new();
    for row in subagent_store::persistent_on(db, &session.conversation_id, &session.actor_id)
        .await
        .map_err(store_error)?
    {
        subagents.push(summary_on(db, &row).await?);
    }
    Ok(AiAgentDelegationSnapshot {
        parent_session_id: None,
        subagent_id: None,
        subagents,
    })
}

impl SubAgentStore {
    async fn owner_subagent_on(
        txn: &crate::config::connection::DatabaseTransaction,
        root: &str,
        actor: &str,
        device: &str,
        subagent_id: &str,
    ) -> Result<desk_agent_data_store::entity::agent_subagent::Model, DbErr> {
        parent_on(txn, root, actor, device).await?;
        let row = subagent_store::find_on(txn, root, actor, subagent_id)
            .await
            .map_err(store_error)?;
        if row.device_id != device {
            return Err(invalid());
        }
        Ok(row)
    }

    pub async fn tasks_for_owner(
        &self,
        root: &str,
        actor: &str,
        device: &str,
        subagent_id: &str,
        cursor: Option<String>,
        limit: Option<u32>,
    ) -> Result<AiAgentSubAgentTaskPage, DbErr> {
        let txn = self.db.read().begin().await?;
        let row = Self::owner_subagent_on(&txn, root, actor, device, subagent_id).await?;
        let query = TaskQuery {
            subagent_id: None,
            states: Vec::new(),
            cursor,
            limit: limit.unwrap_or(20).clamp(1, MAX_SUBAGENT_TASK_PAGE_SIZE),
        };
        let page =
            subagent_store::tasks_page_on(&txn, TaskScope::SubAgent(&row.subagent_id), &query)
                .await
                .map_err(store_error)?;
        let _ = txn.rollback().await;
        Ok(page)
    }

    pub async fn cancel_task_for_owner(
        &self,
        root: &str,
        actor: &str,
        device: &str,
        subagent_id: &str,
        task_id: &str,
        expected_revision: u64,
    ) -> Result<AiAgentSubAgentTaskCancelResult, DbErr> {
        let txn = crate::db::begin_write(&self.db, session_row::Entity).await?;
        let row = Self::owner_subagent_on(&txn, root, actor, device, subagent_id).await?;
        let task = subagent_store::task_on(&txn, &row.subagent_id, task_id)
            .await
            .map_err(store_error)?;
        let label = subagent_store::creation_label(&row).map_err(store_error)?;
        let now = desk_agent_data_store::datetime::utc_now();
        let now_ms = now.timestamp_millis();
        let (task, updated_row) = subagent_store::change_task_on(
            &txn,
            &row,
            &task,
            TaskChange {
                expected_revision,
                state: SubAgentTaskState::Cancelled,
                result: None,
                by: TaskActor::Owner,
            },
            &label,
            now_ms,
        )
        .await
        .map_err(store_error)?;
        let remaining = subagent_store::unfinished_count_on(&txn, &updated_row.subagent_id)
            .await
            .map_err(store_error)?;
        let has_input =
            subagent_store::has_pending_non_cancel_input_on(&txn, &updated_row.subagent_id)
                .await
                .map_err(store_error)?;
        let (subagent_stopped, wait_ends) = if remaining == 0 && !has_input {
            let (_, wait_ends) = deletion::stop_subagent_on(
                &txn,
                &updated_row,
                TaskActor::Owner,
                &format!("cancel_task:{}", task.task_id),
                now,
                native_cancel::Services::Keep,
            )
            .await?;
            (true, wait_ends)
        } else {
            (false, Default::default())
        };
        let view = subagent_store::task_view(&task).map_err(store_error)?;
        desk_agent_data_store::agent_view_clock::bump_on(&txn, root).await?;
        txn.commit().await?;
        if !wait_ends.is_empty() {
            wait_ends.submit(now_ms, crate::model_metrics::runtime::submit);
        }
        Ok(AiAgentSubAgentTaskCancelResult {
            task: view,
            subagent_stopped,
        })
    }

    /// Delete a subagent: its unfinished tasks are cancelled, pending input is
    /// voided, its current turn and actions are stopped, and the main agent
    /// is told. Its conversation stays readable until retention removes it.
    pub async fn delete_for_owner(
        &self,
        root: &str,
        actor: &str,
        device: &str,
        subagent_id: &str,
        expected_version: u64,
    ) -> Result<(), DbErr> {
        let txn = crate::db::begin_write(&self.db, session_row::Entity).await?;
        let row = Self::owner_subagent_on(&txn, root, actor, device, subagent_id).await?;
        if u64::try_from(row.version).ok() != Some(expected_version) {
            return Err(store_error(
                desk_agent_data_store::AgentStoreError::Invalid(
                    "The subagent changed; reload it and try again.",
                ),
            ));
        }
        let now_ms = desk_agent_data_store::datetime::utc_now().timestamp_millis();
        let wait_ends = deletion::delete_subagent_on(&txn, &row, now_ms).await?;
        desk_agent_data_store::agent_view_clock::bump_on(&txn, root).await?;
        txn.commit().await?;
        if !wait_ends.is_empty() {
            wait_ends.submit(now_ms, crate::model_metrics::runtime::submit);
        }
        Ok(())
    }

    pub async fn mark_read_for_owner(
        &self,
        root: &str,
        actor: &str,
        device: &str,
        subagent_id: &str,
        task_ids: &[String],
    ) -> Result<AiAgentSubAgentSummary, DbErr> {
        let txn = crate::db::begin_write(&self.db, session_row::Entity).await?;
        let row = Self::owner_subagent_on(&txn, root, actor, device, subagent_id).await?;
        let now_ms = desk_agent_data_store::datetime::utc_now().timestamp_millis();
        let changed = subagent_store::mark_read_on(&txn, &row, task_ids, now_ms)
            .await
            .map_err(store_error)?;
        let summary = summary_on(&txn, &row).await?;
        if changed {
            desk_agent_data_store::agent_view_clock::bump_on(&txn, root).await?;
            txn.commit().await?;
        }
        Ok(summary)
    }
}
