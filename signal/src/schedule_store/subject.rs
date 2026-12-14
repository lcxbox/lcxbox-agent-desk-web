//! Live owner/device readiness before a task is enabled again.
use super::{ScheduleStoreError, entity};
use crate::config::connection::DatabaseTransaction;
use crate::{ai_agent_gate::AiAgentGate, control_authorizer::SINGLE_ACCOUNT_USER_ID};
use desk_signal_facade::model::connection::SharedConnectionMap;

use desk_agent_data_store::schedule::TaskSubjectVerifier;

/// The agent is enabled and the task's device has exactly one live connection.
pub struct SignalTaskSubjectVerifier<'a> {
    pub connections: &'a SharedConnectionMap,
    pub gate: &'a AiAgentGate,
}

#[async_trait::async_trait]
impl TaskSubjectVerifier<DatabaseTransaction> for SignalTaskSubjectVerifier<'_> {
    async fn lock_subject(
        &self,
        _: &DatabaseTransaction,
        task: &entity::Model,
    ) -> Result<(), ScheduleStoreError> {
        if task.owner_user_id != SINGLE_ACCOUNT_USER_ID || !self.gate.is_enabled() {
            return Err(ScheduleStoreError::NotFound);
        }
        super::fresh_admission::target(self.connections, &task.target_device_id)
            .await
            .map(|_| ())
    }
}
