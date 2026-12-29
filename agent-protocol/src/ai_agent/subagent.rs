//! Owner-visible subagent state. These values never carry execution authority.
//!
//! A subagent is a persistent agent with its own conversation. The main agent
//! assigns it tasks; the subagent decides how to complete them and records
//! each task's state. Both sides can also send ordinary messages.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use wincode::{SchemaRead, SchemaWrite};

pub const MAX_SUBAGENT_TASK_PAGE_SIZE: u32 = 50;
pub const MAX_SUBAGENT_TASK_SUMMARY_BYTES: usize = 32 * 1024;
pub const MAX_SUBAGENT_EVIDENCE_REFS: usize = 200;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SubAgentTaskState {
    Todo,
    InProgress,
    Blocked,
    Done,
    Unable,
    Cancelled,
}

impl SubAgentTaskState {
    pub const ALL: [Self; 6] = [
        Self::Todo,
        Self::InProgress,
        Self::Blocked,
        Self::Done,
        Self::Unable,
        Self::Cancelled,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Todo => "todo",
            Self::InProgress => "in_progress",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Unable => "unable",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|state| state.as_str() == value)
    }

    /// An ended task can no longer change. The subagent itself never ends.
    pub const fn is_ended(self) -> bool {
        matches!(self, Self::Done | Self::Unable | Self::Cancelled)
    }
}

/// What the subagent reported for a task. The host records it without
/// verifying completion; the main agent judges it.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct SubAgentTaskResult {
    pub summary: String,
    /// Result ids in the subagent's conversation that support the summary.
    pub evidence_refs: Vec<String>,
}

impl SubAgentTaskResult {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.summary.trim().is_empty() || self.summary.len() > MAX_SUBAGENT_TASK_SUMMARY_BYTES {
            return Err("invalid task result summary");
        }
        if self.evidence_refs.len() > MAX_SUBAGENT_EVIDENCE_REFS
            || self.evidence_refs.iter().any(|value| {
                value.is_empty()
                    || value.len() > 256
                    || !value.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':' | b'.')
                    })
            })
        {
            return Err("invalid task result references");
        }
        let unique: std::collections::BTreeSet<_> = self.evidence_refs.iter().collect();
        if unique.len() != self.evidence_refs.len() {
            return Err("duplicate task result references");
        }
        Ok(())
    }
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct AiAgentSubAgentTask {
    pub task_id: String,
    pub subagent_id: String,
    pub title: String,
    pub details: String,
    pub acceptance_criteria: Vec<String>,
    pub state: SubAgentTaskState,
    pub result: Option<SubAgentTaskResult>,
    pub revision: u64,
    /// Position among this subagent's ended tasks.
    pub ended_seq: Option<u64>,
    /// Whether the owner has marked this ended task read.
    pub owner_read: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct AiAgentSubAgentTaskCancelResult {
    pub task: AiAgentSubAgentTask,
    /// True when no unfinished task or non-cancel input remained and the
    /// subagent's current turn was stopped with the cancellation.
    pub subagent_stopped: bool,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct AiAgentSubAgentTaskPage {
    pub items: Vec<AiAgentSubAgentTask>,
    pub next_cursor: Option<String>,
}

/// One subagent as shown in the main conversation's tab bar.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct AiAgentSubAgentSummary {
    pub subagent_id: String,
    /// The child conversation; clients read it, its questions and its
    /// approvals through the ordinary session APIs.
    pub child_session_id: String,
    pub name: String,
    /// Absent when the subagent follows all of the main conversation's devices.
    pub device_refs: Option<Vec<String>>,
    pub version: u64,
    pub unfinished_tasks: u32,
    pub active_turn: bool,
    pub pending_question: bool,
    pub pending_approval: bool,
    /// Public reference of the device this subagent is currently waiting for.
    pub waiting_device_ref: Option<String>,
    /// Ended tasks the owner has not marked read yet.
    pub unread_tasks: u32,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct AiAgentDelegationSnapshot {
    /// Set on a child session: its main conversation and its own subagent id.
    pub parent_session_id: Option<String>,
    pub subagent_id: Option<String>,
    /// Set on a main conversation: its subagents, bounded by the policy limit.
    pub subagents: Vec<AiAgentSubAgentSummary>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SubAgentStopChoice {
    IncludeSubAgents,
    MainOnly,
}

/// Absence of a choice is valid only if the transaction finds no subagent with
/// unfinished work.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct AiAgentStopControl {
    pub client_request_id: String,
    pub expected_input_revision: u64,
    pub expected_control_revision: u64,
    pub subagent_choice: Option<SubAgentStopChoice>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct AiAgentStopResult {
    pub input_revision: u64,
    pub control_revision: u64,
    /// Subagents whose current work was stopped.
    pub stopped_subagents: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_states_round_trip_and_only_three_end_a_task() {
        for state in SubAgentTaskState::ALL {
            assert_eq!(SubAgentTaskState::parse(state.as_str()), Some(state));
            assert_eq!(
                serde_json::to_value(state).unwrap(),
                serde_json::json!(state.as_str())
            );
        }
        assert_eq!(SubAgentTaskState::parse("finished"), None);
        let ended: Vec<_> = SubAgentTaskState::ALL
            .into_iter()
            .filter(|state| state.is_ended())
            .collect();
        assert_eq!(
            ended,
            [
                SubAgentTaskState::Done,
                SubAgentTaskState::Unable,
                SubAgentTaskState::Cancelled
            ]
        );
    }

    #[test]
    fn a_task_result_needs_a_summary_and_unique_short_references() {
        let result = |summary: &str, refs: &[&str]| SubAgentTaskResult {
            summary: summary.into(),
            evidence_refs: refs.iter().map(|value| value.to_string()).collect(),
        };
        assert!(result("Disk is 91% full", &["r1", "r2"]).validate().is_ok());
        assert!(result(" ", &[]).validate().is_err());
        assert!(result("ok", &["r1", "r1"]).validate().is_err());
        assert!(result("ok", &["has space"]).validate().is_err());
        assert!(
            result(&"x".repeat(MAX_SUBAGENT_TASK_SUMMARY_BYTES + 1), &[])
                .validate()
                .is_err()
        );
    }
}
