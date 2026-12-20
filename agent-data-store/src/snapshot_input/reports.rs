//! An input root can be collected without taking the model writer lease.
//! This module never writes agent_session or schedules another model call.
use super::*;
use desk_agent_protocol::{
    exec::{InputSnapshotStatus as Status, WorkspaceDelta},
    file_recovery::{FileRecoveryRequest, SnapshotPhase, SnapshotProbe},
};
use sea_orm::QuerySelect;
use std::collections::HashSet;

/// Batch the online-device check before consulting the presence registry.
pub async fn due_devices(
    db: &impl ConnectionTrait,
    devices: &[String],
    now: i64,
) -> Result<HashSet<String>, DbErr> {
    Ok(root::Entity::find()
        .select_only()
        .column(root::Column::DeviceId)
        .filter(root::Column::DeviceId.is_in(devices.iter().cloned()))
        .filter(root::Column::State.is_in(["seal", "query"]))
        .filter(root::Column::NextAttemptMs.lte(now))
        .distinct()
        .into_tuple::<String>()
        .all(db)
        .await?
        .into_iter()
        .collect())
}

pub async fn claim_due(
    db: &impl ConnectionTrait,
    device: &str,
    actor: &str,
    now: i64,
) -> Result<Option<root::Model>, DbErr> {
    let Some(mut row) = root::Entity::find()
        .filter(root::Column::DeviceId.eq(device))
        .filter(root::Column::ActorId.eq(actor))
        .filter(root::Column::State.is_in(["seal", "query"]))
        .filter(root::Column::NextAttemptMs.lte(now))
        .order_by_asc(root::Column::NextAttemptMs)
        .order_by_asc(root::Column::OperationId)
        .one(db)
        .await?
    else {
        return Ok(None);
    };
    let revision = row.claim_revision.checked_add(1).ok_or_else(invalid)?;
    let until = now.saturating_add(40_000);
    let lock = root::Entity::update_many()
        .col_expr(root::Column::ClaimRevision, Expr::value(revision))
        .col_expr(root::Column::NextAttemptMs, Expr::value(until))
        .filter(root::Column::OperationId.eq(&row.operation_id))
        .filter(root::Column::ClaimRevision.eq(row.claim_revision))
        .filter(root::Column::State.eq(&row.state))
        .filter(root::Column::NextAttemptMs.lte(now))
        .exec(db)
        .await?;
    if lock.rows_affected != 1 {
        return Ok(None);
    }
    row.next_attempt_ms = until;
    row.claim_revision = revision;
    Ok(Some(row))
}

pub fn request(job: &root::Model) -> FileRecoveryRequest {
    SnapshotProbe {
        authority: job.authority.clone(),
        os_user: job.os_user.clone(),
        conversation_id: job.conversation_id.clone(),
        seq: job.snapshot_input_seq as u64,
        epoch: job.execution_epoch as u64,
        operation_id: job.operation_id.clone(),
        native_operations: if job.root_json == "null" {
            serde_json::from_str(&job.generations_json).expect("native operations")
        } else {
            vec![]
        },
        phase: if job.state == "seal" {
            SnapshotPhase::Seal
        } else {
            SnapshotPhase::Query
        },
    }
    .into()
}

/// A lost response retries the same operation. A missing device record is
/// unknown, including when it had no reported changes before disconnect.
pub async fn accept(
    txn: &impl ConnectionTrait,
    job: &root::Model,
    status: &Status,
    now: i64,
) -> Result<bool, DbErr> {
    if matches!(status, Status::Observed { .. }) && job.root_json != "null" {
        return Err(invalid());
    }
    if let Status::Finished { report, .. } = status {
        let target: ExecSnapshotRoot =
            serde_json::from_str(&job.root_json).map_err(|_| invalid())?;
        report.validate_for(&[target]).map_err(|_| invalid())?;
    }
    let pending = matches!(status, Status::Pending);
    let mut update = root::Entity::update_many()
        .col_expr(
            root::Column::State,
            Expr::value(if pending { "query" } else { "settled" }),
        )
        .col_expr(
            root::Column::NextAttemptMs,
            Expr::value(now.saturating_add(5000)),
        )
        .filter(root::Column::OperationId.eq(&job.operation_id))
        .filter(root::Column::State.eq(&job.state))
        .filter(root::Column::ClaimRevision.eq(job.claim_revision))
        .filter(root::Column::NextAttemptMs.gt(now));
    if !pending {
        let restore = matches!(status,Status::Finished{overlap:false,report,..} if report.changes.iter().any(|c|c.restorable()));
        update = update
            .col_expr(root::Column::Projected, Expr::value(!restore))
            .col_expr(
                root::Column::ReportJson,
                Expr::value(serde_json::to_string(status).map_err(|_| invalid())?),
            );
    }
    // Serialize final reduction across roots, also fencing deletion.
    let lock = Entity::update_many()
        .col_expr(Column::State, Expr::value("sealing"))
        .filter(Column::ConversationId.eq(&job.conversation_id))
        .filter(Column::SnapshotInputSeq.eq(job.snapshot_input_seq))
        .filter(Column::State.eq("sealing"))
        .exec(txn)
        .await?;
    if lock.rows_affected != 1 || update.exec(txn).await?.rows_affected != 1 {
        return Ok(false);
    }
    if pending {
        return Ok(true);
    }
    let roots = root::Entity::find()
        .filter(root::Column::ConversationId.eq(&job.conversation_id))
        .filter(root::Column::SnapshotInputSeq.eq(job.snapshot_input_seq))
        .all(txn)
        .await?;
    if roots.iter().any(|row| row.state != "settled") {
        return Ok(true);
    }
    let input = Entity::find_by_id((job.conversation_id.clone(), job.snapshot_input_seq))
        .one(txn)
        .await?
        .ok_or_else(invalid)?;
    let mut unknown = input.coverage_incomplete;
    let mut changed = false;
    for row in roots {
        match row
            .report_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Status>(s).ok())
        {
            Some(
                Status::Observed {
                    delta: WorkspaceDelta::Changed,
                }
                | Status::Finished {
                    delta: WorkspaceDelta::Changed,
                    ..
                },
            ) => changed = true,
            Some(
                Status::Finished {
                    delta: WorkspaceDelta::Unchanged,
                    ..
                }
                | Status::Observed {
                    delta: WorkspaceDelta::Unchanged,
                }
                | Status::Abandoned,
            ) => (),
            _ => unknown = true,
        }
    }
    let mut input: ActiveModel = input.into();
    input.state = Set("settled".into());
    input.net_change = Set(Some(
        if changed {
            "changed"
        } else if unknown {
            "unknown"
        } else {
            "unchanged"
        }
        .into(),
    ));
    input.coverage_incomplete = Set(unknown);
    input.update(txn).await?;
    Ok(true)
}

pub async fn delete(txn: &impl ConnectionTrait, conversation: &str) -> Result<(), DbErr> {
    Entity::update_many()
        .col_expr(Column::State, Expr::value("deleted"))
        .filter(Column::ConversationId.eq(conversation))
        .exec(txn)
        .await?;
    root::Entity::delete_many()
        .filter(root::Column::ConversationId.eq(conversation))
        .exec(txn)
        .await?;
    Ok(())
}

/// Load only a small batch into the current model writer. The next successful
/// fenced save acknowledges exactly the events stored in the session.
pub async fn project(
    db: &impl ConnectionTrait,
    session: &mut PersistedAgentSession,
    now: u64,
) -> Result<bool, DbErr> {
    let rows = root::Entity::find()
        .filter(root::Column::ConversationId.eq(&session.conversation_id))
        .filter(root::Column::ActorId.eq(&session.actor_id))
        .filter(root::Column::Projected.eq(false))
        .filter(root::Column::State.eq("settled"))
        .order_by_desc(root::Column::SnapshotInputSeq)
        .limit(8)
        .all(db)
        .await?;
    let mut changed = false;
    for row in rows {
        if let Some(Status::Finished {
            report,
            overlap: false,
            ..
        }) = row
            .report_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
        {
            changed |= session
                .observe_snapshot_report(
                    &row.device_id,
                    &row.operation_id,
                    row.snapshot_input_seq as u64,
                    *report,
                    now,
                )
                .map_err(|err| DbErr::Custom(err.message))?;
        }
    }
    Ok(changed)
}

pub async fn acknowledge(
    txn: &impl ConnectionTrait,
    session: &PersistedAgentSession,
) -> Result<(), DbErr> {
    let events = session
        .projected_snapshot_events()
        .map(String::from)
        .collect::<Vec<_>>();
    if !events.is_empty() {
        root::Entity::update_many()
            .col_expr(root::Column::Projected, Expr::value(true))
            .filter(root::Column::ConversationId.eq(&session.conversation_id))
            .filter(root::Column::ActorId.eq(&session.actor_id))
            .filter(root::Column::Projected.eq(false))
            .filter(root::Column::OperationId.is_in(events))
            .exec(txn)
            .await?;
    }
    Ok(())
}

pub async fn visible(
    db: &impl ConnectionTrait,
    session: &PersistedAgentSession,
    now: u64,
) -> Result<Vec<desk_agent_protocol::exec::InputFileReport>, DbErr> {
    use desk_agent_protocol::exec::{InputFileDelta, InputFileReport};
    let mut output = Vec::new();
    let rows = root::Entity::find()
        .filter(root::Column::ConversationId.eq(&session.conversation_id))
        .filter(root::Column::ActorId.eq(&session.actor_id))
        .filter(root::Column::RootJson.ne("null"))
        .order_by_desc(root::Column::SnapshotInputSeq)
        .order_by_asc(root::Column::OperationId)
        .limit(32)
        .all(db)
        .await?;
    let mut left = 32768usize;
    for row in rows {
        let target = serde_json::from_str(&row.root_json).map_err(|_| invalid())?;
        if !session.permits_snapshot_root(&row.device_id, &target, now) {
            continue;
        }
        let mut item = InputFileReport {
            input_seq: row.snapshot_input_seq as u64,
            state: String::new(),
            started_at_ms: None,
            finished_at_ms: None,
            files: vec![],
            truncated: false,
        };
        item.state = match row
            .report_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Status>(s).ok())
        {
            Some(Status::Finished {
                delta,
                overlap,
                report,
            }) => {
                item.started_at_ms = Some(report.started_at_unix_ms);
                item.finished_at_ms = Some(report.finished_at_unix_ms);
                item.truncated = report.truncated;
                for file in report.changes {
                    let cost = file.path.len() + 96;
                    if cost > left {
                        item.truncated = true;
                        break;
                    }
                    left -= cost;
                    item.files.push(InputFileDelta {
                        restorable: file.restorable() && !overlap,
                        path: file.path,
                        kind: file.kind,
                        protected: file.protected,
                    });
                }
                if overlap {
                    "overlap"
                } else {
                    match delta {
                        WorkspaceDelta::Unknown => "unknown",
                        WorkspaceDelta::Changed => "changed",
                        WorkspaceDelta::Unchanged => "unchanged",
                    }
                }
            }
            Some(Status::Skipped { .. } | Status::Abandoned) => "skipped",
            Some(Status::Missing) => "unknown",
            _ => {
                if row.state == "open" {
                    "active"
                } else {
                    "pending"
                }
            }
        }
        .into();
        output.push(item);
    }
    Ok(output)
}
