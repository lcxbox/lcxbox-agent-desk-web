//! Persistent subagents shared by both central runtimes.
//!
//! A subagent has its own conversation and runs exactly like a main
//! conversation. The main agent assigns it tasks and both sides exchange
//! messages through a durable mailbox; claiming entries appends them to the
//! receiving conversation. Stores own transactions, leases, identifiers and
//! authorization; this module owns the shared role, tool and message rules.

pub mod budget;
pub mod creation;
pub mod group;
pub mod mailbox;
pub(crate) mod model_ids;
pub mod policy;
pub mod projection;
pub mod reservation;
pub mod role;
pub mod seam;
pub mod seen;
pub mod tools;
pub mod wait;

pub use desk_agent_protocol::ai_agent::subagent::{SubAgentTaskResult, SubAgentTaskState};
pub use role::{AgentRole, DelegationSource, SubAgentIdentity};

pub const MAX_SUBAGENT_NAME_CHARS: usize = 128;
pub const MAX_SUBAGENT_INSTRUCTIONS_CHARS: usize = 8 * 1024;
pub const MAX_TASK_TITLE_CHARS: usize = 256;
pub const MAX_TASK_DETAILS_CHARS: usize = 8 * 1024;
pub const MAX_ACCEPTANCE_CRITERIA: usize = 16;
pub const MAX_ACCEPTANCE_CRITERION_CHARS: usize = 1024;
pub const MAX_MESSAGE_CHARS: usize = 8 * 1024;
pub const MAX_TOOL_ARGUMENT_BYTES: usize = 128 * 1024;
/// Mailbox entries one activation reads; the rest wait for the next one.
pub const MAX_CLAIMED_ENTRIES: usize = 16;
pub const MAX_CLAIMED_BYTES: usize = 64 * 1024;

pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':' | b'.'))
}

pub fn invalid(message: impl Into<String>) -> desk_agent_protocol::AgentError {
    desk_agent_protocol::AgentError {
        kind: desk_agent_protocol::AgentErrorKind::InvalidInput,
        message: message.into(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}
