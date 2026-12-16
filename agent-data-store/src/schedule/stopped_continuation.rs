//! A main stop ends the scheduled run bound to the conversation. The stop
//! releases the binding and records the run's cancellation; the run settles
//! once its turn has no unsent or dispatching action left, in the stop
//! itself or, for a running run, after its lease lapsed.
use super::{
    ScheduleStoreError,
    authority::authority_now,
    session::{ActionClass, ActionFilter, OrgMode, ScheduleHostStores, SessionKey},
    settlement::{Settlement, open_settlement_scope, settle_on},
};
use crate::entity::{agent_schedule as entity, agent_schedule_run as run};
use desk_agent_protocol::schedule::ScheduledRunStatus;
use desk_diagnose_core::session::PersistedAgentSession;
use sea_orm::{
    ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QuerySelect, sea_query::Expr,
};

/// Opens the settlement scope and locks the task of the run a stopping
/// conversation is bound to. The stop calls it before it writes the session
/// row: owner scope -> conversation -> task -> session -> run.
pub async fn lock_stopped_task_on<C: ConnectionTrait, H: ScheduleHostStores<C>>(
    host: &H,
    txn: &C,
    run_id: &str,
) -> Result<Option<Box<H::NativeScope>>, ScheduleStoreError> {
    let history = open_settlement_scope(host, txn, run_id).await?;
    lock_task(txn, run_id).await?;
    Ok(history)
}

/// Records the cancellation of the run the stop released and settles it when
/// its turn allows. The caller locked the task with [`lock_stopped_task_on`]
/// and wrote the released session. `None` leaves the run for recovery.
pub async fn cancel_stopped_run_on<C: ConnectionTrait, H: ScheduleHostStores<C>>(
    host: &H,
    txn: &C,
    history: Option<&H::NativeScope>,
    run_id: &str,
) -> Result<Option<run::Model>, ScheduleStoreError> {
    let now = authority_now(txn).await?;
    // An earlier cancellation of this run keeps its time.
    run::Entity::update_many()
        .col_expr(run::Column::CancelRequestedAt, Expr::value(now))
        .col_expr(run::Column::UpdatedAt, Expr::value(now))
        .filter(run::Column::RunId.eq(run_id))
        .filter(run::Column::CancelRequestedAt.is_null())
        .filter(run::Column::FailureAccounted.eq(false))
        .exec(txn)
        .await?;
    settle_locked(host, txn, history, run_id, now, None).await
}

/// Recovers an unbound run. A concurrent settlement may have released the
/// binding between the run and session reads. Otherwise only a recorded stop
/// can settle it, after its lease lapses and dispatching actions finish.
pub async fn settle_stopped_continuation_on<C: ConnectionTrait, H: ScheduleHostStores<C>>(
    host: &H,
    txn: &C,
    observed: &run::Model,
) -> Result<Option<run::Model>, ScheduleStoreError> {
    let run_id = &observed.run_id;
    let history = open_settlement_scope(host, txn, run_id).await?;
    lock_task(txn, run_id).await?;
    let now = authority_now(txn).await?;
    settle_locked(host, txn, history.as_deref(), run_id, now, Some(observed)).await
}

async fn lock_task<C: ConnectionTrait>(txn: &C, run_id: &str) -> Result<(), ScheduleStoreError> {
    let work = run::Entity::find()
        .filter(run::Column::RunId.eq(run_id))
        .one(txn)
        .await?
        .ok_or(ScheduleStoreError::NotFound)?;
    let locked = entity::Entity::update_many()
        .col_expr(
            entity::Column::Revision,
            Expr::col(entity::Column::Revision),
        )
        .filter(entity::Column::ScheduleId.eq(&work.schedule_id))
        .filter(entity::Column::OwnerUserId.eq(work.owner_user_id))
        .exec(txn)
        .await?;
    if locked.rows_affected != 1 {
        return Err(ScheduleStoreError::Conflict);
    }
    Ok(())
}

async fn settle_locked<C: ConnectionTrait, H: ScheduleHostStores<C>>(
    host: &H,
    txn: &C,
    history: Option<&H::NativeScope>,
    run_id: &str,
    now: i64,
    recovery: Option<&run::Model>,
) -> Result<Option<run::Model>, ScheduleStoreError> {
    let initial = run::Entity::find()
        .filter(run::Column::RunId.eq(run_id))
        .one(txn)
        .await?
        .ok_or(ScheduleStoreError::NotFound)?;
    let task = entity::Entity::find()
        .filter(entity::Column::ScheduleId.eq(&initial.schedule_id))
        .one(txn)
        .await?
        .ok_or(ScheduleStoreError::NotFound)?;
    let owner = initial.owner_user_id.to_string();
    let row = host
        .find_session(
            txn,
            SessionKey::Conversation {
                conversation: &initial.conversation_id,
                actor: Some(&owner),
                device: None,
            },
            OrgMode::Any,
            false,
        )
        .await?
        .ok_or(ScheduleStoreError::NotFound)?;
    let session = PersistedAgentSession::decode_json(&row.state_json)
        .map_err(|_| ScheduleStoreError::Invalid)?;
    let work = run::Entity::find_by_id(initial.id)
        .lock_exclusive()
        .one(txn)
        .await?
        .ok_or(ScheduleStoreError::NotFound)?;
    if task.kind != "conversation_resume"
        || session
            .scheduled_request
            .as_ref()
            .is_some_and(|binding| binding.run_id == run_id)
    {
        return Err(ScheduleStoreError::Conflict);
    }
    if let Some(observed) = recovery {
        if work.owner_user_id != observed.owner_user_id
            || work.lease_epoch != observed.lease_epoch
            || work.lease_owner != observed.lease_owner
        {
            return Err(ScheduleStoreError::Conflict);
        }
        if work.failure_accounted
            && matches!(
                work.status.as_str(),
                "succeeded" | "failed" | "cancelled" | "outcome_unknown"
            )
        {
            return Ok(Some(work));
        }
    }
    if work.failure_accounted
        || work.cancel_requested_at.is_none()
        || !matches!(work.status.as_str(), "running" | "awaiting_permission")
        || task.active_run_id.as_deref() != Some(run_id)
    {
        return Err(ScheduleStoreError::Conflict);
    }
    // A running run's executor may still be ending its turn.
    if work.status == "running" && work.lease_deadline.is_none_or(|deadline| deadline > now) {
        return Ok(None);
    }
    // Only this turn can hold unfinished actions: an earlier turn of the run
    // ended in an approval wait, which every action reached terminal first.
    desk_diagnose_core::future::boxed(|| {
        host.withdraw_unsent_on(txn, &work.conversation_id, &work.turn_id, now)
    })
    .await?;
    let actions = host
        .find_actions(
            txn,
            &work.conversation_id,
            ActionFilter {
                turn: Some(&work.turn_id),
                ..ActionFilter::default()
            },
            true,
        )
        .await?;
    if actions
        .iter()
        .any(|action| matches!(action.class, ActionClass::Dispatching | ActionClass::Open))
    {
        return Ok(None);
    }
    let unknown = actions
        .iter()
        .any(|action| action.class == ActionClass::OutcomeUnknown);
    let (outcome, error_kind) = if unknown {
        (ScheduledRunStatus::OutcomeUnknown, "outcome_unknown")
    } else {
        (ScheduledRunStatus::Cancelled, "cancelled")
    };
    settle_on(
        host,
        txn,
        history,
        Settlement {
            work,
            now,
            outcome,
            offline_timeout: false,
            error_kind: Some(error_kind.into()),
            result_ref: None,
        },
    )
    .await
    .map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::test_host::{Call, Recorder, continuation_rows, continuation_session};
    use sea_orm::{Database, DatabaseConnection};

    async fn rows(
        status: &str,
        lease_deadline: Option<i64>,
        cancel_requested: bool,
    ) -> DatabaseConnection {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        continuation_rows(&db, status, lease_deadline, cancel_requested, None).await;
        entity::Entity::update_many()
            .col_expr(
                entity::Column::SpecJson,
                Expr::value(
                    r#"{"schema_version":1,"rule":{"kind":"once","at":"2026-11-13T00:00:00Z"}}"#,
                ),
            )
            .exec(&db)
            .await
            .unwrap();
        db
    }

    async fn stored(db: &DatabaseConnection) -> (run::Model, entity::Model) {
        (
            run::Entity::find().one(db).await.unwrap().unwrap(),
            entity::Entity::find().one(db).await.unwrap().unwrap(),
        )
    }

    fn host(actions: &[ActionClass]) -> Recorder {
        let mut host = Recorder::new(continuation_session());
        host.actions = actions.to_vec();
        host
    }

    /// The stopped run settles as cancelled, or as outcome unknown when its
    /// turn left one, after the unsent actions of that turn were withdrawn.
    #[tokio::test]
    async fn a_released_run_settles_by_what_its_turn_left() {
        use ActionClass::*;
        for (status, actions, expected) in [
            (
                "awaiting_permission",
                vec![Succeeded, Withdrawn],
                "cancelled",
            ),
            ("running", vec![Failed, LegacyClosed], "cancelled"),
            (
                "running",
                vec![Succeeded, OutcomeUnknown],
                "outcome_unknown",
            ),
        ] {
            let lease = (status == "running").then_some(1);
            let db = rows(status, lease, true).await;
            let host = host(&actions);
            let (observed, _) = stored(&db).await;
            let settled = settle_stopped_continuation_on(&host, &db, &observed)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(settled.status, expected, "{status} {actions:?}");
            assert!(settled.failure_accounted);
            assert_eq!(settled.error_kind.as_deref(), Some(expected));
            let (_, task) = stored(&db).await;
            assert_eq!(task.active_run_id, None);
            assert!(
                host.calls()
                    .contains(&Call::Withdraw("source".into(), "turn".into()))
            );
        }
    }

    /// A live lease or a dispatching action of the turn leaves the run for a
    /// later recovery; nothing of the run or its task changes.
    #[tokio::test]
    async fn a_live_lease_or_a_dispatching_action_waits() {
        for (lease, actions) in [
            (i64::MAX, vec![ActionClass::Succeeded]),
            (1, vec![ActionClass::Succeeded, ActionClass::Dispatching]),
            (1, vec![ActionClass::Open]),
        ] {
            let db = rows("running", Some(lease), true).await;
            let before = stored(&db).await;
            assert!(
                settle_stopped_continuation_on(&host(&actions), &db, &before.0)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert_eq!(stored(&db).await, before);
        }
    }

    /// Only a run a stop released settles here: a run its conversation still
    /// binds, or one without a recorded cancellation, is refused.
    #[tokio::test]
    async fn a_run_the_stop_did_not_release_is_refused() {
        for bound in [true, false] {
            let db = rows("awaiting_permission", None, bound).await;
            let mut host = host(&[]);
            if bound {
                host.session.scheduled_request = Some(Box::new(
                    desk_diagnose_core::ai_agent::scheduled_retrieval::ScheduledRequestBinding {
                        schedule_id: "task".into(),
                        run_id: "run".into(),
                        execution_target: desk_diagnose_core::dynamic_run::AgentInputTarget::fixed(
                            "device".into(),
                        ),
                        original_read_context: None,
                        recorded_at_unix_ms: 1,
                    },
                ));
            }
            let (observed, _) = stored(&db).await;
            assert!(matches!(
                settle_stopped_continuation_on(&host, &db, &observed).await,
                Err(ScheduleStoreError::Conflict)
            ));
        }
    }

    /// The stop records the run's cancellation and settles a waiting run in
    /// its own transaction.
    #[tokio::test]
    async fn the_stop_records_the_cancellation_and_settles_a_waiting_run() {
        let db = rows("awaiting_permission", None, false).await;
        let host = host(&[ActionClass::Succeeded]);
        let history = lock_stopped_task_on(&host, &db, "run").await.unwrap();
        let settled = cancel_stopped_run_on(&host, &db, history.as_deref(), "run")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(settled.status, "cancelled");
        assert!(settled.cancel_requested_at.is_some());
    }
}
