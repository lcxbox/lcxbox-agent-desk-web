//! Provider-neutral contracts for the dynamic AI Agent run ledger.
//!
//! These types describe durable facts and the model-maintained task projection;
//! they are deliberately not an execution graph. Authorization and dispatch
//! continue to use the durable-action and capability-provider contracts.

use std::collections::BTreeSet;
use std::fmt;

use desk_agent_protocol::capability_provider::{
    CapabilityCancelRequest, CapabilityCompletionClass, CapabilityCompletionEvent,
    CapabilityEffect, CapabilityProgressEvent, CapabilityTaskRef, ExecutionPolicy,
};
use desk_agent_protocol::data_lineage::{DataEnvelope, DestinationIdentity};
use sha2::{Digest, Sha256};

/// Provenance namespace for server-owned run bookkeeping. Results carrying
/// this provider id are deterministic derivatives of already-authorized model
/// context; they are not independently selectable device-data sources.
pub const RUN_CONTROL_PROVIDER_ID: &str = "agent.run_control";
use serde::{Deserialize, Serialize};

pub const AGENT_RUN_EVENT_SCHEMA_VERSION: u16 = 2;
pub const TASK_STATUS_PROJECTION_SCHEMA_VERSION: u16 = 1;
pub const PERMISSION_REQUEST_SCHEMA_VERSION: u16 = 3;
pub const BACKGROUND_TASK_SCHEMA_VERSION: u16 = 2;
pub const MAX_TASK_STATUS_ITEMS: usize = 128;
/// Owner/model projections retain a bounded task window even when one
/// conversation is reused indefinitely. Durable work/audit rows are unchanged.
pub const MAX_BACKGROUND_TASKS_IN_PROJECTION: usize = 64;
pub const MAX_PERMISSION_REQUESTS: usize = 16;
pub const MAX_PERMISSION_REQUEST_ITEMS: usize = 16;
pub const MAX_PERMISSION_SCOPE_VALUES: usize = 32;
pub const MAX_PERMISSION_EXACT_INPUT_BYTES: usize = 64 * 1024;
pub const MAX_RUN_EVENT_IDS: usize = 128;
pub const MAX_TASK_DESCRIPTION_BYTES: usize = 512;
pub const MAX_TASK_NOTE_BYTES: usize = 1024;
pub const MAX_PERMISSION_REASON_BYTES: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Todo,
    InProgress,
    Blocked,
    Done,
    Skipped,
}

impl TaskStatus {
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Skipped | Self::Blocked)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskStatusItem {
    pub item_id: String,
    pub description: String,
    pub status: TaskStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub last_updated_step_id: String,
    /// Server-bound issuing Assistant message IDs for retained model-authored fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id_source_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_source_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note_source_message_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskStatusProjection {
    pub schema_version: u16,
    /// Model-produced monotonic projection revision. It is a UX projection and
    /// never authorizes a tool or overrides durable execution facts.
    pub revision: u64,
    #[serde(default)]
    pub items: Vec<TaskStatusItem>,
    pub updated_at: String,
}

impl TaskStatusProjection {
    pub fn validate(&self) -> Result<(), DynamicRunContractError> {
        if self.schema_version != TASK_STATUS_PROJECTION_SCHEMA_VERSION {
            return Err(DynamicRunContractError::UnsupportedProjectionVersion(
                self.schema_version,
            ));
        }
        if self.revision == 0 {
            return Err(DynamicRunContractError::InvalidRevision);
        }
        validate_text("updated_at", &self.updated_at, MAX_RUN_EVENT_IDS)?;
        if self.items.len() > MAX_TASK_STATUS_ITEMS {
            return Err(DynamicRunContractError::TooManyProjectionItems);
        }
        let mut ids = BTreeSet::new();
        for item in &self.items {
            validate_id("item_id", &item.item_id)?;
            validate_text("description", &item.description, MAX_TASK_DESCRIPTION_BYTES)?;
            validate_id("last_updated_step_id", &item.last_updated_step_id)?;
            if let Some(note) = &item.note {
                validate_text("note", note, MAX_TASK_NOTE_BYTES)?;
            }
            if let Some(id) = &item.item_id_source_message_id {
                validate_id("item_id_source_message_id", id)?;
            }
            if let Some(id) = &item.description_source_message_id {
                validate_id("description_source_message_id", id)?;
            }
            if let Some(id) = &item.note_source_message_id {
                validate_id("note_source_message_id", id)?;
            }
            if !ids.insert(item.item_id.as_str()) {
                return Err(DynamicRunContractError::DuplicateProjectionItem);
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRunEventKind {
    UserFollowup,
    ObjectContextUpdated,
    FileScopeUpdated,
    LiveContextUpdated,
    ModelStep,
    ToolDiscovery,
    PermissionRequested,
    PermissionDecided,
    ToolCall,
    ToolResult,
    ArtifactProduced,
    BackgroundProgress,
    BackgroundCompletion,
    CancelRequested,
    CancelDelivered,
    TaskStatusUpdated,
    Superseded,
    GoalOpened,
    GoalOpenRequested,
    GoalOpenDecided,
    GoalInputReceived,
    GoalRevised,
    GoalSliceClaimed,
    GoalSliceSettled,
    ApprovalDelegationOpened,
    ApprovalDelegationClosed,
}

impl AgentRunEventKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UserFollowup => "user_followup",
            Self::ObjectContextUpdated => "object_context_updated",
            Self::FileScopeUpdated => "file_scope_updated",
            Self::LiveContextUpdated => "live_context_updated",
            Self::ModelStep => "model_step",
            Self::ToolDiscovery => "tool_discovery",
            Self::PermissionRequested => "permission_requested",
            Self::PermissionDecided => "permission_decided",
            Self::ToolCall => "tool_call",
            Self::ToolResult => "tool_result",
            Self::ArtifactProduced => "artifact_produced",
            Self::BackgroundProgress => "background_progress",
            Self::BackgroundCompletion => "background_completion",
            Self::CancelRequested => "cancel_requested",
            Self::CancelDelivered => "cancel_delivered",
            Self::TaskStatusUpdated => "task_status_updated",
            Self::Superseded => "superseded",
            Self::GoalOpened => "goal_opened",
            Self::GoalOpenRequested => "goal_open_requested",
            Self::GoalOpenDecided => "goal_open_decided",
            Self::GoalInputReceived => "goal_input_received",
            Self::GoalRevised => "goal_revised",
            Self::GoalSliceClaimed => "goal_slice_claimed",
            Self::GoalSliceSettled => "goal_slice_settled",
            Self::ApprovalDelegationOpened => "approval_delegation_opened",
            Self::ApprovalDelegationClosed => "approval_delegation_closed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRunEvent {
    pub schema_version: u16,
    pub event_id: String,
    pub run_id: String,
    pub event_seq: u64,
    /// Revision of user input the event was produced against. Zero is allowed
    /// only for run facts that predate the first user input.
    pub input_revision: u64,
    pub kind: AgentRunEventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correlation_id: Option<String>,
    #[serde(default)]
    pub source_envelope_ids: Vec<String>,
    #[serde(default)]
    pub result_envelope_ids: Vec<String>,
    pub created_at: String,
}

impl AgentRunEvent {
    pub fn validate(&self) -> Result<(), DynamicRunContractError> {
        if self.schema_version != AGENT_RUN_EVENT_SCHEMA_VERSION {
            return Err(DynamicRunContractError::UnsupportedEventVersion(
                self.schema_version,
            ));
        }
        validate_id("event_id", &self.event_id)?;
        validate_id("run_id", &self.run_id)?;
        if self.event_seq == 0 {
            return Err(DynamicRunContractError::InvalidSequence);
        }
        if let Some(value) = &self.correlation_id {
            validate_id("correlation_id", value)?;
        }
        validate_unique_ids("source_envelope_ids", &self.source_envelope_ids)?;
        validate_unique_ids("result_envelope_ids", &self.result_envelope_ids)?;
        validate_text("created_at", &self.created_at, MAX_RUN_EVENT_IDS)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundTaskState {
    Running,
    CancelRequested,
    Succeeded,
    Failed,
    Cancelled,
    OutcomeUnknown,
}

impl BackgroundTaskState {
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Cancelled | Self::OutcomeUnknown
        )
    }

    pub const fn from_completion(completion: CapabilityCompletionClass) -> Self {
        match completion {
            CapabilityCompletionClass::Succeeded => Self::Succeeded,
            CapabilityCompletionClass::Failed => Self::Failed,
            CapabilityCompletionClass::Cancelled => Self::Cancelled,
            CapabilityCompletionClass::OutcomeUnknown => Self::OutcomeUnknown,
        }
    }
}

/// Durable projection for one provider execution that returned Accepted. The
/// provider call identity does not change when Adaptive crosses its foreground
/// budget; there is exactly one task/call/generation and therefore no second
/// authorization reservation or dispatch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundTaskRecord {
    pub schema_version: u16,
    pub task: CapabilityTaskRef,
    pub device_id: String,
    pub turn_id: String,
    pub tool_name: String,
    pub canonical_input_digest_sha256: String,
    pub effect: CapabilityEffect,
    pub execution_policy: ExecutionPolicy,
    pub supports_cancel: bool,
    pub state: BackgroundTaskState,
    pub progress_sequence: u64,
    pub started_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_request_id: Option<String>,
    #[serde(default)]
    pub result_envelope_ids: Vec<String>,
}

impl BackgroundTaskRecord {
    pub fn validate(&self) -> Result<(), DynamicRunContractError> {
        if self.schema_version != BACKGROUND_TASK_SCHEMA_VERSION {
            return Err(DynamicRunContractError::UnsupportedBackgroundTaskVersion(
                self.schema_version,
            ));
        }
        self.task
            .validate()
            .map_err(|error| DynamicRunContractError::InvalidBackgroundTask(error.to_string()))?;
        if !self.device_id.is_empty() {
            validate_id("device_id", &self.device_id)?;
        }
        validate_id("tool_name", &self.tool_name)?;
        validate_id("turn_id", &self.turn_id)?;
        if self.canonical_input_digest_sha256.len() != 64
            || !self
                .canonical_input_digest_sha256
                .bytes()
                .all(|value| value.is_ascii_hexdigit())
        {
            return Err(DynamicRunContractError::InvalidCanonicalInputDigest);
        }
        if matches!(self.execution_policy, ExecutionPolicy::InlineOnly) {
            return Err(DynamicRunContractError::InlineTaskCannotBeBackground);
        }
        validate_text("started_at", &self.started_at, MAX_RUN_EVENT_IDS)?;
        validate_text("updated_at", &self.updated_at, MAX_RUN_EVENT_IDS)?;
        if self.state.is_terminal() != self.terminal_at.is_some() {
            return Err(DynamicRunContractError::InvalidBackgroundTerminalState);
        }
        if self.state == BackgroundTaskState::CancelRequested && self.cancel_request_id.is_none() {
            return Err(DynamicRunContractError::InvalidBackgroundCancelState);
        }
        if let Some(request_id) = &self.cancel_request_id {
            validate_id("cancel_request_id", request_id)?;
        }
        if let Some(terminal_at) = &self.terminal_at {
            validate_text("terminal_at", terminal_at, MAX_RUN_EVENT_IDS)?;
        }
        validate_unique_ids("result_envelope_ids", &self.result_envelope_ids)
    }

    pub fn apply_progress(
        &mut self,
        progress: &CapabilityProgressEvent,
        updated_at: String,
    ) -> Result<(), DynamicRunContractError> {
        self.validate()?;
        progress
            .validate()
            .map_err(|error| DynamicRunContractError::InvalidBackgroundTask(error.to_string()))?;
        if self.state.is_terminal()
            || progress.task != self.task
            || progress.sequence <= self.progress_sequence
        {
            return Err(DynamicRunContractError::StaleBackgroundEvent);
        }
        validate_text("updated_at", &updated_at, MAX_RUN_EVENT_IDS)?;
        self.progress_sequence = progress.sequence;
        self.updated_at = updated_at;
        Ok(())
    }

    pub fn apply_completion(
        &mut self,
        completion: &CapabilityCompletionEvent,
        terminal_at: String,
    ) -> Result<(), DynamicRunContractError> {
        self.validate()?;
        completion
            .validate()
            .map_err(|error| DynamicRunContractError::InvalidBackgroundTask(error.to_string()))?;
        if self.state.is_terminal()
            || completion.task != self.task
            || completion.sequence <= self.progress_sequence
        {
            return Err(DynamicRunContractError::StaleBackgroundEvent);
        }
        validate_text("terminal_at", &terminal_at, MAX_RUN_EVENT_IDS)?;
        self.progress_sequence = completion.sequence;
        self.state = BackgroundTaskState::from_completion(completion.completion);
        self.updated_at = terminal_at.clone();
        self.terminal_at = Some(terminal_at);
        self.result_envelope_ids = completion.result_envelope_ids.clone();
        Ok(())
    }

    pub fn apply_cancel_request(
        &mut self,
        request: &CapabilityCancelRequest,
        updated_at: String,
    ) -> Result<(), DynamicRunContractError> {
        self.validate()?;
        request
            .validate()
            .map_err(|error| DynamicRunContractError::InvalidBackgroundTask(error.to_string()))?;
        if !self.supports_cancel {
            return Err(DynamicRunContractError::BackgroundCancelUnsupported);
        }
        if self.state.is_terminal() || request.task != self.task {
            return Err(DynamicRunContractError::StaleBackgroundEvent);
        }
        if self.state == BackgroundTaskState::CancelRequested {
            return if self.cancel_request_id.as_deref() == Some(request.request_id.as_str()) {
                Ok(())
            } else {
                Err(DynamicRunContractError::StaleBackgroundEvent)
            };
        }
        validate_text("updated_at", &updated_at, MAX_RUN_EVENT_IDS)?;
        self.state = BackgroundTaskState::CancelRequested;
        self.cancel_request_id = Some(request.request_id.clone());
        self.updated_at = updated_at;
        Ok(())
    }
}

/// Prefer actionable work, then the current focus epoch, then the most recently
/// updated records. The returned order is chronological for stable rendering.
pub fn bounded_background_task_projection(
    mut records: Vec<BackgroundTaskRecord>,
    current_input_revision: u64,
) -> Vec<BackgroundTaskRecord> {
    records.sort_by(|left, right| {
        left.state
            .is_terminal()
            .cmp(&right.state.is_terminal())
            .then_with(|| {
                (right.task.input_revision == current_input_revision)
                    .cmp(&(left.task.input_revision == current_input_revision))
            })
            .then_with(|| right.updated_at.cmp(&left.updated_at))
            .then_with(|| right.task.task_id.cmp(&left.task.task_id))
    });
    records.truncate(MAX_BACKGROUND_TASKS_IN_PROJECTION);
    records.sort_by(|left, right| {
        left.updated_at
            .cmp(&right.updated_at)
            .then_with(|| left.task.task_id.cmp(&right.task.task_id))
    });
    records
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundProgressRunEvent {
    pub event: AgentRunEvent,
    pub progress: CapabilityProgressEvent,
}

impl BackgroundProgressRunEvent {
    pub fn validate(&self) -> Result<(), DynamicRunContractError> {
        self.event.validate()?;
        self.progress
            .validate()
            .map_err(|error| DynamicRunContractError::InvalidBackgroundTask(error.to_string()))?;
        if self.event.kind != AgentRunEventKind::BackgroundProgress
            || self.event.run_id != self.progress.task.run_id
            || self.event.input_revision != self.progress.task.input_revision
            || self.event.correlation_id.as_deref() != Some(self.progress.task.task_id.as_str())
            || !self.event.result_envelope_ids.is_empty()
        {
            return Err(DynamicRunContractError::WrongEventKind);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundCompletionRunEvent {
    pub event: AgentRunEvent,
    pub completion: CapabilityCompletionEvent,
}

impl BackgroundCompletionRunEvent {
    pub fn validate(&self) -> Result<(), DynamicRunContractError> {
        self.event.validate()?;
        self.completion
            .validate()
            .map_err(|error| DynamicRunContractError::InvalidBackgroundTask(error.to_string()))?;
        if self.event.kind != AgentRunEventKind::BackgroundCompletion
            || self.event.run_id != self.completion.task.run_id
            || self.event.input_revision != self.completion.task.input_revision
            || self.event.correlation_id.as_deref() != Some(self.completion.task.task_id.as_str())
            || self.event.result_envelope_ids != self.completion.result_envelope_ids
        {
            return Err(DynamicRunContractError::WrongEventKind);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundCancelRequestedRunEvent {
    pub event: AgentRunEvent,
    pub request: CapabilityCancelRequest,
}

/// Durable acknowledgement that the exact, stable cancel request reached the
/// Provider runtime. This does not claim that execution stopped; only a later
/// Provider completion may move the task to `Cancelled`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundCancelDeliveredRunEvent {
    pub event: AgentRunEvent,
    pub request: CapabilityCancelRequest,
}

impl BackgroundCancelDeliveredRunEvent {
    pub fn validate(&self) -> Result<(), DynamicRunContractError> {
        self.event.validate()?;
        self.request
            .validate()
            .map_err(|error| DynamicRunContractError::InvalidBackgroundTask(error.to_string()))?;
        if self.event.kind != AgentRunEventKind::CancelDelivered
            || self.event.run_id != self.request.task.run_id
            || self.event.input_revision != self.request.task.input_revision
            || self.event.correlation_id.as_deref() != Some(self.request.task.task_id.as_str())
            || !self.event.source_envelope_ids.is_empty()
            || !self.event.result_envelope_ids.is_empty()
        {
            return Err(DynamicRunContractError::WrongEventKind);
        }
        Ok(())
    }
}

impl BackgroundCancelRequestedRunEvent {
    pub fn validate(&self) -> Result<(), DynamicRunContractError> {
        self.event.validate()?;
        self.request
            .validate()
            .map_err(|error| DynamicRunContractError::InvalidBackgroundTask(error.to_string()))?;
        if self.event.kind != AgentRunEventKind::CancelRequested
            || self.event.run_id != self.request.task.run_id
            || self.event.input_revision != self.request.task.input_revision
            || self.event.correlation_id.as_deref() != Some(self.request.task.task_id.as_str())
        {
            return Err(DynamicRunContractError::WrongEventKind);
        }
        Ok(())
    }
}

/// The durable acknowledgement unit for a user message. The actual text is
/// persisted in the session conversation; the ledger carries its validated
/// DataEnvelope and ordered revision metadata, not another unbounded copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserFollowupEvent {
    pub event: AgentRunEvent,
    pub client_timezone: String,
    pub actor_id: String,
    pub input_seq: u64,
    pub message_id: String,
    pub message_envelope: DataEnvelope,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<AgentInputTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInputTarget {
    pub reference: String,
    pub device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_generation: Option<u64>,
}

impl AgentInputTarget {
    pub fn fixed(device_id: String) -> Self {
        Self {
            reference: device_id.clone(),
            device_id,
            member_generation: None,
        }
    }

    pub(crate) fn validate_all(targets: &[Self]) -> Result<(), &'static str> {
        use desk_agent_protocol::ai_agent::validate_target_refs;
        validate_target_refs(targets.iter().map(|target| target.reference.as_str()))?;
        validate_target_refs(targets.iter().map(|target| target.device_id.as_str()))?;
        let versioned = targets
            .first()
            .is_some_and(|target| target.member_generation.is_some());
        if targets.iter().any(|target| match target.member_generation {
            Some(generation) => !versioned || generation == 0 || generation > i64::MAX as u64,
            None => versioned,
        }) {
            return Err("invalid agent target membership revision");
        }
        Ok(())
    }

    pub(crate) fn matches_request(
        targets: &[Self],
        session: &crate::session::PersistedAgentSession,
    ) -> bool {
        session.admitted_agent_request_targets() == Some(targets)
    }
}

/// Body-free append-only audit metadata for a task-status projection update.
/// Model-authored `item_id`, `description`, and `note` text remain only in
/// `session.task_status_projection` under session retention rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskStatusAuditItem {
    pub status: TaskStatus,
    pub last_updated_step_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id_source_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_source_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note_source_message_id: Option<String>,
}

/// Append-only evidence for a model-maintained task-status projection update.
/// The projection remains advisory UX state and carries no grant or execution
/// authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskStatusUpdatedEvent {
    pub event: AgentRunEvent,
    pub revision: u64,
    pub item_count: usize,
    pub finalized: bool,
    pub issuing_message_id: String,
    #[serde(default)]
    pub items: Vec<TaskStatusAuditItem>,
}

impl TaskStatusUpdatedEvent {
    pub fn from_projection(
        event: AgentRunEvent,
        projection: &TaskStatusProjection,
        finalized: bool,
        issuing_message_id: String,
    ) -> Self {
        Self {
            event,
            revision: projection.revision,
            item_count: projection.items.len(),
            finalized,
            issuing_message_id,
            items: projection
                .items
                .iter()
                .map(|item| TaskStatusAuditItem {
                    status: item.status,
                    last_updated_step_id: item.last_updated_step_id.clone(),
                    item_id_source_message_id: item.item_id_source_message_id.clone(),
                    description_source_message_id: item.description_source_message_id.clone(),
                    note_source_message_id: item.note_source_message_id.clone(),
                })
                .collect(),
        }
    }

    pub fn validate(&self) -> Result<(), DynamicRunContractError> {
        self.event.validate()?;
        if self.event.kind != AgentRunEventKind::TaskStatusUpdated {
            return Err(DynamicRunContractError::WrongEventKind);
        }
        if self.event.input_revision == 0 || self.revision == 0 {
            return Err(DynamicRunContractError::InvalidRevision);
        }
        if self.item_count != self.items.len() || self.item_count > MAX_TASK_STATUS_ITEMS {
            return Err(DynamicRunContractError::TooManyProjectionItems);
        }
        validate_id("issuing_message_id", &self.issuing_message_id)?;
        for item in &self.items {
            validate_id("last_updated_step_id", &item.last_updated_step_id)?;
            if let Some(id) = &item.item_id_source_message_id {
                validate_id("item_id_source_message_id", id)?;
            }
            if let Some(id) = &item.description_source_message_id {
                validate_id("description_source_message_id", id)?;
            }
            if let Some(id) = &item.note_source_message_id {
                validate_id("note_source_message_id", id)?;
            }
        }
        Ok(())
    }
}

impl UserFollowupEvent {
    pub fn matches_targets(
        &self,
        requested: &[String],
        session: &crate::session::PersistedAgentSession,
    ) -> bool {
        let selectors_match = if session.device_id.is_empty() {
            self.targets
                .iter()
                .map(|target| &target.reference)
                .eq(requested)
        } else {
            requested.is_empty()
                && self.targets == [AgentInputTarget::fixed(session.device_id.clone())]
        };
        selectors_match
            && (self.event.input_revision != session.input_revision
                || self.is_current_target_snapshot(session))
    }

    pub fn is_current_target_snapshot(
        &self,
        session: &crate::session::PersistedAgentSession,
    ) -> bool {
        session.has_admitted_agent_input()
            && self.event.run_id == session.conversation_id
            && self.actor_id == session.actor_id
            && self.event.input_revision == session.input_revision
            && AgentInputTarget::matches_request(&self.targets, session)
    }

    pub fn validate(&self) -> Result<(), DynamicRunContractError> {
        self.event.validate()?;
        if !crate::ai_agent::source::valid_statement_timezone(&self.client_timezone) {
            return Err(DynamicRunContractError::InvalidEnvelope(
                "invalid input timezone".into(),
            ));
        }
        if self.event.kind != AgentRunEventKind::UserFollowup {
            return Err(DynamicRunContractError::WrongEventKind);
        }
        if self.input_seq == 0 || self.event.input_revision == 0 {
            return Err(DynamicRunContractError::InvalidRevision);
        }
        validate_id("actor_id", &self.actor_id)?;
        validate_id("message_id", &self.message_id)?;
        AgentInputTarget::validate_all(&self.targets)
            .map_err(|message| DynamicRunContractError::InvalidEnvelope(message.into()))?;
        self.message_envelope
            .validate()
            .map_err(|error| DynamicRunContractError::InvalidEnvelope(error.to_string()))?;
        if !self
            .event
            .source_envelope_ids
            .iter()
            .any(|id| id == &self.message_envelope.envelope_id)
        {
            return Err(DynamicRunContractError::MissingMessageEnvelope);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionRequestState {
    Pending,
    NeedsRevalidation,
    Approved,
    PartiallyApproved,
    Denied,
    Replaced,
    Withdrawn,
}

impl PermissionRequestState {
    pub const fn can_user_decide(self) -> bool {
        matches!(self, Self::Pending)
    }

    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Approved
                | Self::PartiallyApproved
                | Self::Denied
                | Self::Replaced
                | Self::Withdrawn
        )
    }
}

/// One model-proposed permission item after server normalization. This record is
/// only a request shown to the user; it is deliberately not a grant, reservation,
/// or dispatch authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantRequestItem {
    pub item_id: String,
    pub provider_id: String,
    pub tool_name: String,
    pub expected_effect: CapabilityEffect,
    /// Opaque, bounded resource selectors normalized by the server. Providers
    /// interpret only their own reviewed selector vocabulary.
    #[serde(default)]
    pub resource_scope: Vec<String>,
    /// Opaque, bounded operation selectors (for example `create_file`).
    #[serde(default)]
    pub operation_scope: Vec<String>,
    /// Explicit model/web/mail/chat destinations requested for ExportData.
    #[serde(default)]
    pub export_destinations: Vec<DestinationIdentity>,
    /// Server-canonicalized exact call input whenever the Provider contract
    /// binds authority to immutable arguments. This includes one-shot
    /// high-risk calls and lower-risk browser navigation to an exact URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_input_json: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_input_digest_sha256: Option<String>,
    /// Server-authored plan reviewed with an exact command permission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_confirmation: Option<crate::command_confirmation::CommandConfirmation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_device_target: Option<crate::request_devices::SelectedDeviceTarget>,
    /// Host-resolved identity and exact arguments frozen before owner approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_confirmation: Option<crate::application_launch::LaunchApprovalBinding>,
    /// Host-resolved frozen skill metadata shown before materializing into a directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_materialize_confirmation:
        Option<crate::skill_materialize::SkillMaterializeConfirmationBinding>,
    pub suggested_max_uses: u32,
    pub reason: String,
}

impl GrantRequestItem {
    pub fn validate(&self) -> Result<(), DynamicRunContractError> {
        validate_id("permission_item_id", &self.item_id)?;
        validate_id("permission_provider_id", &self.provider_id)?;
        validate_id("permission_tool_name", &self.tool_name)?;
        validate_scope_values("resource_scope", &self.resource_scope)?;
        validate_scope_values("operation_scope", &self.operation_scope)?;
        if self.export_destinations.len() > MAX_PERMISSION_SCOPE_VALUES {
            return Err(DynamicRunContractError::TooManyPermissionScopeValues(
                "export_destinations",
            ));
        }
        for destination in &self.export_destinations {
            destination
                .validate()
                .map_err(|error| DynamicRunContractError::InvalidDestination(error.to_string()))?;
        }
        match (
            self.canonical_input_json.as_deref(),
            self.canonical_input_digest_sha256.as_deref(),
        ) {
            (None, None) => {}
            (Some(input), Some(digest))
                if !input.is_empty()
                    && input.len() <= MAX_PERMISSION_EXACT_INPUT_BYTES
                    && digest.len() == 64
                    && digest
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                    && format!("{:x}", Sha256::digest(input.as_bytes())) == digest => {}
            _ => return Err(DynamicRunContractError::InvalidCanonicalPermissionInput),
        }
        if self.suggested_max_uses == 0 {
            return Err(DynamicRunContractError::InvalidPermissionLimit);
        }
        if let Some(confirmation) = &self.command_confirmation
            && (self.tool_name != crate::command_confirmation::COMMAND_TOOL
                || self
                    .canonical_input_json
                    .as_deref()
                    .is_none_or(|canonical| confirmation.validate(canonical).is_err())
                || confirmation.resource_scope().ok().as_ref() != Some(&self.resource_scope))
        {
            return Err(DynamicRunContractError::InvalidCanonicalPermissionInput);
        }
        if let Some(target) = &self.selected_device_target {
            validate_id("selected_device", &target.device_id)?;
            validate_id("selected_device_connection", &target.connection_id)?;
            if desk_agent_protocol::ai_agent::validate_target_refs([target.target_ref.as_str()])
                .is_err()
                || target.readiness_revision == 0
                || !crate::ai_agent::ai_agent_provider_registry_ref()
                    .capability_for_tool(&self.tool_name)
                    .is_some_and(|descriptor| {
                        descriptor.wire.effect == self.expected_effect
                            && (self.canonical_input_json.is_some()
                                || crate::permission_tools::permission_input_mode(descriptor)
                                    == "optional_exact_input")
                            && (crate::request_devices::selected_read_descriptor(descriptor)
                                || crate::request_devices::selected_action_descriptor(descriptor))
                    })
                || self.command_confirmation.is_some()
                || self
                    .launch_confirmation
                    .as_ref()
                    .is_some_and(|binding| binding.subject().device_id != target.device_id)
                || self.skill_materialize_confirmation.is_some()
                    && self.tool_name != crate::tool_names::SKILL_MATERIALIZE_BUNDLE
            {
                return Err(DynamicRunContractError::InvalidCanonicalPermissionInput);
            }
        }
        if let Some(binding) = &self.launch_confirmation {
            let canonical = self
                .canonical_input_json
                .as_deref()
                .ok_or(DynamicRunContractError::InvalidCanonicalPermissionInput)?;
            let request: desk_agent_protocol::application_launch::LaunchApplicationRequest =
                serde_json::from_str(canonical)
                    .map_err(|_| DynamicRunContractError::InvalidCanonicalPermissionInput)?;
            if self.tool_name != "app_launch"
                || self.expected_effect != CapabilityEffect::LaunchApp
                || self.command_confirmation.is_some()
                || self.skill_materialize_confirmation.is_some()
                || self.suggested_max_uses != 1
                || binding.resource_scope() != self.resource_scope
                || binding
                    .revalidate(binding.subject(), &request, binding.identity())
                    .is_err()
            {
                return Err(DynamicRunContractError::InvalidCanonicalPermissionInput);
            }
        }
        if let Some(confirmation) = &self.skill_materialize_confirmation {
            let canonical = self
                .canonical_input_json
                .as_deref()
                .ok_or(DynamicRunContractError::InvalidCanonicalPermissionInput)?;
            let call = crate::chat::ToolCall {
                id: self.item_id.clone(),
                name: self.tool_name.clone(),
                arguments_json: canonical.to_owned(),
            };
            if self.tool_name != crate::tool_names::SKILL_MATERIALIZE_BUNDLE
                || self.expected_effect != CapabilityEffect::WriteArtifact
                || self.command_confirmation.is_some()
                || self.launch_confirmation.is_some()
                || self.suggested_max_uses != 1
                || self.resource_scope.len() != 1
                || crate::skill_materialize::SkillMaterializeArgs::parse_from_call(&call).is_err()
                || crate::skill_materialize::validate_confirmation(confirmation).is_err()
            {
                return Err(DynamicRunContractError::InvalidCanonicalPermissionInput);
            }
        }
        validate_text(
            "permission_reason",
            &self.reason,
            MAX_PERMISSION_REASON_BYTES,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRequest {
    pub schema_version: u16,
    pub request_id: String,
    pub input_revision: u64,
    pub state: PermissionRequestState,
    pub items: Vec<GrantRequestItem>,
    pub created_at: String,
    /// Source proof of the requested inputs and scopes: the model output that
    /// requested them, recorded by the host when the request is saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_source: Option<Box<crate::model_content::StoredTextSource>>,
    /// The approval group of one model step this request belongs to. The step
    /// continues only once every request of the group is decided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<PermissionRequestGroup>,
}

/// Prefix of the message of an error rejecting one request of a group save.
const MEMBER_REJECTED_PREFIX: &str = "permission group member rejected: ";

/// The error a host returns when one request of a group fails its
/// per-request authority or validation check during the group save.
pub fn group_member_rejected(request_id: &str) -> desk_agent_protocol::AgentError {
    desk_agent_protocol::AgentError {
        kind: desk_agent_protocol::AgentErrorKind::PermissionDenied,
        message: format!("{MEMBER_REJECTED_PREFIX}{request_id}"),
        retryable: false,
        safe_for_model: false,
        error_code: Some(desk_utils::error::DeskErrorCode::PERMISSION_GROUP_MEMBER_REJECTED.code()),
    }
}

/// The request a group save rejected, when `error` is that rejection.
pub fn rejected_group_member(error: &desk_agent_protocol::AgentError) -> Option<&str> {
    (error.error_code
        == Some(desk_utils::error::DeskErrorCode::PERMISSION_GROUP_MEMBER_REJECTED.code()))
    .then(|| error.message.strip_prefix(MEMBER_REJECTED_PREFIX))
    .flatten()
}

/// Position of a request in the approval group created for one model step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRequestGroup {
    pub group_id: String,
    /// The call's position in execution order, from 0.
    pub order: u16,
    pub size: u16,
}

impl PermissionRequest {
    /// A selected device command uses the device already sealed into its plan.
    /// Web permissions and mixed batches have no selected command target.
    pub fn exact_command(&self) -> Option<&crate::command_confirmation::CommandConfirmation> {
        let [item] = self.items.as_slice() else {
            return None;
        };
        (item.tool_name == crate::command_confirmation::COMMAND_TOOL)
            .then_some(item.command_confirmation.as_ref())
            .flatten()
    }

    pub(crate) fn is_unattended_eligible_shape(&self) -> bool {
        let [item] = self.items.as_slice() else {
            return false;
        };
        if item.tool_name == crate::tool_names::COMMAND_RUN {
            self.exact_command()
                .is_some_and(|command| !command.is_interactive())
        } else if crate::agent_approval_mode::is_unattended_desktop_tool(&item.tool_name) {
            item.canonical_input_json.is_some()
                && item.canonical_input_digest_sha256.is_some()
                && crate::application_ui::from_canonical(
                    &item.tool_name,
                    item.canonical_input_json.as_deref(),
                )
                .is_none()
        } else {
            crate::agent_approval_mode::is_unattended_desktop_read_tool(&item.tool_name)
        }
    }

    pub fn selected_device_target(&self) -> Option<&crate::request_devices::SelectedDeviceTarget> {
        let target = self.items.first()?.selected_device_target.as_ref()?;
        self.items
            .iter()
            .all(|item| item.selected_device_target.as_ref() == Some(target))
            .then_some(target)
    }

    pub fn selected_device_id(&self) -> Option<&str> {
        self.exact_command()
            .map(|command| command.target_device_id.as_str())
            .or_else(|| {
                self.selected_device_target()
                    .map(|target| target.device_id.as_str())
            })
    }

    pub fn validate(&self) -> Result<(), DynamicRunContractError> {
        if self.schema_version != PERMISSION_REQUEST_SCHEMA_VERSION {
            return Err(DynamicRunContractError::UnsupportedPermissionVersion(
                self.schema_version,
            ));
        }
        validate_id("permission_request_id", &self.request_id)?;
        if self.input_revision == 0 {
            return Err(DynamicRunContractError::InvalidRevision);
        }
        validate_text("permission_created_at", &self.created_at, MAX_RUN_EVENT_IDS)?;
        if self.items.is_empty() || self.items.len() > MAX_PERMISSION_REQUEST_ITEMS {
            return Err(DynamicRunContractError::InvalidPermissionItemCount);
        }
        if let Some(group) = &self.group {
            validate_id("permission_group_id", &group.group_id)?;
            if group.order >= group.size || usize::from(group.size) > MAX_PERMISSION_REQUESTS {
                return Err(DynamicRunContractError::InvalidPermissionItemCount);
            }
        }
        if self
            .items
            .iter()
            .any(|item| item.selected_device_target.is_some())
            && (self.selected_device_target().is_none() || self.exact_command().is_some())
        {
            return Err(DynamicRunContractError::InvalidCanonicalPermissionInput);
        }
        let mut ids = BTreeSet::new();
        for item in &self.items {
            item.validate()?;
            if !ids.insert(item.item_id.as_str()) {
                return Err(DynamicRunContractError::DuplicatePermissionItem);
            }
        }
        Ok(())
    }

    /// A newer user requirement invalidates approval of an unresolved request.
    /// The model must explicitly replace, withdraw, or re-request it against the
    /// new revision; the UI must not allow a stale request to be approved.
    pub fn require_revalidation(&mut self, current_input_revision: u64) -> bool {
        if self.state == PermissionRequestState::Pending
            && current_input_revision > self.input_revision
        {
            self.state = PermissionRequestState::NeedsRevalidation;
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRequestedEvent {
    pub event: AgentRunEvent,
    pub request: PermissionRequest,
    /// Captured by the host at proposal commit, under the approval mode fence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_mode_revision: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum PermissionItemDecision {
    Approve {
        #[serde(default)]
        resource_scope: Vec<String>,
        #[serde(default)]
        operation_scope: Vec<String>,
        #[serde(default)]
        export_destinations: Vec<DestinationIdentity>,
        max_uses: u32,
    },
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionDecisionItem {
    pub item_id: String,
    #[serde(flatten)]
    pub decision: PermissionItemDecision,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiPermissionDecisionEvidence {
    pub item_id: String,
    pub candidate_id: String,
    pub candidate_expires_at_unix_ms: u64,
    pub model_config_revision: u64,
    pub reason_code: String,
    pub reason: String,
    /// What the reviewer saw, so the reason can be shown to the executing
    /// model when it can be traced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<crate::proposal_review::provenance::ReviewProvenance>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SystemPermissionDecisionEvidence {
    pub item_id: String,
    pub candidate_id: Option<String>,
    pub reason_code: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
pub enum PermissionDecisionSource {
    UserDecision,
    OwnerNoReview {
        authorization: desk_agent_protocol::capability_grant::NoReviewGrantProvenance,
    },
    AutomaticReview {
        delegation_id: String,
        delegation_revision: u64,
        reviews: Vec<AiPermissionDecisionEvidence>,
        failures: Vec<SystemPermissionDecisionEvidence>,
        /// The goal binding the review was bound to, so a grouped request's
        /// grant minted at group settlement checks the same goal.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        goal_binding: Option<(String, u64)>,
    },
    /// The server refused automatic permission issuance. This non-execution
    /// decision is never attributed to the reviewer model or owner.
    SystemDecision {
        reason_code: String,
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionDecidedEvent {
    pub event: AgentRunEvent,
    pub request_id: String,
    pub request_input_revision: u64,
    pub resulting_state: PermissionRequestState,
    pub items: Vec<PermissionDecisionItem>,
    pub decision_source: PermissionDecisionSource,
}

impl PermissionDecisionSource {
    pub fn system_reason_for_item(&self, item_id: &str) -> Option<&str> {
        match self {
            Self::SystemDecision { reason_code, .. } => Some(reason_code),
            Self::AutomaticReview { failures, .. } => failures
                .iter()
                .find(|failure| failure.item_id == item_id)
                .map(|failure| failure.reason_code.as_str()),
            Self::UserDecision | Self::OwnerNoReview { .. } => None,
        }
    }

    pub fn item_actor(&self, item_id: &str) -> PermissionDecisionActor {
        match self {
            Self::UserDecision => PermissionDecisionActor::Owner,
            Self::OwnerNoReview { .. } => PermissionDecisionActor::OwnerNoReview,
            Self::AutomaticReview { reviews, .. }
                if reviews.iter().any(|review| review.item_id == item_id) =>
            {
                PermissionDecisionActor::AiApproval
            }
            _ => PermissionDecisionActor::System,
        }
    }

    pub fn actor(&self) -> PermissionDecisionActor {
        match self {
            Self::UserDecision => PermissionDecisionActor::Owner,
            Self::OwnerNoReview { .. } => PermissionDecisionActor::OwnerNoReview,
            Self::SystemDecision { .. } => PermissionDecisionActor::System,
            Self::AutomaticReview { reviews, .. } if reviews.is_empty() => {
                PermissionDecisionActor::System
            }
            Self::AutomaticReview { failures, .. } if failures.is_empty() => {
                PermissionDecisionActor::AiApproval
            }
            Self::AutomaticReview { .. } => PermissionDecisionActor::Mixed,
        }
    }
}

/// Bounded decision metadata kept with the request projection. The immutable
/// event remains the source for reviewer rationale and the exact grant terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecisionActor {
    Owner,
    AiApproval,
    System,
    Mixed,
    OwnerNoReview,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionItemDisposition {
    /// Local policy denial, independent of AI provenance and feedback.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub review_limited: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub denial: Option<Box<crate::proposal_review::provenance::ReviewProvenance>>,
    pub item_id: String,
    pub approved: bool,
    pub actor: PermissionDecisionActor,
    pub reason_code: Option<crate::approval_review::ApprovalReasonCode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionDecisionProjection {
    pub request_id: String,
    pub input_revision: u64,
    pub actor: PermissionDecisionActor,
    pub items: Vec<PermissionItemDisposition>,
}

impl PermissionDecisionProjection {
    pub fn from_event(event: &PermissionDecidedEvent) -> Result<Self, DynamicRunContractError> {
        event.validate()?;
        Ok(Self {
            request_id: event.request_id.clone(),
            input_revision: event.request_input_revision,
            actor: event.decision_source.actor(),
            items: event
                .items
                .iter()
                .map(|item| {
                    let reason_code = match &event.decision_source {
                        PermissionDecisionSource::AutomaticReview { reviews, .. } => reviews
                            .iter()
                            .find(|review| review.item_id == item.item_id)
                            .and_then(|review| {
                                crate::approval_review::ApprovalReasonCode::parse(
                                    &review.reason_code,
                                )
                            }),
                        _ => None,
                    };
                    PermissionItemDisposition {
                        review_limited: match &event.decision_source {
                            PermissionDecisionSource::AutomaticReview { failures, .. } => {
                                failures.iter().any(|failure| {
                                    failure.item_id == item.item_id
                                        && failure.reason_code == "approval_repeat_limit"
                                })
                            }
                            PermissionDecisionSource::SystemDecision { reason_code, .. } => {
                                reason_code == "approval_repeat_limit"
                            }
                            _ => false,
                        },
                        denial: match &event.decision_source {
                            PermissionDecisionSource::AutomaticReview { reviews, .. }
                                if matches!(item.decision, PermissionItemDecision::Deny) =>
                            {
                                reviews
                                    .iter()
                                    .find(|r| r.item_id == item.item_id)
                                    .and_then(|r| r.provenance.as_ref())
                                    .filter(|p| p.feedback.is_some())
                                    .cloned()
                                    .map(Box::new)
                            }
                            _ => None,
                        },
                        item_id: item.item_id.clone(),
                        approved: matches!(&item.decision, PermissionItemDecision::Approve { .. }),
                        actor: event.decision_source.item_actor(&item.item_id),
                        reason_code,
                    }
                })
                .collect(),
        })
    }

    pub fn validate_for(&self, request: &PermissionRequest) -> Result<(), DynamicRunContractError> {
        if self.request_id != request.request_id
            || self.input_revision != request.input_revision
            || self.items.len() != request.items.len()
            || !matches!(
                request.state,
                PermissionRequestState::Approved
                    | PermissionRequestState::PartiallyApproved
                    | PermissionRequestState::Denied
            )
        {
            return Err(DynamicRunContractError::PermissionEventMismatch);
        }
        let mut seen = BTreeSet::new();
        for item in &self.items {
            validate_id("permission_item_id", &item.item_id)?;
            if item.actor == PermissionDecisionActor::Mixed
                || (self.actor != PermissionDecisionActor::Mixed && item.actor != self.actor)
                || (item.actor == PermissionDecisionActor::System && item.approved)
                || !seen.insert(item.item_id.as_str())
                || !request
                    .items
                    .iter()
                    .any(|requested| requested.item_id == item.item_id)
            {
                return Err(DynamicRunContractError::PermissionEventMismatch);
            }
        }
        if self.actor == PermissionDecisionActor::Mixed
            && (!self
                .items
                .iter()
                .any(|item| item.actor == PermissionDecisionActor::AiApproval)
                || !self
                    .items
                    .iter()
                    .any(|item| item.actor == PermissionDecisionActor::System)
                || self.items.iter().any(|item| {
                    !matches!(
                        item.actor,
                        PermissionDecisionActor::AiApproval | PermissionDecisionActor::System
                    )
                }))
        {
            return Err(DynamicRunContractError::PermissionEventMismatch);
        }
        if self.actor == PermissionDecisionActor::OwnerNoReview
            && (!request.is_unattended_eligible_shape()
                || request.state != PermissionRequestState::Approved)
        {
            return Err(DynamicRunContractError::PermissionEventMismatch);
        }
        let approvals = self.items.iter().filter(|item| item.approved).count();
        let expected = if approvals == 0 {
            PermissionRequestState::Denied
        } else if approvals == self.items.len() {
            PermissionRequestState::Approved
        } else {
            PermissionRequestState::PartiallyApproved
        };
        if request.state != expected {
            return Err(DynamicRunContractError::PermissionEventMismatch);
        }
        Ok(())
    }
}

impl PermissionDecidedEvent {
    pub fn validate(&self) -> Result<(), DynamicRunContractError> {
        self.event.validate()?;
        if self.event.kind != AgentRunEventKind::PermissionDecided
            || self.event.correlation_id.as_deref() != Some(self.request_id.as_str())
            || self.event.input_revision != self.request_input_revision
            || !matches!(
                self.resulting_state,
                PermissionRequestState::Approved
                    | PermissionRequestState::PartiallyApproved
                    | PermissionRequestState::Denied
            )
        {
            return Err(DynamicRunContractError::PermissionEventMismatch);
        }
        validate_id("permission_request_id", &self.request_id)?;
        if self.items.is_empty() || self.items.len() > MAX_PERMISSION_REQUEST_ITEMS {
            return Err(DynamicRunContractError::InvalidPermissionItemCount);
        }
        let mut ids = BTreeSet::new();
        for item in &self.items {
            validate_id("permission_item_id", &item.item_id)?;
            if !ids.insert(item.item_id.as_str()) {
                return Err(DynamicRunContractError::DuplicatePermissionItem);
            }
            if let PermissionItemDecision::Approve {
                resource_scope,
                operation_scope,
                export_destinations,
                max_uses,
            } = &item.decision
            {
                validate_scope_values("resource_scope", resource_scope)?;
                validate_scope_values("operation_scope", operation_scope)?;
                if export_destinations.len() > MAX_PERMISSION_SCOPE_VALUES {
                    return Err(DynamicRunContractError::TooManyPermissionScopeValues(
                        "export_destinations",
                    ));
                }
                for destination in export_destinations {
                    destination.validate().map_err(|error| {
                        DynamicRunContractError::InvalidDestination(error.to_string())
                    })?;
                }
                if *max_uses == 0 {
                    return Err(DynamicRunContractError::InvalidPermissionLimit);
                }
            }
        }
        let approved = self
            .items
            .iter()
            .filter(|item| matches!(&item.decision, PermissionItemDecision::Approve { .. }))
            .count();
        let expected_state = if approved == 0 {
            PermissionRequestState::Denied
        } else if approved == self.items.len() {
            PermissionRequestState::Approved
        } else {
            PermissionRequestState::PartiallyApproved
        };
        if self.resulting_state != expected_state {
            return Err(DynamicRunContractError::PermissionEventMismatch);
        }
        if let PermissionDecisionSource::OwnerNoReview { authorization } = &self.decision_source
            && (authorization.validate().is_err()
                || authorization.decision_event_id != self.event.event_id
                || approved != 1
                || self.items.len() != 1
                || !matches!(&self.items[0].decision,
                    PermissionItemDecision::Approve { max_uses, export_destinations, .. }
                    if (1..=crate::permission_tools::MAX_REQUEST_USES).contains(max_uses)
                        && export_destinations.is_empty()))
        {
            return Err(DynamicRunContractError::PermissionEventMismatch);
        }
        if let PermissionDecisionSource::SystemDecision {
            reason_code,
            reason,
        } = &self.decision_source
            && (self.resulting_state != PermissionRequestState::Denied
                || approved != 0
                || reason_code.is_empty()
                || reason_code.len() > 64
                || !reason_code
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
                || reason.trim().is_empty()
                || reason.len() > 2_048)
        {
            return Err(DynamicRunContractError::PermissionEventMismatch);
        }
        if let PermissionDecisionSource::AutomaticReview {
            delegation_id,
            delegation_revision,
            reviews,
            failures,
            ..
        } = &self.decision_source
        {
            validate_id("approval_delegation_id", delegation_id)?;
            if *delegation_revision == 0 || reviews.len() + failures.len() != self.items.len() {
                return Err(DynamicRunContractError::PermissionEventMismatch);
            }
            let mut reviewed = BTreeSet::new();
            for review in reviews {
                validate_id("permission_item_id", &review.item_id)?;
                validate_id("approval_candidate_id", &review.candidate_id)?;
                if !reviewed.insert(review.item_id.as_str())
                    || !ids.contains(review.item_id.as_str())
                    || review.candidate_expires_at_unix_ms == 0
                    || review.model_config_revision == 0
                    || review.reason_code.is_empty()
                    || review.reason_code.len() > 64
                    || !review.reason_code.bytes().all(|byte| {
                        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'
                    })
                    || review.reason.trim().is_empty()
                    || review.reason.len() > 2_048
                {
                    return Err(DynamicRunContractError::PermissionEventMismatch);
                }
            }
            for failure in failures {
                validate_id("permission_item_id", &failure.item_id)?;
                if let Some(id) = &failure.candidate_id {
                    validate_id("approval_candidate_id", id)?;
                }
                if !reviewed.insert(failure.item_id.as_str())
                    || !ids.contains(failure.item_id.as_str())
                    || !self.items.iter().any(|item| {
                        item.item_id == failure.item_id
                            && item.decision == PermissionItemDecision::Deny
                    })
                    || failure.reason_code.is_empty()
                    || failure.reason_code.len() > 64
                    || !failure
                        .reason_code
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                    || failure.reason.trim().is_empty()
                    || failure.reason.len() > 2048
                {
                    return Err(DynamicRunContractError::PermissionEventMismatch);
                }
            }
        }
        Ok(())
    }
}

impl PermissionRequest {
    /// Validate a complete user decision against the normalized request, then
    /// update only this request projection. Approved scope must be a subset and
    /// limits may only narrow. This still does not mint a grant.
    pub fn apply_user_decision(
        &mut self,
        items: &[PermissionDecisionItem],
    ) -> Result<PermissionRequestState, DynamicRunContractError> {
        if self.state != PermissionRequestState::Pending || items.len() != self.items.len() {
            return Err(DynamicRunContractError::PermissionNotDecidable);
        }
        let decisions = items
            .iter()
            .map(|item| (item.item_id.as_str(), &item.decision))
            .collect::<std::collections::BTreeMap<_, _>>();
        if decisions.len() != items.len() {
            return Err(DynamicRunContractError::DuplicatePermissionItem);
        }
        let mut approved = 0usize;
        for requested in &self.items {
            let decision = decisions
                .get(requested.item_id.as_str())
                .ok_or(DynamicRunContractError::PermissionDecisionIncomplete)?;
            if let PermissionItemDecision::Approve {
                resource_scope,
                operation_scope,
                export_destinations,
                max_uses,
            } = decision
            {
                if !is_subset(resource_scope, &requested.resource_scope)
                    || !is_subset(operation_scope, &requested.operation_scope)
                    || !export_destinations
                        .iter()
                        .all(|destination| requested.export_destinations.contains(destination))
                    || *max_uses > requested.suggested_max_uses
                    || *max_uses == 0
                {
                    return Err(DynamicRunContractError::PermissionDecisionWidensScope);
                }
                approved += 1;
            }
        }
        self.state = if approved == 0 {
            PermissionRequestState::Denied
        } else if approved == self.items.len() {
            PermissionRequestState::Approved
        } else {
            PermissionRequestState::PartiallyApproved
        };
        Ok(self.state)
    }
}

impl PermissionRequestedEvent {
    pub fn validate(&self) -> Result<(), DynamicRunContractError> {
        self.event.validate()?;
        self.request.validate()?;
        if self.event.kind != AgentRunEventKind::PermissionRequested {
            return Err(DynamicRunContractError::WrongEventKind);
        }
        if self.event.input_revision != self.request.input_revision
            || self.event.correlation_id.as_deref() != Some(self.request.request_id.as_str())
            || self.approval_mode_revision.is_some_and(|revision| {
                revision <= 1 || !self.request.is_unattended_eligible_shape()
            })
        {
            return Err(DynamicRunContractError::PermissionEventMismatch);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DynamicRunContractError {
    UnsupportedEventVersion(u16),
    UnsupportedProjectionVersion(u16),
    UnsupportedPermissionVersion(u16),
    UnsupportedBackgroundTaskVersion(u16),
    EmptyField(&'static str),
    OversizedField(&'static str),
    InvalidSequence,
    InvalidRevision,
    TooManyProjectionItems,
    DuplicateProjectionItem,
    InvalidPermissionItemCount,
    DuplicatePermissionItem,
    TooManyPermissionScopeValues(&'static str),
    DuplicatePermissionScopeValue(&'static str),
    InvalidPermissionLimit,
    InvalidCanonicalPermissionInput,
    InvalidDestination(String),
    PermissionEventMismatch,
    PermissionNotDecidable,
    PermissionDecisionIncomplete,
    PermissionDecisionWidensScope,
    InlineTaskCannotBeBackground,
    InvalidBackgroundTerminalState,
    InvalidBackgroundCancelState,
    InvalidBackgroundTask(String),
    InvalidCanonicalInputDigest,
    StaleBackgroundEvent,
    BackgroundCancelUnsupported,
    TooManyIds(&'static str),
    DuplicateId(&'static str),
    WrongEventKind,
    MissingMessageEnvelope,
    InvalidEnvelope(String),
}

impl fmt::Display for DynamicRunContractError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for DynamicRunContractError {}

fn validate_id(field: &'static str, value: &str) -> Result<(), DynamicRunContractError> {
    validate_text(field, value, MAX_RUN_EVENT_IDS)
}

fn validate_text(
    field: &'static str,
    value: &str,
    max_bytes: usize,
) -> Result<(), DynamicRunContractError> {
    if value.trim().is_empty() {
        Err(DynamicRunContractError::EmptyField(field))
    } else if value.len() > max_bytes {
        Err(DynamicRunContractError::OversizedField(field))
    } else {
        Ok(())
    }
}

fn validate_unique_ids(
    field: &'static str,
    values: &[String],
) -> Result<(), DynamicRunContractError> {
    if values.len() > MAX_RUN_EVENT_IDS {
        return Err(DynamicRunContractError::TooManyIds(field));
    }
    let mut unique = BTreeSet::new();
    for value in values {
        validate_id(field, value)?;
        if !unique.insert(value.as_str()) {
            return Err(DynamicRunContractError::DuplicateId(field));
        }
    }
    Ok(())
}

fn validate_scope_values(
    field: &'static str,
    values: &[String],
) -> Result<(), DynamicRunContractError> {
    if values.len() > MAX_PERMISSION_SCOPE_VALUES {
        return Err(DynamicRunContractError::TooManyPermissionScopeValues(field));
    }
    let mut unique = BTreeSet::new();
    for value in values {
        validate_text(field, value, MAX_TASK_DESCRIPTION_BYTES)?;
        if !unique.insert(value.as_str()) {
            return Err(DynamicRunContractError::DuplicatePermissionScopeValue(
                field,
            ));
        }
    }
    Ok(())
}

fn is_subset(values: &[String], allowed: &[String]) -> bool {
    values.iter().all(|value| allowed.contains(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn projection() -> TaskStatusProjection {
        TaskStatusProjection {
            schema_version: TASK_STATUS_PROJECTION_SCHEMA_VERSION,
            revision: 1,
            items: vec![TaskStatusItem {
                item_id: "collect-inputs".into(),
                description: "Collect the selected workbook inputs".into(),
                status: TaskStatus::InProgress,
                note: Some("AI assessment; user may correct it".into()),
                last_updated_step_id: "step-1".into(),
                item_id_source_message_id: None,
                description_source_message_id: None,
                note_source_message_id: None,
            }],
            updated_at: "2026-08-25T00:00:00Z".into(),
        }
    }

    #[test]
    fn task_projection_is_bounded_and_has_stable_unique_ids() {
        projection().validate().unwrap();
        let mut duplicate = projection();
        duplicate.items.push(duplicate.items[0].clone());
        assert_eq!(
            duplicate.validate(),
            Err(DynamicRunContractError::DuplicateProjectionItem)
        );
    }

    #[test]
    fn projection_is_not_an_authorization_or_execution_record() {
        let value = serde_json::to_value(projection()).unwrap();
        for forbidden in [
            "grant_id",
            "approval_id",
            "dispatch_intent",
            "execution_id",
            "artifact_bytes",
        ] {
            assert!(value.get(forbidden).is_none());
        }
    }

    #[test]
    fn event_requires_monotonic_sequence_and_closed_kind() {
        let event = AgentRunEvent {
            schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
            event_id: "event-1".into(),
            run_id: "run-1".into(),
            event_seq: 1,
            input_revision: 1,
            kind: AgentRunEventKind::ModelStep,
            correlation_id: Some("turn-1".into()),
            source_envelope_ids: vec!["input-1".into()],
            result_envelope_ids: Vec::new(),
            created_at: "2026-08-25T00:00:00Z".into(),
        };
        event.validate().unwrap();
        let encoded = serde_json::to_string(&event).unwrap();
        assert!(encoded.contains("model_step"));
        let unknown = encoded.replace("model_step", "arbitrary_future_effect");
        assert!(serde_json::from_str::<AgentRunEvent>(&unknown).is_err());
    }

    #[test]
    fn task_status_event_carries_projection_without_authority() {
        let proj = projection();
        let update = TaskStatusUpdatedEvent::from_projection(
            AgentRunEvent {
                schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
                event_id: "status-1".into(),
                run_id: "run-1".into(),
                event_seq: 2,
                input_revision: 1,
                kind: AgentRunEventKind::TaskStatusUpdated,
                correlation_id: Some("call-1".into()),
                source_envelope_ids: Vec::new(),
                result_envelope_ids: Vec::new(),
                created_at: "2026-08-25T00:00:00Z".into(),
            },
            &proj,
            false,
            "assistant-1".into(),
        );
        update.validate().unwrap();
        let json = serde_json::to_value(update).unwrap();
        let encoded = json.to_string();
        assert!(!encoded.contains("grant_id"));
        assert!(!encoded.contains("execution_id"));
        assert!(!encoded.contains(&proj.items[0].description));
        assert!(!encoded.contains(&proj.items[0].item_id));
    }

    fn permission_request() -> PermissionRequest {
        PermissionRequest {
            input_source: None,
            schema_version: PERMISSION_REQUEST_SCHEMA_VERSION,
            request_id: "permission-1".into(),
            input_revision: 2,
            state: PermissionRequestState::Pending,
            items: vec![GrantRequestItem {
                command_confirmation: None,
                selected_device_target: None,
                launch_confirmation: None,
                skill_materialize_confirmation: None,
                item_id: "write-report".into(),
                provider_id: "file.workspace".into(),
                tool_name: "create_report".into(),
                expected_effect: CapabilityEffect::WriteArtifact,
                resource_scope: vec!["directory:chosen-output".into()],
                operation_scope: vec!["create_file".into()],
                export_destinations: Vec::new(),
                canonical_input_json: None,
                canonical_input_digest_sha256: None,
                suggested_max_uses: 1,
                reason: "Create the report requested by the user".into(),
            }],
            created_at: "2026-08-25T00:00:00Z".into(),
            group: None,
        }
    }

    #[test]
    fn permission_request_is_bounded_and_never_contains_a_grant() {
        let request = permission_request();
        request.validate().unwrap();
        let json = serde_json::to_value(request).unwrap().to_string();
        for forbidden in ["grant_id", "reservation", "dispatch_intent", "execution_id"] {
            assert!(!json.contains(forbidden));
        }
    }

    #[test]
    fn newer_input_moves_only_pending_permission_to_needs_revalidation() {
        let mut request = permission_request();
        assert!(request.require_revalidation(3));
        assert_eq!(request.state, PermissionRequestState::NeedsRevalidation);
        assert!(!request.state.can_user_decide());
        assert!(!request.require_revalidation(4));

        let mut decided = permission_request();
        decided.state = PermissionRequestState::Denied;
        assert!(!decided.require_revalidation(3));
        assert!(decided.state.is_terminal());
    }

    #[test]
    fn permission_event_binds_request_to_input_revision() {
        let request = permission_request();
        let update = PermissionRequestedEvent {
            approval_mode_revision: None,
            event: AgentRunEvent {
                schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
                event_id: "permission-event-1".into(),
                run_id: "run-1".into(),
                event_seq: 4,
                input_revision: request.input_revision,
                kind: AgentRunEventKind::PermissionRequested,
                correlation_id: Some(request.request_id.clone()),
                source_envelope_ids: vec!["model-output-1".into()],
                result_envelope_ids: Vec::new(),
                created_at: "2026-08-25T00:00:00Z".into(),
            },
            request,
        };
        update.validate().unwrap();
        let mut mismatched = update;
        mismatched.request.input_revision += 1;
        assert_eq!(
            mismatched.validate(),
            Err(DynamicRunContractError::PermissionEventMismatch)
        );
    }

    #[test]
    fn user_decision_can_only_narrow_and_is_not_a_grant() {
        let mut request = permission_request();
        let decisions = vec![PermissionDecisionItem {
            item_id: "write-report".into(),
            decision: PermissionItemDecision::Approve {
                resource_scope: vec!["directory:chosen-output".into()],
                operation_scope: vec!["create_file".into()],
                export_destinations: Vec::new(),
                max_uses: 1,
            },
        }];
        assert_eq!(
            request.apply_user_decision(&decisions).unwrap(),
            PermissionRequestState::Approved
        );

        let mut widening = permission_request();
        let mut bad = decisions;
        if let PermissionItemDecision::Approve { resource_scope, .. } = &mut bad[0].decision {
            resource_scope.push("directory:anywhere".into());
        }
        assert_eq!(
            widening.apply_user_decision(&bad),
            Err(DynamicRunContractError::PermissionDecisionWidensScope)
        );
        let json = serde_json::to_value(&request).unwrap().to_string();
        assert!(!json.contains("grant_id"));
    }

    #[test]
    fn ai_permission_decision_requires_reason_for_every_item() {
        let mut request = permission_request();
        let items = vec![PermissionDecisionItem {
            item_id: "write-report".into(),
            decision: PermissionItemDecision::Deny,
        }];
        request.apply_user_decision(&items).unwrap();
        let mut event = PermissionDecidedEvent {
            event: AgentRunEvent {
                schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
                event_id: "decision-event".into(),
                run_id: "run-1".into(),
                event_seq: 5,
                input_revision: request.input_revision,
                kind: AgentRunEventKind::PermissionDecided,
                correlation_id: Some(request.request_id.clone()),
                source_envelope_ids: vec![],
                result_envelope_ids: vec![],
                created_at: "2026-09-23T00:00:01Z".into(),
            },
            request_id: request.request_id,
            request_input_revision: request.input_revision,
            resulting_state: request.state,
            items,
            decision_source: PermissionDecisionSource::AutomaticReview {
                failures: vec![],
                delegation_id: "delegation-1".into(),
                delegation_revision: 1,
                reviews: vec![AiPermissionDecisionEvidence {
                    item_id: "write-report".into(),
                    candidate_id: "candidate-1".into(),
                    candidate_expires_at_unix_ms: 10_000,
                    model_config_revision: 1,
                    reason_code: "scope_too_broad".into(),
                    reason: "The proposed output path includes unrelated files".into(),
                    provenance: None,
                }],
                goal_binding: None,
            },
        };
        event.validate().unwrap();
        let mut unavailable = event.clone();
        unavailable.decision_source = PermissionDecisionSource::SystemDecision {
            reason_code: "approval_ai_fault".into(),
            reason: "Approval AI unavailable; nothing was executed".into(),
        };
        unavailable.validate().unwrap();
        assert_eq!(
            PermissionDecisionProjection::from_event(&unavailable)
                .unwrap()
                .actor,
            PermissionDecisionActor::System,
        );
        unavailable.resulting_state = PermissionRequestState::Approved;
        assert_eq!(
            unavailable.validate(),
            Err(DynamicRunContractError::PermissionEventMismatch),
        );
        let mut wrong_state = event.clone();
        wrong_state.resulting_state = PermissionRequestState::Approved;
        assert_eq!(
            wrong_state.validate(),
            Err(DynamicRunContractError::PermissionEventMismatch)
        );
        if let PermissionDecisionSource::AutomaticReview { reviews, .. } =
            &mut event.decision_source
        {
            reviews[0].item_id = "different-item".into();
        }
        assert_eq!(
            event.validate(),
            Err(DynamicRunContractError::PermissionEventMismatch)
        );
    }

    #[test]
    fn permission_decision_projection_preserves_each_item_and_actor() {
        let mut request = permission_request();
        let mut second = request.items[0].clone();
        second.item_id = "other-item".into();
        request.items.push(second);
        let projection = PermissionDecisionProjection {
            request_id: request.request_id.clone(),
            input_revision: request.input_revision,
            actor: PermissionDecisionActor::AiApproval,
            items: vec![
                PermissionItemDisposition {
                    review_limited: false,
                    denial: None,
                    item_id: "write-report".into(),
                    approved: true,
                    actor: PermissionDecisionActor::AiApproval,
                    reason_code: None,
                },
                PermissionItemDisposition {
                    review_limited: false,
                    denial: None,
                    item_id: "other-item".into(),
                    approved: false,
                    actor: PermissionDecisionActor::AiApproval,
                    reason_code: None,
                },
            ],
        };
        request.state = PermissionRequestState::PartiallyApproved;
        projection.validate_for(&request).unwrap();
        let mut invalid = projection.clone();
        invalid.items[1].item_id = "write-report".into();
        assert_eq!(
            invalid.validate_for(&request),
            Err(DynamicRunContractError::PermissionEventMismatch)
        );
        request.state = PermissionRequestState::Approved;
        assert_eq!(
            projection.validate_for(&request),
            Err(DynamicRunContractError::PermissionEventMismatch)
        );
    }

    #[test]
    fn adaptive_background_task_keeps_one_call_and_rejects_stale_events() {
        let task = CapabilityTaskRef {
            task_id: "task-1".into(),
            call_id: "call-1".into(),
            run_id: "run-1".into(),
            provider_id: "file.workspace".into(),
            capability_id: "file.report.create".into(),
            input_revision: 2,
            generation: 1,
        };
        let mut record = BackgroundTaskRecord {
            schema_version: BACKGROUND_TASK_SCHEMA_VERSION,
            device_id: "device".into(),
            task: task.clone(),
            turn_id: "turn-1".into(),
            tool_name: "create_report".into(),
            canonical_input_digest_sha256:
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            effect: CapabilityEffect::WriteArtifact,
            execution_policy: ExecutionPolicy::Adaptive {
                foreground_budget_ms: 5_000,
            },
            supports_cancel: true,
            state: BackgroundTaskState::Running,
            progress_sequence: 0,
            started_at: "2026-08-26T00:00:00Z".into(),
            updated_at: "2026-08-26T00:00:00Z".into(),
            terminal_at: None,
            cancel_request_id: None,
            result_envelope_ids: Vec::new(),
        };
        record.validate().unwrap();
        let progress = CapabilityProgressEvent {
            task: task.clone(),
            sequence: 1,
            completed_units: Some(1),
            total_units: Some(2),
            message_key: Some("report.progress".into()),
        };
        record
            .apply_progress(&progress, "2026-08-26T00:00:01Z".into())
            .unwrap();
        assert_eq!(record.progress_sequence, 1);
        assert_eq!(
            record.apply_progress(&progress, "2026-08-26T00:00:02Z".into()),
            Err(DynamicRunContractError::StaleBackgroundEvent)
        );
        let completion = CapabilityCompletionEvent {
            task,
            sequence: 2,
            completion: CapabilityCompletionClass::Succeeded,
            result_envelope_ids: vec!["result-envelope-1".into()],
        };
        record
            .apply_completion(&completion, "2026-08-26T00:00:03Z".into())
            .unwrap();
        assert_eq!(record.state, BackgroundTaskState::Succeeded);
        assert_eq!(record.task.call_id, "call-1");
        assert_eq!(record.task.generation, 1);
        assert_eq!(record.result_envelope_ids, vec!["result-envelope-1"]);
    }

    #[test]
    fn background_projection_is_bounded_and_keeps_actionable_work() {
        let records = (0..100)
            .map(|index| {
                let running = index < 2;
                BackgroundTaskRecord {
                    schema_version: BACKGROUND_TASK_SCHEMA_VERSION,
                    device_id: "device".into(),
                    task: CapabilityTaskRef {
                        task_id: format!("task-{index:03}"),
                        call_id: format!("call-{index:03}"),
                        run_id: "run-1".into(),
                        provider_id: "file.workspace".into(),
                        capability_id: "file.report.create".into(),
                        input_revision: if index % 2 == 0 { 7 } else { 6 },
                        generation: 1,
                    },
                    turn_id: format!("turn-{index:03}"),
                    tool_name: "create_report".into(),
                    canonical_input_digest_sha256: "a".repeat(64),
                    effect: CapabilityEffect::WriteArtifact,
                    execution_policy: ExecutionPolicy::Adaptive {
                        foreground_budget_ms: 5_000,
                    },
                    supports_cancel: true,
                    state: if running {
                        BackgroundTaskState::Running
                    } else {
                        BackgroundTaskState::Succeeded
                    },
                    progress_sequence: u64::from(!running),
                    started_at: format!("2026-08-26T00:{:02}:00Z", index % 60),
                    updated_at: format!("2026-08-26T01:{:02}:00Z", index % 60),
                    terminal_at: (!running).then(|| format!("2026-08-26T01:{:02}:00Z", index % 60)),
                    cancel_request_id: None,
                    result_envelope_ids: Vec::new(),
                }
            })
            .collect();
        let projected = bounded_background_task_projection(records, 7);
        assert_eq!(projected.len(), MAX_BACKGROUND_TASKS_IN_PROJECTION);
        assert!(
            projected
                .iter()
                .any(|record| record.task.task_id == "task-000")
        );
        assert!(
            projected
                .iter()
                .any(|record| record.task.task_id == "task-001")
        );
    }
}
