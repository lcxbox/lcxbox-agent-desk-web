//! The same subagent API shape for OSS Signal and Manager. The main
//! conversation's snapshot lists its subagents; a subagent's conversation,
//! questions and approvals use the ordinary session APIs.

pub use desk_agent_protocol::ai_agent::subagent::{
    AiAgentStopControl, AiAgentStopResult, AiAgentSubAgentSummary, AiAgentSubAgentTask,
    AiAgentSubAgentTaskCancelResult, AiAgentSubAgentTaskPage,
};
use serde::Deserialize;
use utoipa::ToSchema;

/// One subagent's tasks, newest first.
#[derive(Debug, Deserialize, ToSchema)]
pub struct AiAgentSubAgentTasksQuery {
    pub connection: String,
    pub conversation: Option<String>,
    pub session: Option<String>,
    pub subagent_id: String,
    pub cursor: Option<String>,
    pub limit: Option<u32>,
}

/// The owner cancels one task; the subagent and the main agent are told.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AiAgentSubAgentTaskCancelBody {
    pub connection: String,
    pub conversation: Option<String>,
    pub session: Option<String>,
    pub subagent_id: String,
    pub task_id: String,
    pub expected_revision: u64,
}

/// The owner deletes a subagent: its unfinished tasks are cancelled and its
/// current work stops.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AiAgentSubAgentDeleteBody {
    pub connection: String,
    pub conversation: Option<String>,
    pub session: Option<String>,
    pub subagent_id: String,
    pub expected_version: u64,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct AiAgentStopBody {
    /// Omit for an owner conversation without a device target.
    pub connection: Option<String>,
    pub conversation: Option<String>,
    pub session: Option<String>,
    pub control: AiAgentStopControl,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AiAgentDirectoryControlAction {
    SelectDirectory {
        path: String,
        purpose: String,
        expected_revision: u64,
    },
    DecideDirectory {
        directory_request_id: String,
        expected_revision: u64,
        approve: bool,
    },
    RevokeDirectory {
        directory_request_id: String,
        expected_revision: u64,
    },
}

impl From<AiAgentDirectoryControlAction>
    for desk_agent_protocol::ai_agent::AiAgentObjectContextOperation
{
    fn from(value: AiAgentDirectoryControlAction) -> Self {
        match value {
            AiAgentDirectoryControlAction::SelectDirectory {
                path,
                purpose,
                expected_revision,
            } => Self::SelectDirectory {
                path,
                purpose,
                expected_revision,
            },
            AiAgentDirectoryControlAction::DecideDirectory {
                directory_request_id,
                expected_revision,
                approve,
            } => Self::DecideDirectory {
                directory_request_id,
                expected_revision,
                approve,
            },
            AiAgentDirectoryControlAction::RevokeDirectory {
                directory_request_id,
                expected_revision,
            } => Self::RevokeDirectory {
                directory_request_id,
                expected_revision,
            },
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AiAgentDirectoryControlBody {
    pub connection: String,
    pub session: String,
    pub client_request_id: String,
    pub operation: AiAgentDirectoryControlAction,
}

/// Mark specific ended tasks of one subagent read as displayed.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AiAgentSubAgentReadBody {
    pub connection: String,
    pub conversation: Option<String>,
    pub session: Option<String>,
    pub subagent_id: String,
    /// Ended task ids shown to the owner; at most `MAX_SUBAGENT_TASK_PAGE_SIZE`.
    pub task_ids: Vec<String>,
}

/// Idempotency is the immutable native request/generation pair, not the latest turn.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AiAgentCommandCancelBody {
    pub connection: String,
    pub session: String,
    pub exec_request_id: String,
    pub execution_generation: String,
}
