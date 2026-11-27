//! Reclaim the original occurrence only after its durable child dependency resolves.
use super::{FreshTaskClaim, ScheduleStore, ScheduleStoreError};
use desk_diagnose_core::session::PersistedAgentSession;

impl ScheduleStore {
    /// Caller holds current owner/device and root control. Neither the dependency
    /// result nor this claim mints an operation grant or a new occurrence quota.
    pub(crate) async fn claim_fresh_children_on(
        txn: &crate::config::connection::DatabaseTransaction,
        input: FreshTaskClaim<'_>,
    ) -> Result<PersistedAgentSession, ScheduleStoreError> {
        desk_agent_data_store::schedule::claim_fresh_children_on(
            &super::SignalScheduleHost,
            txn,
            input,
        )
        .await
    }
}
