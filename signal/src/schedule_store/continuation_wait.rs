//! Fence owner decisions and cancellation of the original conversation pause.
use super::{ScheduleStore, ScheduleStoreError, entity};

impl ScheduleStore {
    pub(super) async fn cancel_continuation_wait(
        &self,
        run_id: &str,
    ) -> Result<bool, ScheduleStoreError> {
        let txn = crate::db::begin_write(&self.db, entity::Entity).await?;
        let history = desk_agent_data_store::schedule::open_settlement_scope(
            &super::SignalScheduleHost,
            &txn,
            run_id,
        )
        .await?;
        let Some((work, now, wait_ends)) =
            desk_agent_data_store::schedule::cancel_continuation_wait_on(
                &super::SignalScheduleHost,
                &txn,
                run_id,
            )
            .await?
        else {
            return Ok(false);
        };
        let result_ref = work.result_ref.clone();
        desk_agent_data_store::schedule::settle_on(
            &super::SignalScheduleHost,
            &txn,
            history.as_deref(),
            desk_agent_data_store::schedule::Settlement {
                work,
                now,
                outcome: desk_agent_protocol::schedule::ScheduledRunStatus::Cancelled,
                offline_timeout: false,
                error_kind: Some("cancelled".into()),
                result_ref,
            },
        )
        .await?;
        txn.commit().await?;
        if !wait_ends.is_empty() {
            wait_ends.submit(
                desk_diagnose_core::model_observability::tool::now_ms(),
                crate::model_metrics::runtime::submit,
            );
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests;
