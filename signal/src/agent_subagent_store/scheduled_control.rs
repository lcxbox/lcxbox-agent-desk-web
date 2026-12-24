//! Original occurrence termination closes children without deleting their evidence.
use super::*;

impl SubAgentStore {
    /// Select only withdrawn or finished original occurrences before LIMIT, so
    /// long-lived healthy sources cannot starve cleanup on another instance.
    pub(crate) async fn withdrawn_scheduled_source_candidates(
        &self,
        after_id: i64,
        limit: u64,
    ) -> Result<Vec<group_row::Model>, DbErr> {
        use crate::entity::agent_schedule_run as occurrence;
        use sea_orm::{Condition, QueryTrait};
        if after_id < 0 || !(1..=32).contains(&limit) {
            return Err(invalid());
        }
        let withdrawn = occurrence::Entity::find()
            .select_only()
            .column(occurrence::Column::RunId)
            .filter(
                Condition::any()
                    .add(occurrence::Column::CancelRequestedAt.is_not_null())
                    .add(occurrence::Column::FinishedAt.is_not_null())
                    .add(occurrence::Column::FailureAccounted.eq(true)),
            )
            .into_query();
        let read_db = self.db.read();
        group_row::Entity::find()
            .filter(group_row::Column::Id.gt(after_id))
            .filter(group_row::Column::SourceScheduleId.is_not_null())
            .filter(group_row::Column::SourceOccurrenceId.is_not_null())
            .filter(group_row::Column::SourceAdmission.ne("closed"))
            .filter(group_row::Column::SourceOccurrenceId.in_subquery(withdrawn))
            .order_by_asc(group_row::Column::Id)
            .limit(limit)
            .all(&read_db)
            .await
    }

    /// A scheduler invokes this after durably withdrawing the original source.
    /// Locks preserve native cancellation identity; no completion or exit is inferred.
    pub(crate) async fn close_scheduled_source(
        &self,
        root: &str,
        actor: &str,
        device: &str,
    ) -> Result<usize, DbErr> {
        let txn = desk_diagnose_core::future::boxed(|| async {
            crate::db::begin_write(&self.db, session_row::Entity).await
        })
        .await?;
        let rows = desk_diagnose_core::future::boxed(|| async {
            group_row::Entity::find()
                .filter(group_row::Column::RootConversationId.eq(root))
                .filter(group_row::Column::SourceOccurrenceId.eq(root))
                .filter(group_row::Column::ActorId.eq(actor))
                .filter(group_row::Column::DeviceId.eq(device))
                .order_by_asc(group_row::Column::Id)
                .limit(2)
                .all(&txn)
                .await
        })
        .await?;
        // An isolated original occurrence opens one source group, never a new
        // allocation for each continuation or each child.
        if rows.len() > 1 {
            return Err(invalid());
        }
        let now = desk_agent_data_store::datetime::utc_now();
        let mut closed = 0;
        let mut permission_ends =
            desk_diagnose_core::model_observability::permission::PendingEnds::default();
        for row in rows {
            desk_diagnose_core::future::boxed(|| async {
                super::scheduled_budget::lock_historical_on(&txn, &row).await
            })
            .await?;
            let work = crate::entity::agent_schedule_run::Entity::find()
                .filter(crate::entity::agent_schedule_run::Column::RunId.eq(root))
                .filter(
                    crate::entity::agent_schedule_run::Column::OwnerUserId
                        .eq(actor.parse::<i32>().map_err(|_| invalid())?),
                )
                .one(&txn)
                .await?
                .ok_or_else(|| invalid())?;
            let source_withdrawn = work.cancel_requested_at.is_some()
                || work.failure_accounted
                || work.finished_at.is_some()
                || desk_agent_data_store::schedule::lock_delegation_source_authority(
                    &txn,
                    actor.parse::<i32>().map_err(|_| invalid())?,
                    device,
                    &decode_creation(&row)?
                        .scheduled_source
                        .ok_or_else(|| invalid())?,
                )
                .await
                .is_err();
            if !source_withdrawn {
                return Err(invalid());
            }
            let (count, prepared) = desk_diagnose_core::future::boxed(|| async {
                close_scheduled_group_on(&txn, &row, now.timestamp_millis()).await
            })
            .await?;
            closed += count;
            permission_ends.extend(prepared);
        }
        desk_diagnose_core::future::boxed(|| async { txn.commit().await }).await?;
        permission_ends.submit(
            now.timestamp_millis(),
            crate::model_metrics::runtime::submit,
        );
        Ok(closed)
    }
}

/// Trusted scheduler cleanup only. The caller holds owner/root/child control and
/// the original publication fence, and has independently established withdrawal.
/// No model-visible control tool can invoke this historical settlement helper.
pub(crate) async fn close_scheduled_group_on(
    txn: &crate::config::connection::DatabaseTransaction,
    row: &group_row::Model,
    now_ms: i64,
) -> Result<
    (
        usize,
        desk_diagnose_core::model_observability::permission::PendingEnds,
    ),
    DbErr,
> {
    let mut group = decode_group(row)?;
    if !matches!(&group.source, desk_diagnose_core::subagent::DelegationSource::ScheduledOccurrence {
        schedule_id, occurrence_id,
    } if row.source_schedule_id.as_deref() == Some(schedule_id.as_str())
        && occurrence_id == &group.root_conversation_id)
    {
        return Err(invalid());
    }
    let now =
        sea_orm::prelude::DateTimeUtc::from_timestamp_millis(now_ms).ok_or_else(|| invalid())?;
    if group.source_admission != SourceAdmission::Closed {
        group.stop_parent().map_err(|_| invalid())?;
        group
            .set_source_admission(SourceAdmission::Closed)
            .map_err(|_| invalid())?;
        desk_diagnose_core::future::boxed(|| async {
            replace_group_on(txn, row, &group, now_ms).await
        })
        .await?;
    }
    // The run's subagents stop with it: their current work ends and the
    // run's unfinished tasks are cancelled.
    let mut closed = 0;
    let mut permission_ends =
        desk_diagnose_core::model_observability::permission::PendingEnds::default();
    let key = format!("schedule_closed:{}", group.group_id);
    for child in desk_agent_data_store::subagent_store::live_on(
        txn,
        &group.root_conversation_id,
        &group.actor_id,
    )
    .await
    .map_err(store_error)?
    {
        let (_, wait_ends) = desk_diagnose_core::future::boxed(|| {
            super::deletion::stop_subagent_on(
                txn,
                &child,
                TaskActor::SourceEnded,
                &key,
                now,
                super::native_cancel::Services::Stop,
            )
        })
        .await?;
        permission_ends.extend_wait_ends(wait_ends);
        closed += 1;
    }
    Ok((closed, permission_ends))
}
