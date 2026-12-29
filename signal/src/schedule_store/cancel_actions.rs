//! Propagate a persisted occurrence cancellation to original device actions.
use super::{ScheduleStore, ScheduleStoreError, entity};
use crate::config::connection::DatabaseConnection;
use crate::entity::{agent_action_item as action, agent_schedule_run as run, agent_session};
use desk_agent_data_store::entity::{agent_subagent, agent_subagent_task};
use desk_agent_data_store::schedule::{CancelPropagationOutcome, database_now};
use desk_diagnose_core::session::{PersistedAgentSession, TriggerOrigin};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect, sea_query::Expr};

async fn stamp_cancel_propagated(
    db: &DatabaseConnection,
    run_row_id: i64,
    now_ms: i64,
) -> Result<bool, ScheduleStoreError> {
    let txn = crate::db::begin_write(db, run::Entity).await?;
    let Some(locked_run) = run::Entity::find_by_id(run_row_id).one(&txn).await? else {
        return Err(ScheduleStoreError::NotFound);
    };
    if locked_run.cancel_propagated_at.is_some() {
        txn.commit().await?;
        return Ok(false);
    }
    let updated = run::Entity::update_many()
        .col_expr(run::Column::CancelPropagatedAt, Expr::value(now_ms))
        .filter(run::Column::Id.eq(locked_run.id))
        .filter(run::Column::CancelPropagatedAt.is_null())
        .exec(&txn)
        .await?;
    txn.commit().await?;
    Ok(updated.rows_affected > 0)
}

impl ScheduleStore {
    /// Stop requests are monotonic and bound to original action identities. A
    /// completed action remains completed; no current execution grant is minted.
    pub async fn propagate_task_cancellation(
        &self,
        run_id: &str,
    ) -> Result<CancelPropagationOutcome, ScheduleStoreError> {
        let read_db = self.db.read();
        let work = run::Entity::find()
            .filter(run::Column::RunId.eq(run_id))
            .one(&read_db)
            .await?
            .ok_or(ScheduleStoreError::NotFound)?;
        if work.cancel_propagated_at.is_some() {
            return Ok(CancelPropagationOutcome::HandedOff);
        }
        if work.cancel_requested_at.is_none() {
            return Ok(CancelPropagationOutcome::Completed { count: 0 });
        }
        if work.conversation_id != work.run_id {
            if work.finished_at.is_some() || work.status == "cancelled" {
                let now_ms = database_now(&read_db).await?;
                return Ok(
                    if stamp_cancel_propagated(&self.db, work.id, now_ms).await? {
                        CancelPropagationOutcome::Completed { count: 0 }
                    } else {
                        CancelPropagationOutcome::HandedOff
                    },
                );
            }
            return Ok(CancelPropagationOutcome::Pending { count: 0 });
        }
        let task = entity::Entity::find()
            .filter(entity::Column::ScheduleId.eq(&work.schedule_id))
            .filter(entity::Column::OwnerUserId.eq(work.owner_user_id))
            .one(&read_db)
            .await?
            .ok_or(ScheduleStoreError::NotFound)?;
        if work.started_at.is_none() || task.kind != "fresh_task" {
            if work.finished_at.is_some() || work.status == "cancelled" {
                let now_ms = database_now(&read_db).await?;
                return Ok(
                    if stamp_cancel_propagated(&self.db, work.id, now_ms).await? {
                        CancelPropagationOutcome::Completed { count: 0 }
                    } else {
                        CancelPropagationOutcome::HandedOff
                    },
                );
            }
            return Ok(CancelPropagationOutcome::Pending { count: 0 });
        }
        let row = agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq(run_id))
            .one(&read_db)
            .await?
            .ok_or(ScheduleStoreError::NotFound)?;
        let session = PersistedAgentSession::decode_json(&row.state_json)
            .map_err(|_| ScheduleStoreError::Invalid)?;
        if session.trigger_origin != TriggerOrigin::ScheduledTask
            || session.actor_id != work.owner_user_id.to_string()
            || row.actor_id != session.actor_id
            || row.device_id != session.device_id
            || session.device_id != task.target_device_id
            || session.conversation_id != work.run_id
            || session.current_request_id.as_deref() != Some(run_id)
        {
            return Err(ScheduleStoreError::Conflict);
        }
        crate::agent_subagent_store::SubAgentStore::new(self.db.clone())
            .close_scheduled_source(run_id, &session.actor_id, &session.device_id)
            .await
            .map_err(|_| ScheduleStoreError::Conflict)?;
        let actions = action::Entity::find()
            .filter(action::Column::ConversationId.eq(run_id))
            .filter(action::Column::Kind.eq(crate::capability_grant_store::CAPABILITY_WORK_KIND))
            .filter(action::Column::CancelRequestedAt.is_null())
            .all(&self.db.read())
            .await?;
        let mut recorded = 0;
        let mut had_pending = false;
        for action in actions {
            if !matches!(
                action.status.as_str(),
                crate::capability_grant_store::CAPABILITY_WORK_DISPATCHING
                    | crate::capability_grant_store::CAPABILITY_WORK_OUTCOME_UNKNOWN
            ) || action.actor_id != session.actor_id
                || action.target_device_id.clone() != session.device_id
            {
                continue;
            }
            let key = format!("task-cancel:{}:{}", work.run_id, action.id);
            let result =
                crate::capability_grant_store::SignalCapabilityGrantStore::new(self.db.clone())
                    .request_computer_execution_cancel(
                        &action.action_request_id,
                        run_id,
                        &session.actor_id,
                        &session.device_id,
                        &key,
                        "Owner cancelled this scheduled occurrence",
                    )
                    .await;
            match result {
                Ok(true) => recorded += 1,
                Ok(false) => {}
                Err(_) => had_pending = true,
            }
        }
        let exec_now = sea_orm::prelude::DateTimeUtc::from_timestamp_millis(
            database_now(&self.db.read()).await?,
        )
        .ok_or(ScheduleStoreError::Invalid)?;
        let exec_tasks = crate::entity::agent_exec_task::Entity::find()
            .filter(crate::entity::agent_exec_task::Column::ConversationId.eq(run_id))
            .filter(crate::entity::agent_exec_task::Column::Status.is_in([
                "dispatching",
                "running",
                "unknown",
            ]))
            .filter(crate::entity::agent_exec_task::Column::CancelRequestedAt.is_null())
            .all(&self.db.read())
            .await?;
        for exec_task in exec_tasks {
            let updated = crate::entity::agent_exec_task::Entity::update_many()
                .col_expr(
                    crate::entity::agent_exec_task::Column::CancelRequestedAt,
                    Expr::value(Some(exec_now)),
                )
                .col_expr(
                    crate::entity::agent_exec_task::Column::CancelRequestedBy,
                    Expr::value(Some(session.actor_id.clone())),
                )
                .filter(crate::entity::agent_exec_task::Column::Id.eq(exec_task.id))
                .filter(crate::entity::agent_exec_task::Column::CancelRequestedAt.is_null())
                .exec(&self.db)
                .await?;
            if updated.rows_affected > 0 {
                recorded += 1;
            }
        }
        let now_ms = database_now(&self.db.read()).await?;
        let txn = crate::db::begin_write(&self.db, run::Entity).await?;
        let locked_run = run::Entity::find_by_id(work.id)
            .one(&txn)
            .await?
            .ok_or(ScheduleStoreError::NotFound)?;
        if locked_run.cancel_propagated_at.is_some() {
            txn.commit().await?;
            return Ok(CancelPropagationOutcome::HandedOff);
        }
        let open_exec = crate::entity::agent_exec_task::Entity::find()
            .select_only()
            .column(crate::entity::agent_exec_task::Column::Id)
            .filter(crate::entity::agent_exec_task::Column::ConversationId.eq(run_id))
            .filter(crate::entity::agent_exec_task::Column::Status.is_in([
                "dispatching",
                "running",
                "unknown",
            ]))
            .filter(crate::entity::agent_exec_task::Column::CancelRequestedAt.is_null())
            .limit(1)
            .into_tuple::<i64>()
            .one(&txn)
            .await?
            .is_some();
        let open_action = open_exec
            || action::Entity::find()
                .select_only()
                .column(action::Column::Id)
                .filter(action::Column::ConversationId.eq(run_id))
                .filter(
                    action::Column::Kind.eq(crate::capability_grant_store::CAPABILITY_WORK_KIND),
                )
                .filter(action::Column::CancelRequestedAt.is_null())
                .filter(action::Column::Status.is_in([
                    crate::capability_grant_store::CAPABILITY_WORK_DISPATCHING,
                    crate::capability_grant_store::CAPABILITY_WORK_OUTCOME_UNKNOWN,
                ]))
                .limit(1)
                .into_tuple::<i64>()
                .one(&txn)
                .await?
                .is_some();
        let live_subagent = agent_subagent::Entity::find()
            .select_only()
            .column(agent_subagent::Column::Id)
            .filter(agent_subagent::Column::RootConversationId.eq(run_id))
            .filter(agent_subagent::Column::DeletedAtMs.is_null())
            .limit(1)
            .into_tuple::<i64>()
            .one(&txn)
            .await?
            .is_some();
        let open_task = agent_subagent_task::Entity::find()
            .select_only()
            .column(agent_subagent_task::Column::Id)
            .filter(agent_subagent_task::Column::RootConversationId.eq(run_id))
            .filter(agent_subagent_task::Column::State.is_in(["todo", "in_progress", "blocked"]))
            .limit(1)
            .into_tuple::<i64>()
            .one(&txn)
            .await?
            .is_some();
        let session_active = if locked_run.finished_at.is_some() {
            false
        } else {
            match agent_session::Entity::find()
                .filter(agent_session::Column::ConversationId.eq(run_id))
                .one(&txn)
                .await?
            {
                None => false,
                Some(latest_row) => {
                    PersistedAgentSession::decode_boxed_json(&latest_row.state_json)
                        .map_err(|_| ScheduleStoreError::Invalid)?
                        .turn_state
                        .is_active()
                }
            }
        };
        if !had_pending && !open_action && !live_subagent && !open_task && !session_active {
            let updated = run::Entity::update_many()
                .col_expr(run::Column::CancelPropagatedAt, Expr::value(now_ms))
                .filter(run::Column::Id.eq(locked_run.id))
                .filter(run::Column::CancelPropagatedAt.is_null())
                .exec(&txn)
                .await?;
            txn.commit().await?;
            if updated.rows_affected == 0 {
                return Ok(CancelPropagationOutcome::HandedOff);
            }
            return Ok(CancelPropagationOutcome::Completed { count: recorded });
        }
        txn.commit().await?;
        Ok(CancelPropagationOutcome::Pending { count: recorded })
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{draft, store};
    use super::*;
    use desk_agent_data_store::entity_table::EntityTableExt;
    use desk_agent_data_store::schedule::scan_action_cancellations_once;
    use desk_agent_protocol::{AgentScope, schedule::ScheduledTaskKind};
    use desk_diagnose_core::session::TurnState;
    use sea_orm::{ActiveModelTrait, ConnectionTrait, Schema, Set};

    async fn insert_started_cancelled_fresh_run(
        db: &DatabaseConnection,
        run_id: &str,
        turn_state: TurnState,
        finished_at: Option<i64>,
    ) {
        let schema = Schema::new(db.get_database_backend());
        for mut table in [
            schema.entity_table(agent_session::Entity),
            schema.entity_table(action::Entity),
            schema.entity_table(crate::entity::agent_exec_task::Entity),
            schema.entity_table(agent_subagent::Entity),
            schema.entity_table(agent_subagent_task::Entity),
            schema.entity_table(desk_agent_data_store::entity::agent_delegation_group::Entity),
        ] {
            db.execute(table.if_not_exists()).await.unwrap();
        }
        let store = ScheduleStore::new(db.clone());
        let now = database_now(db).await.unwrap();
        let mut creation = draft();
        creation.client_create_key = format!("cancel-action-{run_id}");
        creation.kind = ScheduledTaskKind::FreshTask;
        let task = store.create_pending_task(1, &creation, now).await.unwrap();
        entity::Entity::update_many()
            .col_expr(entity::Column::Kind, Expr::value("fresh_task"))
            .col_expr(entity::Column::Status, Expr::value("active"))
            .filter(entity::Column::Id.eq(task.id))
            .exec(db)
            .await
            .unwrap();
        let now_rfc3339 = "2026-10-23T00:00:00Z";
        let mut session = PersistedAgentSession::new(
            run_id,
            "1",
            &creation.target_device_id,
            1,
            AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            now_rfc3339,
        );
        session.trigger_origin = TriggerOrigin::ScheduledTask;
        session.current_request_id = Some(run_id.into());
        session.turn_state = turn_state;
        let state_json = serde_json::to_string(&session).unwrap();
        let now_dt = sea_orm::prelude::DateTimeUtc::from_timestamp_millis(now).unwrap();
        agent_session::ActiveModel {
            conversation_id: Set(run_id.into()),
            actor_id: Set("1".into()),
            device_id: Set(creation.target_device_id.clone()),
            turn_state: Set(session.turn_state.as_str().into()),
            conversation_schema_version: Set(Some(i32::from(
                desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
            ))),
            state_json: Set(state_json),
            version: Set(1),
            lease_token: Set(0),
            created_at: Set(now_dt),
            updated_at: Set(now_dt),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        let task_snapshot = entity::Entity::find_by_id(task.id)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        run::ActiveModel {
            run_id: Set(run_id.into()),
            schedule_id: Set(task.schedule_id),
            owner_user_id: Set(1),
            occurrence_identity: Set(format!("{run_id}:1")),
            source: Set("scheduled".into()),
            scheduled_at: Set(Some(now)),
            requested_at: Set(now),
            schedule_revision: Set(task_snapshot.revision),
            recovery_epoch: Set(0),
            task_snapshot_json: Set(serde_json::to_string(&task_snapshot).unwrap()),
            conversation_id: Set(run_id.into()),
            turn_id: Set("turn-1".into()),
            status: Set(if finished_at.is_some() {
                "cancelled".into()
            } else {
                "running".into()
            }),
            start_deadline: Set(now + 60_000),
            lease_epoch: Set(1),
            attempt: Set(1),
            failure_accounted: Set(false),
            missed_count: Set(0),
            started_at: Set(Some(now)),
            finished_at: Set(finished_at),
            cancel_requested_at: Set(Some(now)),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
    }

    async fn insert_dispatched_action(db: &DatabaseConnection, run_id: &str, request_id: &str) {
        let now = database_now(db).await.unwrap();
        let now_dt = sea_orm::prelude::DateTimeUtc::from_timestamp_millis(now).unwrap();
        action::ActiveModel {
            kind: Set(crate::capability_grant_store::CAPABILITY_WORK_KIND.into()),
            action_request_id: Set(request_id.into()),
            conversation_id: Set(run_id.into()),
            turn_id: Set("turn-1".into()),
            tool_call_id: Set("call-1".into()),
            actor_id: Set("1".into()),
            target_device_id: Set("device-1".into()),
            status: Set(crate::capability_grant_store::CAPABILITY_WORK_DISPATCHING.into()),
            attempt: Set(1),
            draft_hash: Set("hash".into()),
            policy_revision: Set(1),
            is_side_effecting: Set(true),
            payload_json: Set("{}".into()),
            payload_schema_version: Set(1),
            completion_event_id: Set(format!("evt-{run_id}-{request_id}")),
            completion_delivery_state: Set("pending".into()),
            created_at: Set(now_dt),
            updated_at: Set(now_dt),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn active_turn_keeps_pending_until_settled_then_stops_rescanning() {
        let store = store().await;
        let run_id = "run-partial-pending";
        insert_started_cancelled_fresh_run(&store.db, run_id, TurnState::Running, None).await;
        insert_dispatched_action(&store.db, run_id, "req-open").await;

        let first = scan_action_cancellations_once(&store, 0).await.unwrap();
        assert_eq!(first.scanned, 1);
        assert_eq!(first.failed, 0);
        let row = run::Entity::find()
            .filter(run::Column::RunId.eq(run_id))
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.cancel_propagated_at, None);

        // Once the action is settled and run finishes, a restarted scan stamps cancel_propagated_at.
        action::Entity::update_many()
            .col_expr(action::Column::Status, Expr::value("cancelled"))
            .filter(action::Column::ConversationId.eq(run_id))
            .exec(&store.db)
            .await
            .unwrap();
        run::Entity::update_many()
            .col_expr(run::Column::FinishedAt, Expr::value(row.started_at))
            .col_expr(run::Column::Status, Expr::value("cancelled"))
            .filter(run::Column::Id.eq(row.id))
            .exec(&store.db)
            .await
            .unwrap();

        let restarted = ScheduleStore::new(store.db.clone());
        let second = scan_action_cancellations_once(&restarted, 0).await.unwrap();
        assert_eq!(second.scanned, 1);
        let row = run::Entity::find_by_id(row.id)
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        assert!(row.cancel_propagated_at.is_some());

        let third = scan_action_cancellations_once(&restarted, 0).await.unwrap();
        assert_eq!(third.scanned, 0);
    }

    #[tokio::test]
    async fn unpropagated_open_action_blocks_terminal_stamp() {
        let store = store().await;
        let run_id = "run-open-action";
        insert_started_cancelled_fresh_run(&store.db, run_id, TurnState::Cancelled, Some(1000))
            .await;
        insert_dispatched_action(&store.db, run_id, "invalid request id with spaces").await;

        let outcome = store.propagate_task_cancellation(run_id).await.unwrap();
        assert_eq!(outcome, CancelPropagationOutcome::Pending { count: 0 });
        let row = run::Entity::find()
            .filter(run::Column::RunId.eq(run_id))
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.cancel_propagated_at, None);
    }

    #[tokio::test]
    async fn cancelled_resume_run_stamps_cancel_propagated_at_and_stops_rescanning() {
        let store = store().await;
        let now = database_now(&store.db).await.unwrap();
        let mut creation = draft();
        creation.client_create_key = "cancel-resume-1".into();
        let task = store.create_pending_task(1, &creation, now).await.unwrap();
        let task_snapshot = entity::Entity::find_by_id(task.id)
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        let inserted = run::ActiveModel {
            run_id: Set("run-resume-1".into()),
            schedule_id: Set(task.schedule_id),
            owner_user_id: Set(1),
            occurrence_identity: Set("run-resume-1:1".into()),
            source: Set("scheduled".into()),
            scheduled_at: Set(Some(now)),
            requested_at: Set(now),
            schedule_revision: Set(task_snapshot.revision),
            recovery_epoch: Set(0),
            task_snapshot_json: Set(serde_json::to_string(&task_snapshot).unwrap()),
            conversation_id: Set("conv-parent".into()),
            turn_id: Set("turn-1".into()),
            status: Set("cancelled".into()),
            start_deadline: Set(now + 60_000),
            lease_epoch: Set(1),
            attempt: Set(1),
            failure_accounted: Set(false),
            missed_count: Set(0),
            started_at: Set(Some(now)),
            finished_at: Set(Some(now + 100)),
            cancel_requested_at: Set(Some(now)),
            cancel_propagated_at: Set(None),
            created_at: Set(now),
            updated_at: Set(now + 100),
            ..Default::default()
        }
        .insert(&store.db)
        .await
        .unwrap();

        let first = scan_action_cancellations_once(&store, 0).await.unwrap();
        assert_eq!(first.scanned, 1);
        let updated = run::Entity::find_by_id(inserted.id)
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        assert!(updated.cancel_propagated_at.is_some());

        let second = scan_action_cancellations_once(&store, 0).await.unwrap();
        assert_eq!(second.scanned, 0);
    }
}
