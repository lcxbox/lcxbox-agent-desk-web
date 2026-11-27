//! Central settings for subagents; not a permission grant.
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubAgentLimits {
    /// Subagents one main conversation may keep at a time.
    pub max_subagents_per_root: u32,
    /// Model calls a subagent may make after each message or task it receives.
    pub activation_model_calls: u32,
    /// Tool calls a subagent may make after each message or task it receives.
    pub activation_tool_calls: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubAgentPolicy {
    pub schema_version: u16,
    pub revision: u64,
    pub limits: SubAgentLimits,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateSubAgentPolicy {
    pub expected_revision: u64,
    pub limits: SubAgentLimits,
}
