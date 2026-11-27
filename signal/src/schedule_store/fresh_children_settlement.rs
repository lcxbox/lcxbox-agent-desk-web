//! End original child waits without reclaiming planning or inventing native results.
use super::{ScheduleStore, ScheduleStoreError, entity};
use crate::entity::agent_schedule_run as run;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

impl ScheduleStore {
    /// Owner-only stop leaves finite children running until terminal or source
    /// expiry. Withdrawal closes child planning immediately; actual native work
    /// is then reconciled before releasing the original schedule's active slot.
    pub async fn settle_fresh_children_wait(
        &self,
        run_id: &str,
    ) -> Result<bool, ScheduleStoreError> {
        desk_diagnose_core::future::send_phase(|| {
            self.settle_fresh_children_wait_with_observer(
                run_id,
                crate::model_metrics::runtime::submit,
            )
        })
        .await
    }

    async fn settle_fresh_children_wait_with_observer(
        &self,
        run_id: &str,
        mut submit: impl FnMut(desk_diagnose_core::model_observability::ObservationEvent),
    ) -> Result<bool, ScheduleStoreError> {
        let peek = run::Entity::find()
            .filter(run::Column::RunId.eq(run_id))
            .one(&self.db)
            .await?
            .ok_or(ScheduleStoreError::NotFound)?;
        let snapshot: entity::Model = serde_json::from_str(&peek.task_snapshot_json)
            .map_err(|_| ScheduleStoreError::Invalid)?;
        let txn = crate::db::begin_write(&self.db, entity::Entity).await?;
        let subject_withdrawn = false;
        let decision = desk_diagnose_core::future::send_phase(|| {
            desk_agent_data_store::schedule::settle_fresh_children_wait_on(
                &super::SignalScheduleHost,
                &txn,
                peek,
                snapshot,
                subject_withdrawn,
                run_id,
            )
        })
        .await?;
        let Some(closed) = super::session_host::finish(txn, decision).await? else {
            return Ok(false);
        };
        closed.permission_ends.submit(closed.now, &mut submit);
        Ok(true)
    }
}
