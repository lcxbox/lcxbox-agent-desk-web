//! Shared central context-management API contract.
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContextManagementDto {
    pub revision: u64,
    pub summary_max_output_tokens: u32,
    #[schema(minimum = 1, maximum = 99)]
    pub compression_history_target_percent: u8,
    #[schema(minimum = 50, maximum = 95)]
    pub compression_trigger_percent: u8,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateContextManagementRequest {
    pub expected_revision: u64,
    pub summary_max_output_tokens: u32,
    #[schema(minimum = 1, maximum = 99)]
    pub compression_history_target_percent: u8,
    #[schema(minimum = 50, maximum = 95)]
    pub compression_trigger_percent: u8,
}
