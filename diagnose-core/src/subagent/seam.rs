//! Transactional host seam for subagent tools.

use async_trait::async_trait;
use desk_agent_protocol::AgentError;

use super::tools::Operation;
use crate::{chat::ToolCall, session::PersistedAgentSession};

#[derive(Debug, Clone)]
pub struct ToolReceipt {
    pub payload: serde_json::Value,
    pub result_message_id: String,
}

#[async_trait(?Send)]
pub trait SubAgentSeam {
    /// Run one subagent tool. The store binds the root, actor, device and
    /// role, uses the conversation, turn and call id as the replay key, and
    /// commits the labelled tool result and the updated session together with
    /// the change. A wait also records `session.subagent_wait`. The held
    /// session advances only after commit.
    async fn execute(
        &self,
        session: &mut PersistedAgentSession,
        call: &ToolCall,
        operation: Operation,
        result_message_id: &str,
        observation: &crate::model_observability::tool::ToolObservation,
    ) -> Result<ToolReceipt, AgentError>;
}
