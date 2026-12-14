//! Checks that require no host configuration reads or live source lookups.
use crate::AgentStoreError;
use desk_agent_protocol::ai_agent::{
    history::HistoryAccessScope, source::SourceReadPurpose, user_instructions::AgentDataPolicy,
};
use desk_diagnose_core::ai_agent::{data_access::AgentDataToolAccess, seam::AgentDataReadUse};

/// Returns whether source dependencies are evidence for independent facts.
pub fn validate_usage(
    actor: &str,
    current_device: &str,
    usage: &AgentDataReadUse,
    access: &AgentDataToolAccess,
    scope: Option<&HistoryAccessScope>,
    platform: &AgentDataPolicy,
    now: u64,
) -> Result<bool, AgentStoreError> {
    usage.validate().map_err(AgentStoreError::Invalid)?;
    access.validate().map_err(AgentStoreError::Invalid)?;
    platform.validate().map_err(AgentStoreError::Invalid)?;
    if usage.policy_revision != access.policy_revision
        || usage.policy_revision != platform.revision
        || usage.control_generation != access.control_generation
        || usage.memory_state_generation != access.memory_state_generation
        || usage.expires_at_unix_ms.is_some_and(|until| until <= now)
    {
        return Err(AgentStoreError::Inaccessible);
    }
    let independent = match usage.purpose {
        SourceReadPurpose::OwnerHistory => return Err(AgentStoreError::Inaccessible),
        SourceReadPurpose::ModelHistory => {
            if !access.settings.model_history_search_enabled || !usage.memories.is_empty() {
                return Err(AgentStoreError::Inaccessible);
            }
            let scope = scope.ok_or(AgentStoreError::Inaccessible)?;
            scope.validate().map_err(AgentStoreError::Invalid)?;
            if scope.actor_id != actor
                || scope.current_device_ref != current_device
                || scope.retrieval_episode_id != usage.retrieval_episode_id
                || scope.expires_at_unix_ms.is_some_and(|until| until <= now)
            {
                return Err(AgentStoreError::Inaccessible);
            }
            false
        }
        SourceReadPurpose::MemoryEvidence | SourceReadPurpose::ModelMemory => {
            if !access.settings.automatic_memory_enabled {
                return Err(AgentStoreError::Inaccessible);
            }
            true
        }
    };
    Ok(independent)
}
