//! Subagent tools run through the subagent store under the held session.
use super::*;
use desk_diagnose_core::{
    chat::ToolCall,
    subagent::{
        seam::{SubAgentSeam, ToolReceipt},
        tools::Operation,
    },
};

#[async_trait(?Send)]
impl SubAgentSeam for SignalAgentSessionStore {
    async fn fork_skills(
        &self,
        session: &mut PersistedAgentSession,
        call: Option<&ToolCall>,
        result_id: &str,
    ) -> Result<bool, AgentError> {
        crate::agent_subagent_store::SubAgentStore::new(self.db.clone())
            .fork_skills(session, call, result_id)
            .await
            .map_err(crate::agent_subagent_store::tool_error)
    }

    async fn execute(
        &self,
        session: &mut PersistedAgentSession,
        call: &ToolCall,
        operation: Operation,
        result_message_id: &str,
        observation: &desk_diagnose_core::model_observability::tool::ToolObservation,
    ) -> Result<ToolReceipt, AgentError> {
        crate::agent_subagent_store::SubAgentStore::new(self.db.clone())
            .execute_tool(session, call, operation, result_message_id, observation)
            .await
            .map_err(crate::agent_subagent_store::tool_error)
    }
}
