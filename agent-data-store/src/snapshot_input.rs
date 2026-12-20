//! The caller must hold the session write fence in the same transaction.
//! A failed claim rolls back the boundary along with the native input.
pub mod reports;
use crate::entity::agent_snapshot_input::{ActiveModel, Column, Entity, Model};
use desk_diagnose_core::session::PersistedAgentSession;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder,
    Set, sea_query::Expr,
};

pub async fn latest(db: &impl ConnectionTrait, conversation: &str) -> Result<Option<Model>, DbErr> {
    Entity::find()
        .filter(Column::ConversationId.eq(conversation))
        .order_by_desc(Column::SnapshotInputSeq)
        .one(db)
        .await
}

/// The native id is minted by the intake, not by the model loop.
pub async fn admit(
    txn: &impl ConnectionTrait,
    session: &PersistedAgentSession,
    kind: &str,
    event: &str,
) -> Result<i64, DbErr> {
    let conversation = &session.conversation_id;
    let lease = i64::try_from(session.lease_token)
        .map_err(|_| DbErr::Custom("snapshot lease exhausted".into()))?;
    let previous = latest(txn, conversation).await?;
    let mut seq = 1;
    if let Some(prior) = previous {
        if prior.actor_id != session.actor_id
            || prior.lease_token > lease
            || prior.state == "deleted"
        {
            return Err(DbErr::Custom("snapshot input is no longer owned".into()));
        }
        if prior.trigger_id == event && prior.trigger_kind == kind {
            if prior.state != "open" {
                return Err(DbErr::Custom("snapshot input is sealed".into()));
            }
            let seq = prior.snapshot_input_seq;
            if prior.lease_token != lease {
                let mut row: ActiveModel = prior.into();
                row.lease_token = Set(lease);
                row.update(txn).await?;
            }
            return Ok(seq);
        }
        seq = prior
            .snapshot_input_seq
            .checked_add(1)
            .ok_or_else(|| DbErr::Custom("snapshot input sequence exhausted".into()))?;
        if prior.state == "open" {
            seal(txn, &prior).await?;
        }
    }
    ActiveModel {
        conversation_id: Set(conversation.clone()),
        snapshot_input_seq: Set(seq),
        actor_id: Set(session.actor_id.clone()),
        trigger_kind: Set(kind.to_owned()),
        trigger_id: Set(event.to_owned()),
        request_id: Set(session.current_request_id.clone()),
        input_revision: Set(i64::try_from(session.input_revision)
            .map_err(|_| DbErr::Custom("snapshot input revision exhausted".into()))?),
        lease_token: Set(lease),
        state: Set("open".into()),
        coverage_incomplete: Set(false),
        net_change: Set(None),
    }
    .insert(txn)
    .await?;
    Ok(seq)
}

pub async fn claim(
    txn: &impl ConnectionTrait,
    session: &PersistedAgentSession,
    event: &str,
) -> Result<(), DbErr> {
    if let Some(kind) = session.trigger_origin.snapshot_trigger_kind() {
        admit(txn, session, kind, event).await?;
    }
    Ok(())
}

use crate::entity::agent_snapshot_root as root;
use desk_agent_protocol::{
    authz::{FileRecoveryRegistration, SnapshotInput},
    exec::ExecSnapshotRoot,
};

/// Called with the session write fence. Serialize against bind before
/// enumerating roots so a late dispatch cannot be lost.
async fn seal(txn: &impl ConnectionTrait, row: &Model) -> Result<(), DbErr> {
    let updated = Entity::update_many()
        .col_expr(Column::State, Expr::value("sealing"))
        .filter(Column::ConversationId.eq(&row.conversation_id))
        .filter(Column::SnapshotInputSeq.eq(row.snapshot_input_seq))
        .filter(Column::LeaseToken.eq(row.lease_token))
        .filter(Column::State.eq("open"))
        .exec(txn)
        .await?;
    if updated.rows_affected == 0 {
        return Ok(());
    }
    let roots = root::Entity::update_many()
        .col_expr(root::Column::State, Expr::value("seal"))
        .filter(root::Column::ConversationId.eq(&row.conversation_id))
        .filter(root::Column::SnapshotInputSeq.eq(row.snapshot_input_seq))
        .filter(root::Column::State.eq("open"))
        .exec(txn)
        .await?;
    if roots.rows_affected == 0 {
        Entity::update_many()
            .col_expr(Column::State, Expr::value("settled"))
            .col_expr(
                Column::NetChange,
                Expr::case(Column::CoverageIncomplete.eq(true), "unknown")
                    .finally("unchanged")
                    .into(),
            )
            .filter(Column::ConversationId.eq(&row.conversation_id))
            .filter(Column::SnapshotInputSeq.eq(row.snapshot_input_seq))
            .exec(txn)
            .await?;
    }
    Ok(())
}

pub async fn claim_goal(
    txn: &impl ConnectionTrait,
    session: &PersistedAgentSession,
    goal: &mut desk_diagnose_core::goal::GoalRun,
) -> Result<(), DbErr> {
    if let Some((reason, version)) = goal.snapshot_wake.take() {
        let event = format!("{}:{reason:?}:{version}", goal.goal_id);
        admit(txn, session, "goal_wake", &event).await?;
    } else if let Some(current) = latest(txn, &session.conversation_id)
        .await?
        .filter(|r| r.state == "open" && r.input_revision as u64 == session.input_revision)
    {
        admit(txn, session, &current.trigger_kind, &current.trigger_id).await?;
    } else {
        admit(
            txn,
            session,
            "goal",
            // A scheduled input can seal an earlier interval for this goal.
            // Reclaims of the same segment share its native sequence.
            &format!(
                "{}:{}:{}",
                goal.goal_id, goal.source_message_id, goal.slice_seq
            ),
        )
        .await?;
    }
    Ok(())
}

pub async fn close(
    txn: &impl ConnectionTrait,
    session: &PersistedAgentSession,
) -> Result<(), DbErr> {
    reports::acknowledge(txn, session).await?;
    use desk_diagnose_core::session::TurnState;
    if !matches!(session.turn_state, TurnState::Idle | TurnState::Cancelled) {
        return Ok(());
    }
    let Some(row) = latest(txn, &session.conversation_id).await? else {
        return Ok(());
    };
    if row.state != "open" || row.lease_token != session.lease_token as i64 {
        return Ok(());
    }
    seal(txn, &row).await
}

/// Resolve only a native writer whose original turn still owns the interval.
/// A queued Provider must not attach to a newer input by conversation alone.
pub async fn native_writer(
    db: &(impl ConnectionTrait + sea_orm::TransactionTrait),
    actor: &str,
    plan: &desk_agent_protocol::computer_use::SealedComputerActionPlan,
    registration: &FileRecoveryRegistration,
) -> Result<SnapshotInput, DbErr> {
    let turn = plan.turn_scope.as_ref().ok_or_else(invalid)?;
    let operation = format!("{}:{}", plan.work_id, plan.action_request_id);
    let tx = db.begin().await?;
    let binding = bind_on(
        &tx,
        Dispatch {
            conversation: &turn.conversation_id,
            actor,
            device: &plan.device_id,
            lease: turn.lease_token,
            registration: Some(registration),
            roots: &[],
            generation: &operation,
        },
        Some(turn.input_revision),
    )
    .await?;
    sea_orm::TransactionSession::commit(tx).await?;
    Ok(binding)
}

pub struct Dispatch<'a> {
    pub conversation: &'a str,
    pub actor: &'a str,
    pub device: &'a str,
    pub lease: u64,
    pub registration: Option<&'a FileRecoveryRegistration>,
    pub roots: &'a [ExecSnapshotRoot],
    pub generation: &'a str,
}

fn invalid() -> DbErr {
    DbErr::Custom("snapshot input is no longer current".into())
}
/// Serialize on the original input row before enumerating its roots. A
/// concurrent seal cannot miss a newly admitted operation.
pub async fn bind(
    txn: &impl ConnectionTrait,
    dispatch: Dispatch<'_>,
) -> Result<SnapshotInput, DbErr> {
    bind_on(txn, dispatch, None).await
}

async fn bind_on(
    txn: &impl ConnectionTrait,
    dispatch: Dispatch<'_>,
    native_revision: Option<u64>,
) -> Result<SnapshotInput, DbErr> {
    let Dispatch {
        conversation,
        actor,
        device,
        lease,
        registration,
        roots,
        generation,
    } = dispatch;
    let lease = i64::try_from(lease).map_err(|_| invalid())?;
    let affected = Entity::update_many()
        .col_expr(Column::LeaseToken, Expr::value(lease))
        .filter(Column::ConversationId.eq(conversation))
        .filter(Column::ActorId.eq(actor))
        .filter(Column::State.eq("open"))
        .filter(Column::LeaseToken.eq(lease))
        .exec(txn)
        .await?;
    if affected.rows_affected != 1 {
        return Err(invalid());
    }
    let input = latest(txn, conversation).await?.ok_or_else(invalid)?;
    if native_revision.is_some_and(|revision| revision != input.input_revision as u64) {
        return Err(invalid());
    }
    let seq = input.snapshot_input_seq;
    let mut binding = SnapshotInput {
        seq: seq as u64,
        operations: vec![],
    };
    let Some(registration) = registration else {
        Entity::update_many()
            .col_expr(Column::CoverageIncomplete, Expr::value(true))
            .filter(Column::ConversationId.eq(conversation))
            .filter(Column::SnapshotInputSeq.eq(seq))
            .exec(txn)
            .await?;
        return Ok(binding);
    };
    let epoch = i64::try_from(registration.execution_epoch).map_err(|_| invalid())?;
    let existing = root::Entity::find()
        .filter(root::Column::ConversationId.eq(conversation))
        .filter(root::Column::SnapshotInputSeq.eq(seq))
        .all(txn)
        .await?;
    // A null target groups native operations by device and epoch. It never
    // authorizes a directory scan and has no model-visible report.
    let mut count = existing.iter().filter(|r| r.root_json != "null").count();
    for target in roots.iter().map(Some).chain(native_revision.map(|_| None)) {
        let frozen = serde_json::to_string(&target).map_err(|_| invalid())?;
        if let Some(row) = existing.iter().find(|r| {
            r.device_id == device
                && r.root_json == frozen
                && r.authority == registration.authority
                && r.os_user == registration.os_user
                && r.execution_epoch == epoch
        }) {
            let mut generations: Vec<String> =
                serde_json::from_str(&row.generations_json).map_err(|_| invalid())?;
            if !generations.iter().any(|g| g == generation) {
                generations.push(generation.to_string());
                let mut update: root::ActiveModel = row.clone().into();
                update.generations_json =
                    Set(serde_json::to_string(&generations).map_err(|_| invalid())?);
                update.update(txn).await?;
            }
            binding.operations.push(row.operation_id.clone());
            continue;
        }
        if target.is_some() && count >= desk_agent_protocol::exec::MAX_EXEC_SNAPSHOT_ROOTS {
            return Err(DbErr::Custom("snapshot root capacity exceeded".into()));
        }
        count += 1;
        let operation = uuid::Uuid::new_v4().to_string();
        root::ActiveModel {
            operation_id: Set(operation.clone()),
            conversation_id: Set(conversation.into()),
            snapshot_input_seq: Set(seq),
            actor_id: Set(actor.into()),
            device_id: Set(device.into()),
            authority: Set(registration.authority.clone()),
            os_user: Set(registration.os_user.clone()),
            execution_epoch: Set(epoch),
            root_json: Set(frozen),
            generations_json: Set(serde_json::to_string(&[generation]).map_err(|_| invalid())?),
            state: Set("open".into()),
            claim_revision: Set(0),
            next_attempt_ms: Set(0),
            report_json: Set(None),
            projected: Set(false),
        }
        .insert(txn)
        .await?;
        binding.operations.push(operation);
    }
    Ok(binding)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_table::EntityTableExt;
    use sea_orm::{Schema, TransactionTrait};
    #[tokio::test]
    async fn claim_retry_rollback_and_delayed_event_cannot_reopen_the_previous_interval() {
        let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
        db.execute(&Schema::new(db.get_database_backend()).entity_table(Entity))
            .await
            .unwrap();
        db.execute(&Schema::new(db.get_database_backend()).entity_table(root::Entity))
            .await
            .unwrap();
        let mut session = PersistedAgentSession::new(
            "c",
            "owner",
            "device",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-12-20T00:00:00Z",
        );
        let tx = db.begin().await.unwrap();
        assert_eq!(admit(&tx, &session, "user", "u1").await.unwrap(), 1);
        tx.commit().await.unwrap();
        session.lease_token += 1;
        let tx = db.begin().await.unwrap();
        assert_eq!(admit(&tx, &session, "user", "u1").await.unwrap(), 1);
        assert_eq!(
            admit(&tx, &session, "scheduled_task", "run").await.unwrap(),
            2
        );
        tx.rollback().await.unwrap();
        assert_eq!(latest(&db, "c").await.unwrap().unwrap().state, "open");
        let tx = db.begin().await.unwrap();
        assert_eq!(
            admit(&tx, &session, "work_notification", "e1")
                .await
                .unwrap(),
            2
        );
        tx.commit().await.unwrap();
        let tx = db.begin().await.unwrap();
        assert!(admit(&tx, &session, "user", "u1").await.is_err());
        tx.rollback().await.unwrap();
        let last = latest(&db, "c").await.unwrap().unwrap();
        assert_eq!((last.snapshot_input_seq, last.state.as_str()), (2, "open"));
        let first = Entity::find_by_id(("c".into(), 1))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (first.state.as_str(), first.net_change.as_deref()),
            ("settled", Some("unchanged"))
        );
        assert_eq!(session.input_revision, 0);
        let target = [ExecSnapshotRoot::Cwd {
            path: "/work".into(),
        }];
        let registration = FileRecoveryRegistration {
            execution_epoch: 3,
            authority: "a".repeat(64),
            os_user: "user".into(),
        };
        let request = |generation| Dispatch {
            conversation: "c",
            actor: "owner",
            device: "device",
            lease: session.lease_token,
            registration: Some(&registration),
            roots: &target,
            generation,
        };
        let tx = db.begin().await.unwrap();
        let identity = bind(&tx, request("g1")).await.unwrap();
        assert_eq!(identity, bind(&tx, request("g2")).await.unwrap());
        assert_eq!(identity.operations.len(), 1);
        assert!(
            reports::claim_due(&tx, "device", "owner", 1)
                .await
                .unwrap()
                .is_none()
        );
        close(&tx, &session).await.unwrap();
        assert!(bind(&tx, request("g3")).await.is_err());
        tx.commit().await.unwrap();
        assert!(
            reports::claim_due(&db, "device", "other", 2)
                .await
                .unwrap()
                .is_none()
        );
        let first = reports::claim_due(&db, "device", "owner", 2)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.operation_id, identity.operations[0]);
        assert_eq!(first.generations_json, r#"["g1","g2"]"#);
        let second = reports::claim_due(&db, "device", "owner", 40003)
            .await
            .unwrap()
            .unwrap();
        use desk_agent_protocol::exec::InputSnapshotStatus as Status;
        let tx = db.begin().await.unwrap();
        assert!(
            !reports::accept(&tx, &first, &Status::Missing, 40004)
                .await
                .unwrap()
        );
        assert!(
            reports::accept(&tx, &second, &Status::Pending, 40004)
                .await
                .unwrap()
        );
        tx.commit().await.unwrap();
        let third = reports::claim_due(&db, "device", "owner", 45005)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(third.state, "query");
        let tx = db.begin().await.unwrap();
        assert!(
            reports::accept(&tx, &third, &Status::Missing, 45006)
                .await
                .unwrap()
        );
        let last = latest(&tx, "c").await.unwrap().unwrap();
        assert_eq!(last.net_change.as_deref(), Some("unknown"));
        assert!(last.coverage_incomplete);
        reports::delete(&tx, "c").await.unwrap();
        assert!(
            !reports::accept(&tx, &third, &Status::Abandoned, 45007)
                .await
                .unwrap()
        );
        assert!(admit(&tx, &session, "user", "u2").await.is_err());
        tx.commit().await.unwrap();
    }
}
