//! Shared browser/mobile wire DTOs and pure projections for AI Agent sessions.

mod context_summary;
mod subagents;
pub use context_summary::*;
pub use subagents::*;

pub use desk_agent_protocol::ai_agent::{MainRequestReceipt, MainRequestState};
use desk_agent_protocol::communication::CommunicationDraftHandoff;
use desk_agent_protocol::computer_use::{
    ComputerActionCompleted, ComputerActionOutput, ComputerActionResultClass, TextCreateOutput,
};
use desk_agent_protocol::data_lineage::{ContentRef, DataEnvelope};
use desk_diagnose_core::chat::ChatMessage;
use desk_diagnose_core::context_attachment::{
    AttachmentStaleReason, AttachmentState, ContextAttachment, ContextAttachmentKind,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use utoipa::ToSchema;

#[cfg(test)]
const PAGE_BYTES: usize = 256 * 1024;

const EVIDENCE_SUMMARY_SCHEMA_VERSION: u16 = 1;
const MAX_EVIDENCE_NODES: usize = 128;
const MAX_EVIDENCE_RECEIPTS: usize = 32;
pub const DEFAULT_SNAPSHOT_MESSAGE_PAGE_SIZE: usize = 100;
pub const MAX_SNAPSHOT_MESSAGE_PAGE_SIZE: usize = 100;

#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AiAgentDeviceRosterBody {
    pub conversation: String,
    pub expected_revision: u64,
    pub target_refs: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct AiAgentDeviceRosterQuery {
    pub conversation: String,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AiAgentDeviceRosterDto {
    pub session_id: String,
    pub revision: u64,
    pub target_refs: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct AiAgentMainRequestQuery {
    #[serde(rename = "clientMessageId")]
    pub client_message_id: Option<String>,
    pub connection: Option<String>,
    pub conversation: Option<String>,
    pub session: Option<String>,
    pub request: Option<String>,
}

impl AiAgentMainRequestQuery {
    pub fn valid_request_selector(&self) -> bool {
        !(self.request.is_some() && self.client_message_id.is_some())
            && self
                .request
                .as_deref()
                .is_none_or(desk_diagnose_core::subagent::valid_id)
            && self
                .client_message_id
                .as_deref()
                .is_none_or(|id| !id.trim().is_empty() && id.len() <= 256)
    }

    pub fn session_selector(&self) -> Option<AiAgentSnapshotSelection<'_>> {
        use AiAgentSnapshotSelection::{DeviceIntent, PersonalIntent, Saved};
        match (
            self.session.as_deref(),
            self.conversation.as_deref(),
            self.connection.as_deref(),
        ) {
            (Some(session), None, None) if desk_diagnose_core::subagent::valid_id(session) => {
                Some(Saved { session })
            }
            (None, Some(intent), connection)
                if desk_diagnose_core::conversation_key::is_valid_client_conversation_id(
                    intent.trim(),
                ) =>
            {
                let conversation = intent.trim();
                Some(match connection {
                    Some(connection) => DeviceIntent {
                        connection,
                        conversation,
                    },
                    None => PersonalIntent { conversation },
                })
            }
            _ => None,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AiAgentMainRequestsDto {
    pub session_id: String,
    pub items: Vec<MainRequestReceipt>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AiAgentMainRequestSteerBody {
    pub session: String,
    pub request_id: String,
    pub expected: desk_agent_protocol::ai_agent::SteerTarget,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AiAgentMainRequestCancelBody {
    pub session: String,
    pub request_id: String,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AiAgentMainRequestResumeBody {
    pub session: String,
    pub expected_control_revision: u64,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AiAgentMainRequestResumeDto {
    pub control_revision: u64,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct AiAgentSessionQuery {
    pub connection: Option<String>,
    pub scheduled_task: Option<String>,
    pub scheduled_run: Option<String>,
    pub conversation: Option<String>,
    pub session: Option<String>,
    /// Exclusive message cursor. Omit for the newest page.
    pub message_before: Option<String>,
    /// Original native message anchor; mutually exclusive with message_before.
    pub message_around: Option<String>,
    pub message_limit: Option<usize>,
    /// Sections the caller already holds, as `name:digest` pairs separated by
    /// commas. Sections with the same digest are left out of the response.
    /// Ignored for paged reads.
    pub known_sections: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiAgentSnapshotSelection<'a> {
    Scheduled {
        task: &'a str,
        run: &'a str,
    },
    Saved {
        session: &'a str,
    },
    PersonalIntent {
        conversation: &'a str,
    },
    DeviceIntent {
        connection: &'a str,
        conversation: &'a str,
    },
}

impl AiAgentSessionQuery {
    /// Schedule selectors cannot be combined with connection/session selectors.
    pub fn snapshot_selection(&self) -> Result<AiAgentSnapshotSelection<'_>, &'static str> {
        use AiAgentSnapshotSelection::{DeviceIntent, PersonalIntent, Saved, Scheduled};

        match (
            self.scheduled_task.as_deref(),
            self.scheduled_run.as_deref(),
        ) {
            (Some(task), Some(run))
                if self.connection.is_none()
                    && self.conversation.is_none()
                    && self.session.is_none()
                    && !task.is_empty()
                    && task.len() <= 256
                    && !run.is_empty()
                    && run.len() <= 256 =>
            {
                Ok(Scheduled { task, run })
            }
            (None, None) => {
                if let Some(session) = self.session.as_deref().filter(|id| !id.is_empty()) {
                    return Ok(Saved { session });
                }
                let conversation = self
                    .conversation
                    .as_deref()
                    .ok_or("missing conversation intent")?;
                if let Some(connection) = self.connection.as_deref() {
                    return Ok(DeviceIntent {
                        connection,
                        conversation,
                    });
                }
                let conversation = conversation.trim();
                if !desk_diagnose_core::conversation_key::is_valid_client_conversation_id(
                    conversation,
                ) {
                    return Err("invalid personal conversation intent");
                }
                Ok(PersonalIntent { conversation })
            }
            _ => Err("invalid scheduled conversation selector"),
        }
    }
}

pub fn selected_permission_session_id(
    actor_id: &str,
    device_id: &str,
    session: Option<&str>,
    conversation: Option<&str>,
) -> Option<String> {
    use desk_diagnose_core::conversation_key::{
        AgentConversationScope, derive_agent_conversation_key, derive_conversation_key,
        is_valid_client_conversation_id,
    };
    if let Some(id) = session.filter(|id| !id.is_empty()) {
        return Some(id.to_owned());
    }
    let intent = conversation?;
    if !device_id.is_empty() {
        return Some(derive_conversation_key(
            actor_id,
            device_id,
            Some(intent),
            "",
        ));
    }
    let intent = intent.trim();
    is_valid_client_conversation_id(intent)
        .then(|| derive_agent_conversation_key(actor_id, AgentConversationScope::Personal, intent))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct AiAgentSessionListQuery {
    pub connection: Option<String>,
    pub limit: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, ToSchema)]
pub struct DeleteAiAgentSessionBody {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
    pub session: String,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct DeleteAiAgentSessionResponse {
    pub deleted: bool,
    /// Cleanup intent is durable; physical removal awaits a device acknowledgment.
    pub backup_cleanup_pending: bool,
}

#[derive(Clone, Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PermissionDecisionBody {
    /// Omit for an owner conversation without a device target.
    pub connection: Option<String>,
    pub conversation: Option<String>,
    pub session: Option<String>,
    /// Optional concurrency fence: snapshot.requestId, or the selected scheduled
    /// run ID. Distinct from the permission request ID below. A mismatch rejects
    /// the submission, including a replay, without issuing grants.
    pub expected_run_request_id: Option<String>,
    pub request_id: String,
    pub items: Vec<PermissionDecisionItemBody>,
    /// Ready terminal carrier of the approving client. Required to approve an
    /// interactive (PTY) command, which is always requested alone; rejected
    /// for any other approval. Rejecting a PTY command needs no carrier.
    #[serde(default)]
    pub carrier_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundCancelBody {
    pub connection: String,
    pub conversation: Option<String>,
    pub session: Option<String>,
    pub task_id: String,
    /// Stable client-generated id used to make a repeated submission idempotent.
    pub request_id: String,
    pub reason: String,
}

#[derive(Clone, Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityGrantRevokeBody {
    /// Omit for an owner conversation without a device target.
    pub connection: Option<String>,
    pub conversation: Option<String>,
    pub session: Option<String>,
    pub grant_id: String,
    pub reason: String,
}

#[derive(Clone, Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalDelegationOpenBody {
    pub connection: String,
    pub conversation: Option<String>,
    pub session: Option<String>,
    pub expected_input_revision: u64,
    /// Client-generated operation identity recorded with the owner's decision.
    pub owner_authorization_id: String,
}

#[derive(Clone, Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalDelegationCloseBody {
    pub connection: String,
    pub conversation: Option<String>,
    pub session: Option<String>,
    pub delegation_id: String,
    pub owner_decision_id: String,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalDelegationDto {
    pub delegation_id: String,
    pub status: String,
    pub reviews_used: u64,
    pub tokens_used: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_used_micros: Option<u64>,
    pub created_at_unix_ms: u64,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalModelReadinessDto {
    pub available: bool,
    pub reason: Option<String>,
}

impl From<&desk_diagnose_core::approval_delegation::ApprovalDelegation> for ApprovalDelegationDto {
    fn from(value: &desk_diagnose_core::approval_delegation::ApprovalDelegation) -> Self {
        Self {
            delegation_id: value.delegation_id.clone(),
            status: value.status.as_str().into(),
            reviews_used: value.usage.reviews_used,
            tokens_used: value.usage.tokens_used,
            cost_used_micros: value.usage.cost_used_micros,
            created_at_unix_ms: value.created_at_unix_ms,
        }
    }
}

/// Receipt correlation for independent automation run review, not a conversation write gate.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UnknownOutcomeDto {
    pub work_id: i64,
    pub action_request_id: String,
    pub execution_id: String,
    pub work_kind: String,
}

#[derive(Clone, Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PermissionDecisionItemBody {
    pub item_id: String,
    #[serde(flatten)]
    pub decision: PermissionItemDecisionBody,
}

#[derive(Clone, Debug, Deserialize, ToSchema)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum PermissionItemDecisionBody {
    Approve {
        #[serde(alias = "resourceScope")]
        resource_scope: Vec<String>,
        #[serde(alias = "operationScope")]
        operation_scope: Vec<String>,
        #[serde(default, alias = "exportDestinations")]
        export_destinations: Vec<desk_agent_protocol::data_lineage::DestinationIdentity>,
        #[serde(alias = "maxUses")]
        max_uses: u32,
    },
    Deny,
}

impl From<PermissionDecisionItemBody> for desk_diagnose_core::dynamic_run::PermissionDecisionItem {
    fn from(value: PermissionDecisionItemBody) -> Self {
        use desk_diagnose_core::dynamic_run::PermissionItemDecision;
        Self {
            item_id: value.item_id,
            decision: match value.decision {
                PermissionItemDecisionBody::Approve {
                    resource_scope,
                    operation_scope,
                    export_destinations,
                    max_uses,
                } => PermissionItemDecision::Approve {
                    resource_scope,
                    operation_scope,
                    export_destinations,
                    max_uses,
                },
                PermissionItemDecisionBody::Deny => PermissionItemDecision::Deny,
            },
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PermissionDecisionResponse {
    pub state: PermissionRequestStateDto,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotToolCallDto {
    pub id: String,
    pub name: String,
    pub arguments_json: String,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MessageUploadDto {
    pub attachment_id: String,
    pub kind: String,
    pub file_name: String,
    pub media_type: String,
    pub size_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
}

impl From<&desk_diagnose_core::session::OwnerUploadRef> for MessageUploadDto {
    fn from(value: &desk_diagnose_core::session::OwnerUploadRef) -> Self {
        Self {
            attachment_id: value.attachment_id.clone(),
            kind: match value.kind {
                desk_diagnose_core::conversation_attachment::ContentKind::Image => "image",
                desk_diagnose_core::conversation_attachment::ContentKind::Text => "text",
                desk_diagnose_core::conversation_attachment::ContentKind::Json => "json",
            }
            .to_owned(),
            file_name: value.file_name.clone(),
            media_type: value.media_type.clone(),
            size_bytes: value.size_bytes,
            line_count: value.line_count,
            width: value.width,
            height: value.height,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MessageDeviceUploadDto {
    pub upload_id: String,
    pub device_ref: String,
    pub file_name: String,
    pub canonical_path: String,
    pub size_bytes: u64,
}

impl From<&desk_diagnose_core::session::DeviceUploadRef> for MessageDeviceUploadDto {
    fn from(value: &desk_diagnose_core::session::DeviceUploadRef) -> Self {
        Self {
            upload_id: value.upload_id.clone(),
            device_ref: value.device_ref.clone(),
            file_name: value.file_name.clone(),
            canonical_path: value.canonical_path.clone(),
            size_bytes: value.size_bytes,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotMessageDto {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schema(required = false)]
    pub display_parts: Vec<desk_agent_protocol::display::DisplayPart>,
    /// Stable message id used to key and deduplicate rendered turns.
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    /// Wire role token. An `assistant` message is AI-generated.
    pub role: String,
    pub text: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub uploads: Vec<MessageUploadDto>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub device_uploads: Vec<MessageDeviceUploadDto>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub citations: Vec<desk_agent_protocol::ai_agent::source::AgentCitation>,
    #[schema(required = false)]
    pub citations_incomplete: bool,
    /// Reviewed readable reasoning; no signatures or opaque provider replay.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<SnapshotToolCallDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_status: Option<desk_agent_protocol::agent_event::ToolStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorization: Option<desk_agent_protocol::agent_event::ToolAuthorization>,
    /// Server-issued id that correlates a delayed background completion with
    /// the task originally returned by `exec_command`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background_task_id: Option<String>,
    /// Model-facing tool output for `message_id` when it differs from raw `text`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_output: Option<String>,
    /// Stage of `model_output` (`preview` before first normal Agent egress, `final` once frozen).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_output_stage: Option<desk_agent_protocol::agent_event::ModelOutputStage>,
    /// True when this assistant message was committed as the explicit final answer for its turn.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schema(required = false)]
    pub final_answer: bool,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotMessagePageDto {
    pub has_more: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_before_message_id: Option<String>,
    pub limit: usize,
}

pub struct SnapshotMessagePageProjection {
    pub messages: Vec<SnapshotMessageDto>,
    pub page: SnapshotMessagePageDto,
}

impl SnapshotMessagePageProjection {
    /// Keep citations and original tool groups whole. Optional neighboring
    /// groups are paged away; one indivisible group may exceed the page target.
    pub fn with_citations(
        mut self,
        mut projections: std::collections::BTreeMap<
            String,
            desk_diagnose_core::ai_agent::citation::AnswerCitations,
        >,
        page_bytes: usize,
        anchor: Option<&str>,
    ) -> Result<Self, &'static str> {
        for message in &mut self.messages {
            if message.role != "assistant" {
                continue;
            }
            let projection = projections.remove(&message.id).unwrap_or_else(|| {
                desk_diagnose_core::ai_agent::citation::for_answer(
                    &message.id,
                    &message.text,
                    &[],
                    &Default::default(),
                )
            });
            message.citations = projection.citations;
            message.citations_incomplete |= projection.incomplete;
        }
        while serde_json::to_vec(&self.messages)
            .map_err(|_| "invalid message page")?
            .len()
            > page_bytes
            && !self.messages.is_empty()
        {
            let mut first_end = 1;
            if self.messages[0].role == "assistant" && !self.messages[0].tool_calls.is_empty() {
                while first_end < self.messages.len() && self.messages[first_end].role == "tool" {
                    first_end += 1;
                }
            }
            if first_end == self.messages.len() {
                break;
            }
            if anchor.is_some_and(|id| {
                self.messages[..first_end]
                    .iter()
                    .any(|message| message.id == id)
            }) {
                self.messages.truncate(first_end);
                break;
            }
            self.messages.drain(..first_end);
            self.page.has_more = true;
        }
        self.page.next_before_message_id = self
            .page
            .has_more
            .then(|| self.messages.first().map(|message| message.id.clone()))
            .flatten();
        Ok(self)
    }
}

/// Optional device-alias and visible-name maps used to format display-only
/// tool arguments before transcript pagination byte accounting.
#[derive(Debug, Clone, Copy, Default)]
pub struct SnapshotDeviceDisplay<'a> {
    pub aliases: Option<&'a std::collections::BTreeMap<String, String>>,
    pub names: Option<&'a std::collections::BTreeMap<String, String>>,
    pub owner_uploads: Option<&'a [desk_diagnose_core::session::OwnerUploadRef]>,
    pub device_uploads: Option<&'a [desk_diagnose_core::session::DeviceUploadRef]>,
}

pub fn project_snapshot_message_page(
    messages: Vec<ChatMessage>,
    before_message_id: Option<&str>,
    requested_limit: Option<usize>,
    page_bytes: usize,
) -> Result<SnapshotMessagePageProjection, &'static str> {
    project_snapshot_message_page_with_devices(
        messages,
        before_message_id,
        requested_limit,
        page_bytes,
        SnapshotDeviceDisplay::default(),
    )
}

pub fn project_snapshot_message_page_with_devices(
    messages: Vec<ChatMessage>,
    before_message_id: Option<&str>,
    requested_limit: Option<usize>,
    page_bytes: usize,
    device_display: SnapshotDeviceDisplay<'_>,
) -> Result<SnapshotMessagePageProjection, &'static str> {
    let empty_aliases = std::collections::BTreeMap::new();
    let empty_names = std::collections::BTreeMap::new();
    let aliases = device_display.aliases.unwrap_or(&empty_aliases);
    let names = device_display.names.unwrap_or(&empty_names);
    let owner_uploads = device_display.owner_uploads.unwrap_or(&[]);
    let device_uploads = device_display.device_uploads.unwrap_or(&[]);
    let has_device_display = !aliases.is_empty() || !names.is_empty();
    let limit = requested_limit.unwrap_or(DEFAULT_SNAPSHOT_MESSAGE_PAGE_SIZE);
    if limit == 0 || limit > MAX_SNAPSHOT_MESSAGE_PAGE_SIZE {
        return Err("invalid message page limit");
    }
    let mut visible = messages
        .into_iter()
        .filter(visible_snapshot_message)
        .collect::<Vec<_>>();
    desk_diagnose_core::openui::hydrate(&mut visible);
    let end = match before_message_id {
        Some(cursor) => visible
            .iter()
            .position(|message| message.message_id == cursor)
            .ok_or("invalid message page cursor")?,
        None => visible.len(),
    };
    let groups = snapshot_message_groups(&visible);
    if end != visible.len() && !groups.iter().any(|(start, _)| *start == end) {
        return Err("message page cursor is not a group boundary");
    }
    let mut start = end;
    let mut count = 0usize;
    let mut bytes = 2usize;
    let mut selected_groups = Vec::new();
    for (group_start, group_end) in groups
        .iter()
        .copied()
        .filter(|(_, group_end)| *group_end <= end)
        .rev()
    {
        let group_count = group_end - group_start;
        let group = visible[group_start..group_end]
            .iter()
            .cloned()
            .map(|mut message| {
                if has_device_display {
                    desk_diagnose_core::device_display::apply_to_message(
                        &mut message,
                        aliases,
                        names,
                    );
                }
                let mut dto = SnapshotMessageDto::from(message);
                if !owner_uploads.is_empty() && dto.role == "user" {
                    dto.uploads = owner_uploads
                        .iter()
                        .filter(|upload| upload.message_id == dto.id)
                        .map(MessageUploadDto::from)
                        .collect();
                }
                if !device_uploads.is_empty() && dto.role == "user" {
                    dto.device_uploads = device_uploads
                        .iter()
                        .filter(|upload| upload.message_id == dto.id)
                        .map(MessageDeviceUploadDto::from)
                        .collect();
                }
                dto
            })
            .collect::<Vec<_>>();
        let group_bytes = serde_json::to_vec(&group)
            .map_err(|_| "message page projection failed")?
            .len();
        if count + group_count > limit {
            if start == end {
                return Err("one transcript message group exceeds the page count limit");
            }
            break;
        }
        if start != end && bytes.saturating_add(group_bytes) > page_bytes {
            break;
        }
        start = group_start;
        count += group_count;
        bytes = bytes.saturating_add(group_bytes);
        selected_groups.push(group);
    }
    let has_more = start > 0;
    let next_before_message_id = has_more.then(|| visible[start].message_id.clone());
    Ok(SnapshotMessagePageProjection {
        messages: selected_groups.into_iter().rev().flatten().collect(),
        page: SnapshotMessagePageDto {
            has_more,
            next_before_message_id,
            limit,
        },
    })
}

fn visible_snapshot_message(message: &ChatMessage) -> bool {
    !desk_diagnose_core::permission_resume::is_internal_resume_message(message)
}

fn snapshot_message_groups(visible: &[ChatMessage]) -> Vec<(usize, usize)> {
    let mut groups = Vec::new();
    let mut index = 0;
    while index < visible.len() {
        let start = index;
        index += 1;
        if visible[start].role == desk_diagnose_core::chat::ChatRole::Assistant
            && !visible[start].tool_calls.is_empty()
        {
            while index < visible.len()
                && visible[index].role == desk_diagnose_core::chat::ChatRole::Tool
            {
                index += 1;
            }
        }
        groups.push((start, index));
    }
    groups
}

/// Locate an original message inside a bounded owner-only history window.
/// Native tool groups stay whole; surrounding oversized groups are optional.
/// This projection grants no model read, device connection or tool invocation.
pub fn project_snapshot_message_window(
    messages: Vec<ChatMessage>,
    before_message_id: Option<&str>,
    around_message_id: Option<&str>,
    requested_limit: Option<usize>,
    page_bytes: usize,
) -> Result<SnapshotMessagePageProjection, &'static str> {
    project_snapshot_message_window_with_devices(
        messages,
        before_message_id,
        around_message_id,
        requested_limit,
        page_bytes,
        SnapshotDeviceDisplay::default(),
    )
}

pub fn project_snapshot_message_window_with_devices(
    messages: Vec<ChatMessage>,
    before_message_id: Option<&str>,
    around_message_id: Option<&str>,
    requested_limit: Option<usize>,
    page_bytes: usize,
    device_display: SnapshotDeviceDisplay<'_>,
) -> Result<SnapshotMessagePageProjection, &'static str> {
    let Some(anchor) = around_message_id else {
        return project_snapshot_message_page_with_devices(
            messages,
            before_message_id,
            requested_limit,
            page_bytes,
            device_display,
        );
    };
    let limit = requested_limit.unwrap_or(DEFAULT_SNAPSHOT_MESSAGE_PAGE_SIZE);
    if before_message_id.is_some() || limit == 0 || limit > MAX_SNAPSHOT_MESSAGE_PAGE_SIZE {
        return Err("invalid message window selector or limit");
    }
    desk_agent_protocol::ai_agent::source::validate_source_id(anchor)?;
    let mut visible = messages
        .into_iter()
        .filter(visible_snapshot_message)
        .collect::<Vec<_>>();
    desk_diagnose_core::openui::hydrate(&mut visible);
    let mut found = visible
        .iter()
        .enumerate()
        .filter(|(_, message)| message.message_id == anchor);
    let target = found
        .next()
        .ok_or("message window anchor is unavailable")?
        .0;
    if found.next().is_some() {
        return Err("duplicate message window anchor");
    }
    let groups = snapshot_message_groups(&visible);
    let group = groups
        .iter()
        .position(|(start, end)| *start <= target && target < *end)
        .unwrap();
    let (mut left, end) = groups[group];
    let mut count = end - left;
    if count > limit {
        return Err("message window anchor group exceeds its limit");
    }
    for (start, end) in groups[..group].iter().copied().rev() {
        if count + end - start > limit {
            break;
        }
        left = start;
        count += end - start;
    }
    let mut page = project_snapshot_message_page_with_devices(
        visible[left..end].to_vec(),
        None,
        Some(limit),
        page_bytes,
        device_display,
    )?;
    let mut following = 0;
    for (start, end) in groups[group + 1..].iter().copied() {
        if following + end - start > limit / 2 {
            break;
        }
        let Ok(next) = project_snapshot_message_page_with_devices(
            visible[left..end].to_vec(),
            None,
            Some(limit),
            page_bytes,
            device_display,
        ) else {
            break;
        };
        if !next.messages.iter().any(|message| message.id == anchor) {
            break;
        }
        page = next;
        following += end - start;
    }
    page.page.has_more |= left > 0;
    page.page.next_before_message_id = page.page.has_more.then(|| page.messages[0].id.clone());
    Ok(page)
}

impl From<ChatMessage> for SnapshotMessageDto {
    fn from(mut message: ChatMessage) -> Self {
        let display_parts =
            desk_diagnose_core::openui::Document::project(&message, &Default::default());
        if !display_parts.is_empty() {
            message.text = desk_diagnose_core::openui::Document::readable(&display_parts);
        }
        Self {
            display_parts,
            id: message.message_id,
            turn_id: message.turn_id,
            role: message.role.as_str().to_string(),
            reasoning: if message.role == desk_diagnose_core::chat::ChatRole::Assistant {
                message.reasoning
            } else {
                None
            },
            text: message.text,
            uploads: Vec::new(),
            device_uploads: Vec::new(),
            citations: Vec::new(),
            citations_incomplete: false,
            tool_calls: message
                .tool_calls
                .into_iter()
                .map(|call| SnapshotToolCallDto {
                    id: call.id,
                    name: call.name,
                    arguments_json: call.arguments_json,
                })
                .collect(),
            tool_call_id: message.tool_call_id,
            tool_ok: message.tool_ok,
            tool_status: message.tool_status,
            authorization: message.authorization,
            background_task_id: message.background_task_id,
            model_output: message
                .sent_model_output
                .as_ref()
                .and_then(desk_diagnose_core::chat::SentModelOutput::projected_text)
                .map(str::to_owned),
            model_output_stage: message
                .sent_model_output
                .as_ref()
                .map(desk_diagnose_core::chat::SentModelOutput::stage),
            final_answer: message.final_answer,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContextNoticeKindDto {
    Refreshed,
    Restricted,
    Compacted,
    AutomationLimit,
    ResumeStopped,
}

impl From<desk_diagnose_core::model_context::ContextNoticeKind> for ContextNoticeKindDto {
    fn from(kind: desk_diagnose_core::model_context::ContextNoticeKind) -> Self {
        match kind {
            desk_diagnose_core::model_context::ContextNoticeKind::Refreshed => Self::Refreshed,
            desk_diagnose_core::model_context::ContextNoticeKind::Restricted => Self::Restricted,
            desk_diagnose_core::model_context::ContextNoticeKind::Compacted => Self::Compacted,
            desk_diagnose_core::model_context::ContextNoticeKind::AutomationLimit => {
                Self::AutomationLimit
            }
            desk_diagnose_core::model_context::ContextNoticeKind::ResumeStopped => {
                Self::ResumeStopped
            }
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContextNoticeDto {
    pub created_at: Option<String>,
    pub after_message_id: Option<String>,
    pub id: String,
    pub turn_id: String,
    pub kind: ContextNoticeKindDto,
    pub checkpoint_generation: Option<u32>,
    pub covered_message_count: Option<u32>,
}

impl From<desk_diagnose_core::model_context::ContextNotice> for ContextNoticeDto {
    fn from(notice: desk_diagnose_core::model_context::ContextNotice) -> Self {
        Self {
            created_at: notice.created_at,
            after_message_id: notice.after_message_id,
            id: notice.id,
            turn_id: notice.turn_id,
            kind: notice.kind.into(),
            checkpoint_generation: notice.checkpoint_generation,
            covered_message_count: notice.covered_message_count,
        }
    }
}

/// Browser-safe attachment metadata. Opaque tokens, envelope digests and model
/// destination identities remain server-side; the selector only needs enough
/// information to show provenance, expiry and whether a refresh is required.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContextAttachmentDto {
    pub id: String,
    pub device_ref: Option<String>,
    pub kind: String,
    pub provider_id: String,
    pub capability_id: String,
    pub display_summary: String,
    pub created_at_unix_ms: u64,
    pub expires_at_unix_ms: u64,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale_reason: Option<String>,
}

impl From<ContextAttachment> for ContextAttachmentDto {
    fn from(attachment: ContextAttachment) -> Self {
        let now_unix_ms = u64::try_from(jiff::Timestamp::now().as_millisecond()).unwrap_or(0);
        Self::from_at(attachment, now_unix_ms)
    }
}

impl ContextAttachmentDto {
    pub fn from_at(attachment: ContextAttachment, now_unix_ms: u64) -> Self {
        let effective_state = if matches!(&attachment.state, AttachmentState::Active)
            && attachment.expires_at_unix_ms <= now_unix_ms
        {
            AttachmentState::Stale {
                reason: AttachmentStaleReason::Expired,
            }
        } else {
            attachment.state.clone()
        };
        let (state, stale_reason) = match effective_state {
            AttachmentState::Active => ("active".to_string(), None),
            AttachmentState::Stale { reason } => (
                "stale".to_string(),
                Some(stale_reason_name(reason).to_string()),
            ),
        };
        Self {
            id: attachment.attachment_id,
            device_ref: Some(attachment.device_id),
            kind: attachment_kind_name(attachment.kind).to_string(),
            provider_id: attachment.object_ref.source_provider_id,
            capability_id: attachment.object_ref.source_capability_id,
            display_summary: attachment.display_summary,
            created_at_unix_ms: attachment.created_at_unix_ms,
            expires_at_unix_ms: attachment.expires_at_unix_ms,
            state,
            stale_reason,
        }
    }
}

fn attachment_kind_name(kind: ContextAttachmentKind) -> &'static str {
    match kind {
        ContextAttachmentKind::Device => "device",
        ContextAttachmentKind::InteractiveSession => "interactive_session",
        ContextAttachmentKind::ActiveApplication => "active_application",
        ContextAttachmentKind::UiSelection => "ui_selection",
        ContextAttachmentKind::WindowSelection => "window_selection",
        ContextAttachmentKind::OfficeDocument => "office_document",
        ContextAttachmentKind::Worksheet => "worksheet",
        ContextAttachmentKind::Range => "range",
        ContextAttachmentKind::TerminalSessionRef => "terminal_session_ref",
        ContextAttachmentKind::CurrentScreen => "current_screen",
        ContextAttachmentKind::ExternalSourceSet => "external_source_set",
    }
}

fn stale_reason_name(reason: AttachmentStaleReason) -> &'static str {
    match reason {
        AttachmentStaleReason::Expired => "expired",
        AttachmentStaleReason::Detached => "detached",
        AttachmentStaleReason::WorkerRespawned => "worker_respawned",
        AttachmentStaleReason::SessionChanged => "session_changed",
        AttachmentStaleReason::DocumentChanged => "document_changed",
        AttachmentStaleReason::ObjectChanged => "object_changed",
        AttachmentStaleReason::CapabilityUnavailable => "capability_unavailable",
        AttachmentStaleReason::PolicyNarrowed => "policy_narrowed",
    }
}

/// The request the conversation's last turn paused on. The AI reviewer or the
/// owner decides it, and the server then continues the requirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DecisionPauseDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_question: Option<desk_agent_protocol::ai_agent::owner_question::OwnerQuestionView>,
    pub kind: DecisionPauseKindDto,
    pub request_id: String,
    pub tool_call_id: String,
    /// Whether the owner must decide it now rather than wait for the AI reviewer.
    pub awaiting_owner: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DecisionPauseKindDto {
    OwnerQuestion,
    Schedule,
    Skill,
    Directory,
}

impl DecisionPauseDto {
    pub fn new(
        pause: &desk_diagnose_core::proposal_review::DecisionPause,
        awaiting_owner: bool,
    ) -> Self {
        use desk_diagnose_core::proposal_review::DecisionKind;
        Self {
            owner_question: None,
            kind: match pause.kind {
                DecisionKind::Schedule => DecisionPauseKindDto::Schedule,
                DecisionKind::Skill => DecisionPauseKindDto::Skill,
                DecisionKind::Directory => DecisionPauseKindDto::Directory,
                DecisionKind::OwnerQuestion => DecisionPauseKindDto::OwnerQuestion,
            },
            request_id: pause.id.clone(),
            tool_call_id: pause.call_id.clone(),
            awaiting_owner,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AiAgentSessionSnapshotDto {
    pub interactive_message_id: Option<String>,
    pub steer_target: Option<desk_agent_protocol::ai_agent::SteerTarget>,
    pub steering_members: Vec<desk_agent_protocol::ai_agent::SteerMember>,
    /// None until the first owner input freezes this conversation's mode.
    #[schema(required = false)]
    pub temporary_conversation: Option<bool>,
    pub control_revision: u64,
    pub main_stopped: bool,
    pub subagents: desk_agent_protocol::ai_agent::subagent::AiAgentDelegationSnapshot,
    /// Original permission request reasons, keyed by the server-bound work ID.
    pub action_permission_reasons: std::collections::BTreeMap<String, String>,
    /// Maps `devN` prompt aliases to the session's device references.
    pub device_aliases: std::collections::BTreeMap<String, String>,
    pub file_scope: FileScopeDto,
    /// Persisted owner-visible failure for the current terminal turn.
    pub terminal_error: Option<desk_agent_protocol::AgentError>,
    /// Server-owned durable goal status; independent of the current turn.
    pub goal: Option<AiAgentGoalDto>,
    /// An AI proposal remains inert until the owner decides this exact request.
    pub pending_goal_open_request: Option<AiAgentGoalOpenRequestDto>,
    /// AI-proposed personal skills of this conversation, newest first. A
    /// pending one changes nothing until the AI reviewer or the owner decides.
    #[serde(default)]
    /// Left out when listed in `omitted_sections`.
    #[schema(required = false)]
    pub skill_proposals: Vec<desk_agent_protocol::ai_agent::skill::SkillProposalView>,
    /// The proposal or directory request the last turn paused on, if any.
    #[schema(required = false)]
    pub decision_pause: Option<DecisionPauseDto>,
    /// Current/latest owner delegation; it does not grant any tool authority.
    pub approval_delegation: Option<ApprovalDelegationDto>,
    pub approval_model_readiness: ApprovalModelReadinessDto,

    pub context_usage: Option<ContextUsageDto>,
    /// Opaque recovery selector; ownership is rechecked on every read or stop.
    pub session_id: String,
    /// Monotonic generation incremented when a deleted session may be recreated
    /// under the same conversation identifier.
    pub session_generation: i64,
    /// Monotonic session-store snapshot version used for out-of-order reconciliation.
    pub seq: i64,
    /// Whether the persisted turn is still running or awaiting approval.
    pub active: bool,
    /// AI Agent request currently represented by the persisted turn.
    pub request_id: Option<String>,
    /// Running background command generation that may be cancelled.
    pub active_execution_generation: Option<String>,
    /// Inconclusive receipt identity for independent automation history.
    pub unresolved_outcome: Option<UnknownOutcomeDto>,
    /// Latest durably accepted user input and the model-processing watermark.
    pub latest_input_seq: u64,
    pub input_revision: u64,
    pub handled_input_seq: u64,
    /// Pending main requests have their own receipt even before native activation.
    pub main_requests: Vec<MainRequestReceipt>,
    /// AI-maintained UX projection; never an authorization or execution fact.
    pub task_status_projection: Option<TaskStatusProjectionDto>,
    /// Model-proposed, server-normalized requests. Pending is approvable;
    /// NeedsRevalidation is display-only until the model replaces/reissues it.
    /// Left out when listed in `omitted_sections`.
    #[schema(required = false)]
    pub permission_requests: Vec<PermissionRequestDto>,
    /// Durable Provider executions that outlived their foreground wait.
    pub background_tasks: Vec<BackgroundTaskDto>,
    /// Persisted command executions, including terminal results after reconnect.
    /// Left out when listed in `omitted_sections`.
    #[schema(required = false)]
    pub command_tasks: Vec<CommandTaskDto>,
    /// Server-issued authority metadata. It never proves a call was dispatched.
    /// Left out when listed in `omitted_sections`.
    #[schema(required = false)]
    pub capability_grants: Vec<CapabilityGrantDto>,
    /// Sizes of the bounded metadata-only lineage graph.
    pub evidence_counts: EvidenceCountsDto,
    /// Digest of every section, for the caller's next `known_sections`.
    #[serde(default)]
    pub section_digests: BTreeMap<String, String>,
    /// Sections left out because the caller already holds them.
    #[serde(default)]
    pub omitted_sections: Vec<String>,
    /// Recent screen observations, bound to epoch/turn/tool/frame. Durable
    /// snapshots contain no pixel bytes; live previews arrive on AgentEvent.
    pub visual_evidence: Vec<desk_agent_protocol::visual_evidence::VisualEvidenceFrame>,
    /// The persisted conversation, oldest first.
    /// Left out when listed in `omitted_sections`.
    #[schema(required = false)]
    pub messages: Vec<SnapshotMessageDto>,
    /// Cursor metadata for the bounded `messages` page.
    /// Left out when listed in `omitted_sections`.
    #[schema(required = false)]
    pub message_page: SnapshotMessagePageDto,
    /// Durable transcript metadata for context-window changes. No omitted text is exposed.
    pub context_notices: Vec<ContextNoticeDto>,
    /// Durable selection metadata only; no UI tree, cells, files or screenshots.
    pub context_attachments: Vec<ContextAttachmentDto>,
    /// Whether this conversation still has assistant content awaiting safety review.
    #[serde(default)]
    pub pending_safety_review: bool,
    /// Identifiers of messages awaiting safety review; never contains message text.
    #[serde(default)]
    pub pending_safety_message_ids: Vec<String>,
    /// Monotonic revision bumped whenever safety review retracts persisted content.
    #[serde(default)]
    pub safety_retraction_revision: u64,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AiAgentGoalDto {
    pub goal_id: String,
    pub previous_completed_goal_id: Option<String>,
    pub previous_completion_summary: Option<String>,
    pub goal_revision: u64,
    pub goal_text: String,
    pub device_id: String,
    pub state: String,
    pub state_version: u64,
    pub status_reason: Option<String>,
    pub pause_reason: Option<String>,
    pub slice_seq: u32,
    pub used_slices: u32,
    #[schema(required = true)]
    pub limit_slices: Option<u32>,
    pub used_model_tokens: u64,
    #[schema(required = true)]
    pub limit_model_tokens: Option<u64>,
    pub used_model_calls: u32,
    pub used_tool_calls: u32,
    pub used_active_time_ms: u64,
    pub limits: AiAgentGoalLimitsDto,
    pub created_at_unix_ms: u64,
    #[schema(required = true)]
    pub deadline_unix_ms: Option<u64>,
    pub next_attempt_unix_ms: Option<u64>,
    pub updated_at_unix_ms: u64,
    pub checkpoint_summary: Option<String>,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AiAgentGoalOpenRequestDto {
    pub request_id: String,
    pub goal_text: String,
    pub previous_completed_goal_id: Option<String>,
    pub target_goal_id: Option<String>,
    pub target_goal_revision: Option<u64>,
    pub device_id: String,
    pub input_revision: u64,
    pub limits: AiAgentGoalLimitsDto,
    pub expires_at_unix_ms: u64,
}

impl From<&desk_diagnose_core::goal::GoalOpenRequest> for AiAgentGoalOpenRequestDto {
    fn from(request: &desk_diagnose_core::goal::GoalOpenRequest) -> Self {
        Self {
            request_id: request.request_id.clone(),
            goal_text: request.goal_text.clone(),
            previous_completed_goal_id: request.previous_completed_goal_id.clone(),
            target_goal_id: request.target_goal_id.clone(),
            target_goal_revision: request.target_goal_revision,
            device_id: request.execution_target.device_id.clone(),
            input_revision: request.input_revision,
            limits: request.limits.into(),
            expires_at_unix_ms: request.expires_at_unix_ms,
        }
    }
}

#[derive(Clone, Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AiAgentGoalOpenDecisionBody {
    pub connection: String,
    pub conversation: Option<String>,
    pub session: Option<String>,
    pub request_id: String,
    pub approve: bool,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AiAgentGoalOpenDecisionDto {
    pub request_id: String,
    pub state: String,
    pub goal: Option<AiAgentGoalDto>,
}

impl AiAgentGoalOpenDecisionDto {
    pub fn from_result(
        request: &desk_diagnose_core::goal::GoalOpenRequest,
        goal: Option<&desk_diagnose_core::goal::GoalRun>,
    ) -> Self {
        Self {
            request_id: request.request_id.clone(),
            state: request.state.as_str().to_owned(),
            goal: goal.map(AiAgentGoalDto::from),
        }
    }
}

#[derive(Clone, Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AiAgentGoalControlBody {
    pub connection: String,
    pub conversation: Option<String>,
    pub session: Option<String>,
    pub goal_id: String,
    pub expected_state_version: u64,
    pub action: AiAgentGoalOwnerAction,
}

#[derive(Clone, Copy, Debug, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AiAgentGoalOwnerAction {
    Pause,
    Resume,
    RetryStalled,
    Cancel,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AiAgentGoalLimitsDto {
    #[schema(required = true)]
    pub active_time_ms: Option<u64>,
    #[schema(required = true)]
    pub model_tokens: Option<u64>,
    #[schema(required = true)]
    pub model_calls: Option<u32>,
    #[schema(required = true)]
    pub tool_calls: Option<u32>,
    #[schema(required = true)]
    pub slices: Option<u32>,
    #[schema(required = true)]
    pub stalled_slices: Option<u32>,
}

impl From<desk_diagnose_core::goal::GoalLimits> for AiAgentGoalLimitsDto {
    fn from(value: desk_diagnose_core::goal::GoalLimits) -> Self {
        Self {
            active_time_ms: (value.active_time_ms != u64::MAX).then_some(value.active_time_ms),
            model_tokens: (value.model_tokens != u64::MAX).then_some(value.model_tokens),
            model_calls: (value.model_calls != u32::MAX).then_some(value.model_calls),
            tool_calls: (value.tool_calls != u32::MAX).then_some(value.tool_calls),
            slices: (value.slices != u32::MAX).then_some(value.slices),
            stalled_slices: (value.stalled_slices != u32::MAX).then_some(value.stalled_slices),
        }
    }
}

impl AiAgentGoalControlBody {
    pub fn owner_action(&self) -> desk_diagnose_core::goal::GoalOwnerAction {
        use desk_diagnose_core::goal::GoalOwnerAction;
        match self.action {
            AiAgentGoalOwnerAction::Pause => GoalOwnerAction::Pause,
            AiAgentGoalOwnerAction::Resume => GoalOwnerAction::Resume,
            AiAgentGoalOwnerAction::RetryStalled => GoalOwnerAction::RetryStalled,
            AiAgentGoalOwnerAction::Cancel => GoalOwnerAction::Cancel,
        }
    }
}

impl From<&desk_diagnose_core::goal::GoalRun> for AiAgentGoalDto {
    fn from(goal: &desk_diagnose_core::goal::GoalRun) -> Self {
        Self {
            goal_id: goal.goal_id.clone(),
            previous_completed_goal_id: goal
                .previous_completion
                .as_ref()
                .map(|previous| previous.goal_id.clone()),
            previous_completion_summary: goal
                .previous_completion
                .as_ref()
                .map(|previous| previous.summary.clone()),
            goal_revision: goal.goal_revision,
            goal_text: goal.goal_text.clone(),
            device_id: goal.execution_target.device_id.clone(),
            state: goal.status_code().into(),
            state_version: goal.state_version,
            status_reason: goal.status_reason.clone(),
            pause_reason: match goal.state {
                desk_diagnose_core::goal::GoalState::Paused(reason) => Some(reason.as_str().into()),
                _ => None,
            },
            slice_seq: goal.slice_seq,
            used_slices: goal.used.slices,
            limit_slices: (goal.limits.slices != u32::MAX).then_some(goal.limits.slices),
            used_model_tokens: goal.used.total_tokens().unwrap_or(u64::MAX),
            limit_model_tokens: (goal.limits.model_tokens != u64::MAX)
                .then_some(goal.limits.model_tokens),
            used_model_calls: goal.used.model_calls,
            used_tool_calls: goal.used.tool_calls,
            used_active_time_ms: goal.used.active_time_ms,
            limits: goal.limits.into(),
            created_at_unix_ms: goal.created_at_unix_ms,
            deadline_unix_ms: (goal.deadline_unix_ms != i64::MAX as u64)
                .then_some(goal.deadline_unix_ms),
            next_attempt_unix_ms: goal.next_attempt_unix_ms,
            updated_at_unix_ms: goal.updated_at_unix_ms,
            checkpoint_summary: goal
                .checkpoint
                .as_ref()
                .map(|checkpoint| checkpoint.summary.clone()),
        }
    }
}

#[derive(Debug, Default, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct FileScopeDto {
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub input_reports: Vec<desk_agent_protocol::exec::InputFileReport>,
    pub revision: u64,
    pub directories: Vec<DirectoryConsentDto>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DirectoryConsentDto {
    pub request_id: String,
    pub device_ref: Option<String>,
    pub canonical_path: String,
    pub purpose: String,
    pub state: String,
    pub source: String,
    pub reference_expires_at: String,
    pub decision_actor: Option<String>,
    pub decision_reason: Option<String>,
    pub review_id: Option<String>,
}

impl FileScopeDto {
    pub fn with_input_reports(
        mut self,
        reports: Vec<desk_agent_protocol::exec::InputFileReport>,
    ) -> Self {
        self.input_reports = reports;
        self
    }
    pub fn with_device_refs(
        scope: &desk_diagnose_core::file_scope::SessionFileScope,
        device_ref: impl Fn(&str) -> Option<String>,
    ) -> Self {
        use desk_diagnose_core::file_scope::{DirectoryConsentSource, DirectoryConsentState};
        Self {
            input_reports:vec![],
            revision: scope.revision(),
            directories: scope
                .records()
                .iter()
                .map(|record| DirectoryConsentDto {
                    request_id: record.proposal.request_id.clone(),
                    device_ref: device_ref(&record.device_id),
                    canonical_path: record.proposal.canonical_path.clone(),
                    purpose: record.proposal.purpose.clone(),
                    state: match record.state {
                        DirectoryConsentState::Pending => "pending",
                        DirectoryConsentState::Approved => "approved",
                        DirectoryConsentState::Rejected => "rejected",
                        DirectoryConsentState::Revoked => "revoked",
                    }
                    .into(),
                    source: match record.proposal.source {
                        DirectoryConsentSource::ModelProposal => "model_proposal",
                        DirectoryConsentSource::OwnerSelection => "owner_selection",
                    }
                    .into(),
                    reference_expires_at: String::new(),
                    decision_actor: record.decision.as_ref().map(|decision| match decision.source {
                        desk_diagnose_core::dynamic_run::PermissionDecisionSource::UserDecision => "owner",
                        desk_diagnose_core::dynamic_run::PermissionDecisionSource::AutomaticReview { .. } => "ai_approval",
                        desk_diagnose_core::dynamic_run::PermissionDecisionSource::SystemDecision { .. } | desk_diagnose_core::dynamic_run::PermissionDecisionSource::OwnerNoReview { .. } => "system",
                    }.into()),
                    decision_reason: record.decision.as_ref().map(|decision| decision.reason.clone()),
                    review_id: record.decision.as_ref().and_then(|decision| decision.candidate_id.clone()),
                })
                .collect(),
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelContextObservationDto {
    pub observed_at_unix_ms: i64,
    pub input_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub cleared_thinking_turns: Option<u64>,
    pub cleared_input_tokens: Option<u64>,
    pub request_bytes: Option<u64>,
    pub stale: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContextUsageSourceDto {
    ProviderAnchored,
    Estimated,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsageDto {
    pub used_tokens: u64,
    pub max_context_tokens: u64,
    pub trigger_limit_tokens: u64,
    pub trigger_percent: u8,
    pub history_used_tokens: u64,
    pub history_limit_tokens: u64,
    pub calibration_permille: u32,
    pub usage_source: ContextUsageSourceDto,
    pub history_is_estimated: Option<bool>,
    pub prepared_request_bytes: Option<u64>,
    pub latest_model_call: Option<ModelContextObservationDto>,
    pub breakdown: ContextUsageBreakdownDto,
    pub request_budget: Option<ContextRequestBudgetDto>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContextRequestBudgetDto {
    pub system_prompt_tokens: u64,
    pub tool_definitions_tokens: u64,
    pub other_overhead_tokens: u64,
    /// Skill catalogue, instructions and files; not part of the other parts.
    pub skill_tokens: u64,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsageBreakdownDto {
    pub messages_tokens: u64,
    pub tools_tokens: u64,
    pub replay_tokens: u64,
    pub projected_tokens: u64,
    pub calibration_delta_tokens: Option<i64>,
}

impl From<desk_diagnose_core::context_usage::ContextUsage> for ContextUsageDto {
    fn from(value: desk_diagnose_core::context_usage::ContextUsage) -> Self {
        Self {
            used_tokens: value.used_tokens as u64,
            max_context_tokens: value.max_context_tokens as u64,
            trigger_limit_tokens: value.trigger_limit_tokens as u64,
            trigger_percent: value.trigger_percent,
            history_used_tokens: value.history_used_tokens as u64,
            history_limit_tokens: value.history_limit_tokens as u64,
            calibration_permille: value.calibration_permille,
            usage_source: match value.usage_source {
                desk_diagnose_core::token_estimate::ContextUsageSource::ProviderAnchored => {
                    ContextUsageSourceDto::ProviderAnchored
                }
                desk_diagnose_core::token_estimate::ContextUsageSource::Estimated => {
                    ContextUsageSourceDto::Estimated
                }
            },
            history_is_estimated: Some(value.history_is_estimated),
            prepared_request_bytes: value.prepared_request_bytes.map(|bytes| bytes as u64),
            latest_model_call: value
                .latest_model_call
                .map(|call| ModelContextObservationDto {
                    observed_at_unix_ms: call.observed_at_unix_ms,
                    input_tokens: call.input_tokens,
                    reasoning_tokens: call.reasoning_tokens,
                    cleared_thinking_turns: call.cleared_thinking_turns,
                    cleared_input_tokens: call.cleared_input_tokens,
                    request_bytes: call.request_bytes,
                    stale: call.stale,
                }),
            breakdown: ContextUsageBreakdownDto {
                messages_tokens: value.breakdown.messages_tokens as u64,
                tools_tokens: value.breakdown.tools_tokens as u64,
                replay_tokens: value.breakdown.replay_tokens as u64,
                projected_tokens: value.breakdown.projected_tokens as u64,
                calibration_delta_tokens: Some(value.breakdown.calibration_delta_tokens),
            },
            request_budget: value.request_budget.map(|budget| ContextRequestBudgetDto {
                system_prompt_tokens: budget.system_prompt_tokens as u64,
                tool_definitions_tokens: budget.tool_definitions_tokens as u64,
                other_overhead_tokens: budget.other_overhead_tokens as u64,
                skill_tokens: budget.skill_tokens as u64,
            }),
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceSummaryDto {
    pub schema_version: u16,
    pub nodes: Vec<EvidenceNodeDto>,
    pub artifacts: Vec<EvidenceArtifactDto>,
    pub handoff_receipts: Vec<EvidenceHandoffReceiptDto>,
    pub missing_source_envelope_ids: Vec<String>,
    pub truncated: bool,
    pub graph_complete: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceCountsDto {
    pub nodes: usize,
    pub artifacts: usize,
}

/// Counts of the lineage graph, with the graph's own bounds and rules.
pub fn evidence_counts(
    messages: &[ChatMessage],
    attachments: &[ContextAttachment],
) -> EvidenceCountsDto {
    let summary = build_evidence_summary(messages, attachments);
    EvidenceCountsDto {
        nodes: summary.nodes.len(),
        artifacts: summary.artifacts.len(),
    }
}

/// Counts of the lineage graph including cumulative archived-chunk totals.
pub fn evidence_counts_with_archive(
    messages: &[ChatMessage],
    attachments: &[ContextAttachment],
    archived: desk_diagnose_core::session::ArchivedEvidenceSummary,
) -> EvidenceCountsDto {
    let summary = build_evidence_summary(messages, attachments);
    EvidenceCountsDto {
        nodes: summary.nodes.len().saturating_add(archived.nodes as usize),
        artifacts: summary
            .artifacts
            .len()
            .saturating_add(archived.artifacts as usize),
    }
}

/// Snapshot sections and the JSON fields each one covers.
const SNAPSHOT_SECTIONS: [(&str, &[&str]); 5] = [
    ("messages", &["messages", "messagePage"]),
    ("commandTasks", &["commandTasks"]),
    ("permissionRequests", &["permissionRequests"]),
    ("capabilityGrants", &["capabilityGrants"]),
    ("skillProposals", &["skillProposals"]),
];

struct DigestWriter<'a>(&'a mut Sha256);

impl std::io::Write for DigestWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Serialize a complete snapshot, leaving out each section whose digest the
/// caller already holds. Every section's digest is included either way.
pub fn sectioned_snapshot(
    snapshot: &AiAgentSessionSnapshotDto,
    known_sections: Option<&str>,
) -> Result<serde_json::Value, serde_json::Error> {
    static NULL_VALUE: serde_json::Value = serde_json::Value::Null;
    let known: BTreeMap<&str, &str> = known_sections
        .unwrap_or_default()
        .split(',')
        .filter_map(|pair| pair.split_once(':'))
        .collect();
    let mut value = serde_json::to_value(snapshot)?;
    let Some(object) = value.as_object_mut() else {
        return Ok(value);
    };
    let mut digests = serde_json::Map::new();
    let mut omitted = Vec::new();
    for (name, fields) in SNAPSHOT_SECTIONS {
        let mut hasher = Sha256::new();
        {
            let section: BTreeMap<&str, &serde_json::Value> = fields
                .iter()
                .map(|field| (*field, object.get(*field).unwrap_or(&NULL_VALUE)))
                .collect();
            serde_json::to_writer(DigestWriter(&mut hasher), &section)?;
        }
        let digest = format!("{:x}", hasher.finalize());
        if known.get(name) == Some(&digest.as_str()) {
            for field in fields {
                object.remove(*field);
            }
            omitted.push(serde_json::Value::from(name));
        }
        digests.insert(name.to_owned(), serde_json::Value::from(digest));
    }
    object.insert("sectionDigests".to_owned(), digests.into());
    object.insert("omittedSections".to_owned(), omitted.into());
    Ok(value)
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceNodeDto {
    pub envelope_id: String,
    pub content_kind: String,
    pub content_sha256: Option<String>,
    pub size_bytes: u64,
    pub media_type: Option<String>,
    pub sensitivity: String,
    pub source_provider_id: String,
    pub source_tool_name: String,
    pub source_object_id: Option<String>,
    pub source_envelope_ids: Vec<String>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceArtifactDto {
    pub source_envelope_id: String,
    pub artifact_id: String,
    pub file_name: String,
    pub media_type: String,
    pub size_bytes: u64,
    pub digest_sha256: String,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceHandoffReceiptDto {
    pub source_envelope_id: String,
    pub handoff_id: String,
    pub run_id: String,
    pub surface_kind: String,
    pub prepared_payload_sha256: String,
    pub readback_payload_sha256: Option<String>,
    pub verification: String,
    pub send_authority: String,
    pub handed_off_at_unix_ms: u64,
}

fn enum_wire_name<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".into())
}

fn evidence_node(envelope: &DataEnvelope) -> EvidenceNodeDto {
    let (content_kind, content_sha256, size_bytes, media_type) = match &envelope.content {
        ContentRef::ImmutableBlob {
            sha256,
            size_bytes,
            media_type,
            ..
        } => (
            "immutable_blob",
            Some(sha256.clone()),
            *size_bytes,
            Some(media_type.clone()),
        ),
        ContentRef::Artifact {
            sha256,
            size_bytes,
            media_type,
            ..
        } => (
            "artifact",
            Some(sha256.clone()),
            *size_bytes,
            Some(media_type.clone()),
        ),
        ContentRef::Message {
            size_bytes,
            media_type,
            ..
        } => ("message", None, *size_bytes, Some(media_type.clone())),
        ContentRef::Projection {
            size_bytes,
            media_type,
            ..
        } => ("projection", None, *size_bytes, Some(media_type.clone())),
        ContentRef::EphemeralObservation { size_bytes, .. } => {
            ("ephemeral_observation", None, *size_bytes, None)
        }
    };
    EvidenceNodeDto {
        envelope_id: envelope.envelope_id.clone(),
        content_kind: content_kind.into(),
        content_sha256,
        size_bytes,
        media_type,
        sensitivity: enum_wire_name(&envelope.sensitivity),
        source_provider_id: envelope.provenance.source_provider_id.clone(),
        source_tool_name: envelope.provenance.source_tool_name.clone(),
        source_object_id: envelope.provenance.source_object_id.clone(),
        source_envelope_ids: envelope.provenance.source_envelope_ids.clone(),
    }
}

pub fn build_evidence_summary(
    messages: &[ChatMessage],
    attachments: &[ContextAttachment],
) -> EvidenceSummaryDto {
    let mut envelopes = BTreeMap::<String, &DataEnvelope>::new();
    for attachment in attachments {
        envelopes
            .entry(attachment.envelope.envelope_id.clone())
            .or_insert(&attachment.envelope);
    }
    for message in messages {
        if let Some(envelope) = message.data_envelope.as_ref() {
            envelopes
                .entry(envelope.envelope_id.clone())
                .or_insert(envelope);
        }
    }
    let all_ids = envelopes.keys().cloned().collect::<BTreeSet<_>>();
    let mut missing = BTreeSet::new();
    for envelope in envelopes.values() {
        for source in &envelope.provenance.source_envelope_ids {
            if !all_ids.contains(source) {
                missing.insert(source.clone());
            }
        }
    }
    let truncated = envelopes.len() > MAX_EVIDENCE_NODES;
    let nodes = envelopes
        .values()
        .take(MAX_EVIDENCE_NODES)
        .map(|envelope| evidence_node(envelope))
        .collect();

    let mut artifacts = Vec::new();
    let mut handoff_receipts = Vec::new();
    for message in messages {
        let Some(source_envelope_id) = message
            .data_envelope
            .as_ref()
            .map(|envelope| envelope.envelope_id.clone())
        else {
            continue;
        };
        let completion = serde_json::from_str::<ComputerActionCompleted>(&message.text).ok();
        match completion.map(|completion| (completion.result, completion.output)) {
            Some((
                ComputerActionResultClass::Verified,
                Some(
                    ComputerActionOutput::FileArtifact(artifact)
                    | ComputerActionOutput::TextCreate(TextCreateOutput {
                        artifact: Some(artifact),
                        ..
                    }),
                ),
            )) if artifact.validate().is_ok() && artifacts.len() < MAX_EVIDENCE_RECEIPTS => {
                artifacts.push(EvidenceArtifactDto {
                    source_envelope_id: source_envelope_id.clone(),
                    artifact_id: artifact.file.token,
                    file_name: artifact.file_name,
                    media_type: artifact.media_type,
                    size_bytes: artifact.size_bytes,
                    digest_sha256: artifact.digest_sha256,
                });
            }
            Some((_, Some(ComputerActionOutput::CommunicationHandoff(handoff))))
                if handoff.validate().is_ok() && handoff_receipts.len() < MAX_EVIDENCE_RECEIPTS =>
            {
                handoff_receipts.push(EvidenceHandoffReceiptDto {
                    source_envelope_id: source_envelope_id.clone(),
                    handoff_id: handoff.handoff_id,
                    run_id: handoff.run_id,
                    surface_kind: enum_wire_name(&handoff.surface.kind),
                    prepared_payload_sha256: handoff.prepared_payload_sha256,
                    readback_payload_sha256: handoff.readback_payload_sha256,
                    verification: enum_wire_name(&handoff.verification),
                    send_authority: enum_wire_name(&handoff.send_authority),
                    handed_off_at_unix_ms: handoff.handed_off_at_unix_ms,
                });
            }
            _ => {}
        }
        if let Ok(handoff) = serde_json::from_str::<CommunicationDraftHandoff>(&message.text)
            && handoff.validate().is_ok()
            && handoff_receipts.len() < MAX_EVIDENCE_RECEIPTS
        {
            handoff_receipts.push(EvidenceHandoffReceiptDto {
                source_envelope_id,
                handoff_id: handoff.handoff_id,
                run_id: handoff.run_id,
                surface_kind: enum_wire_name(&handoff.surface.kind),
                prepared_payload_sha256: handoff.prepared_payload_sha256,
                readback_payload_sha256: handoff.readback_payload_sha256,
                verification: enum_wire_name(&handoff.verification),
                send_authority: enum_wire_name(&handoff.send_authority),
                handed_off_at_unix_ms: handoff.handed_off_at_unix_ms,
            });
        }
    }
    let missing_source_envelope_ids = missing.into_iter().collect::<Vec<_>>();
    EvidenceSummaryDto {
        schema_version: EVIDENCE_SUMMARY_SCHEMA_VERSION,
        nodes,
        artifacts,
        handoff_receipts,
        graph_complete: !truncated && missing_source_envelope_ids.is_empty(),
        missing_source_envelope_ids,
        truncated,
    }
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityGrantDto {
    pub grant_id: String,
    pub input_revision: u64,
    pub provider_id: String,
    pub capability_id: String,
    pub tool_name: String,
    pub risk_tier: String,
    pub resource_scope: Vec<String>,
    pub operation_scope: Vec<String>,
    pub remaining_uses: u32,
    pub revoked_at_unix_ms: Option<u64>,
    pub revoked_reason: Option<String>,
}

impl From<desk_agent_protocol::capability_grant::CapabilityGrant> for CapabilityGrantDto {
    fn from(grant: desk_agent_protocol::capability_grant::CapabilityGrant) -> Self {
        Self {
            grant_id: grant.grant_id,
            input_revision: grant.input_revision,
            provider_id: grant.provider_id,
            capability_id: grant.capability_id,
            tool_name: grant.tool_name,
            risk_tier: format!("{:?}", grant.risk_tier).to_ascii_lowercase(),
            resource_scope: grant.resource_scope,
            operation_scope: grant.operation_scope,
            remaining_uses: grant.remaining_uses,
            revoked_at_unix_ms: grant.revoked_at_unix_ms,
            revoked_reason: grant.revoked_reason,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatusDto {
    Todo,
    InProgress,
    Blocked,
    Done,
    Skipped,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TaskStatusItemDto {
    pub item_id: String,
    pub description: String,
    pub status: TaskStatusDto,
    pub note: Option<String>,
    pub last_updated_step_id: String,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TaskStatusProjectionDto {
    pub schema_version: u16,
    pub revision: u64,
    pub items: Vec<TaskStatusItemDto>,
    pub updated_at: String,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PermissionRequestStateDto {
    Pending,
    NeedsRevalidation,
    Approved,
    PartiallyApproved,
    Denied,
    Replaced,
    Withdrawn,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundTaskStateDto {
    Running,
    CancelRequested,
    Succeeded,
    Failed,
    Cancelled,
    OutcomeUnknown,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CommandTaskDto {
    pub device_id: String,
    /// The display name of the owner's device; absent when the host does not
    /// know it, such as while the device is offline or after it was removed.
    pub device_name: Option<String>,
    pub task_id: String,
    pub call_id: String,
    pub execution_generation: String,
    /// The command line the task was started with, as the owner saw it:
    /// owner secrets stay their `<secret:REF>` placeholders. Empty when the
    /// host no longer keeps the command's dispatch record.
    pub command: String,
    pub state: BackgroundTaskStateDto,
    pub updated_at: String,
    pub result: Option<String>,
    pub result_truncated: bool,
    /// Started with `run_in_background`: a resident service rather than a
    /// command that ends within its time limit.
    pub run_in_background: bool,
    /// When the command was dispatched to its device. It does not claim the
    /// device has started it.
    pub dispatched_at: Option<String>,
}

impl CommandTaskDto {
    /// Add the command line, run mode and dispatch time recorded with the
    /// command.
    pub fn with_run(
        mut self,
        command: String,
        run_in_background: bool,
        dispatched_at: String,
    ) -> Self {
        self.command = command;
        self.run_in_background = run_in_background;
        self.dispatched_at = Some(dispatched_at);
        self
    }

    /// The command line of a command's canonical input.
    pub fn command_line(canonical_input_json: &str) -> String {
        serde_json::from_str::<serde_json::Value>(canonical_input_json)
            .ok()
            .and_then(|input| input.get("command")?.as_str().map(str::to_owned))
            .unwrap_or_default()
    }

    pub fn project(
        device_id: String,
        task_id: String,
        call_id: String,
        execution_generation: String,
        status: &str,
        updated_at: String,
        outcome: Option<desk_agent_protocol::AgentOutcome>,
    ) -> Self {
        use desk_agent_protocol::{AgentErrorKind, AgentOutcome, OperationOutput};
        let state = match &outcome {
            Some(AgentOutcome::Err(error)) if error.kind == AgentErrorKind::Cancelled => {
                BackgroundTaskStateDto::Cancelled
            }
            Some(AgentOutcome::Err(_)) => BackgroundTaskStateDto::Failed,
            Some(AgentOutcome::Ok(OperationOutput::Exec(output))) if output.outcome_unknown() => {
                BackgroundTaskStateDto::OutcomeUnknown
            }
            Some(AgentOutcome::Ok(OperationOutput::Exec(output)))
                if output
                    .failure
                    .as_ref()
                    .is_some_and(|e| e.kind == AgentErrorKind::Cancelled) =>
            {
                BackgroundTaskStateDto::Cancelled
            }
            Some(AgentOutcome::Ok(OperationOutput::Exec(output))) if !output.succeeded() => {
                BackgroundTaskStateDto::Failed
            }
            Some(AgentOutcome::Ok(_)) => BackgroundTaskStateDto::Succeeded,
            None => match status {
                "running" | "dispatching" | "dispatched" => BackgroundTaskStateDto::Running,
                "cancel_requested" => BackgroundTaskStateDto::CancelRequested,
                "cancelled" => BackgroundTaskStateDto::Cancelled,
                "failed" | "rejected" | "expired" => BackgroundTaskStateDto::Failed,
                _ => BackgroundTaskStateDto::OutcomeUnknown,
            },
        };
        let mut result = outcome.and_then(|outcome| serde_json::to_string_pretty(&outcome).ok());
        let mut result_truncated = false;
        if let Some(text) = result.as_mut() {
            const MAX_RESULT_BYTES: usize = 16 * 1024;
            if text.len() > MAX_RESULT_BYTES {
                let mut end = MAX_RESULT_BYTES;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                text.truncate(end);
                result_truncated = true;
            }
        }
        Self {
            device_id,
            device_name: None,
            task_id,
            call_id,
            execution_generation,
            command: String::new(),
            state,
            updated_at,
            result,
            result_truncated,
            run_in_background: false,
            dispatched_at: None,
        }
    }
}

/// One running `run_in_background` command of the owner's conversations,
/// for `GET /my/ai-agent-session/background-services`. `task_id` and
/// `execution_generation` are the command DTO's fields; stopping uses them
/// with `session_id` and an empty connection on the command stop endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundServiceDto {
    pub task_id: String,
    pub execution_generation: String,
    /// The conversation that runs the command, a subagent's own one included.
    pub session_id: String,
    /// The conversation to open for it: a subagent's root conversation, or
    /// `session_id` itself.
    pub navigation_session_id: String,
    /// The workbench of a workbench work or of one of its subagents.
    pub workbench_id: Option<String>,
    /// The client conversation id that opens `navigation_session_id`.
    pub navigation_conversation_id: Option<String>,
    /// The device whose page holds `navigation_session_id`; absent for a
    /// personal conversation.
    pub navigation_device_id: Option<String>,
    pub device_id: String,
    /// The device's name while it is connected.
    pub device_name: Option<String>,
    /// The command line, shortened.
    pub command: String,
    /// When the command was dispatched to its device.
    pub dispatched_at: String,
    /// A stop was requested and the device has not confirmed it yet, such as
    /// while the device is offline.
    pub stop_requested: bool,
}

/// Longest command line a background service row carries, in bytes.
pub const BACKGROUND_SERVICE_COMMAND_BYTES: usize = 256;

impl BackgroundServiceDto {
    /// The command line of a command's canonical input, shortened to
    /// [`BACKGROUND_SERVICE_COMMAND_BYTES`] on a character boundary.
    pub fn command_summary(canonical_input_json: &str) -> String {
        let command = CommandTaskDto::command_line(canonical_input_json);
        if command.len() <= BACKGROUND_SERVICE_COMMAND_BYTES {
            return command;
        }
        let mut end = BACKGROUND_SERVICE_COMMAND_BYTES;
        while !command.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &command[..end])
    }

    /// The client conversation id and device page that open the stored
    /// conversation `session`, whose row is scoped to `device_id`.
    pub fn conversation_target(
        session: &desk_diagnose_core::session::PersistedAgentSession,
        device_id: &str,
    ) -> (Option<String>, Option<String>) {
        (
            session.client_conversation_id.clone(),
            (!device_id.is_empty()).then(|| device_id.to_owned()),
        )
    }

    /// The conversation to open for a command of `session`.
    pub fn navigation(
        session: &desk_diagnose_core::session::PersistedAgentSession,
    ) -> (String, Option<String>) {
        let navigation = session
            .agent_role
            .subagent()
            .map_or(session.conversation_id.as_str(), |identity| {
                identity.root_conversation_id.as_str()
            });
        (
            navigation.to_owned(),
            session.agent_role.workbench_id().map(str::to_owned),
        )
    }
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundTaskDto {
    pub device_id: String,
    /// The display name of the owner's device; absent when the host does not
    /// know it.
    pub device_name: Option<String>,
    pub task_id: String,
    pub call_id: String,
    pub provider_id: String,
    pub capability_id: String,
    pub tool_name: String,
    pub effect: desk_agent_protocol::capability_provider::CapabilityEffect,
    pub state: BackgroundTaskStateDto,
    pub progress_sequence: u64,
    pub supports_cancel: bool,
    pub updated_at: String,
    pub terminal_at: Option<String>,
}

impl From<desk_diagnose_core::dynamic_run::BackgroundTaskRecord> for BackgroundTaskDto {
    fn from(record: desk_diagnose_core::dynamic_run::BackgroundTaskRecord) -> Self {
        use desk_diagnose_core::dynamic_run::BackgroundTaskState;
        Self {
            device_id: record.device_id,
            device_name: None,
            task_id: record.task.task_id,
            call_id: record.task.call_id,
            provider_id: record.task.provider_id,
            capability_id: record.task.capability_id,
            tool_name: record.tool_name,
            effect: record.effect,
            state: match record.state {
                BackgroundTaskState::Running => BackgroundTaskStateDto::Running,
                BackgroundTaskState::CancelRequested => BackgroundTaskStateDto::CancelRequested,
                BackgroundTaskState::Succeeded => BackgroundTaskStateDto::Succeeded,
                BackgroundTaskState::Failed => BackgroundTaskStateDto::Failed,
                BackgroundTaskState::Cancelled => BackgroundTaskStateDto::Cancelled,
                BackgroundTaskState::OutcomeUnknown => BackgroundTaskStateDto::OutcomeUnknown,
            },
            progress_sequence: record.progress_sequence,
            supports_cancel: record.supports_cancel,
            updated_at: record.updated_at,
            terminal_at: record.terminal_at,
        }
    }
}

/// Name the devices of a snapshot's background and command tasks with
/// `name`, the host's display name for a device id.
pub fn name_task_devices(
    background_tasks: &mut [BackgroundTaskDto],
    command_tasks: &mut [CommandTaskDto],
    name: impl Fn(&str) -> Option<String>,
) {
    for task in background_tasks.iter_mut() {
        task.device_name = name(&task.device_id);
    }
    for task in command_tasks.iter_mut() {
        task.device_name = name(&task.device_id);
    }
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GrantRequestItemDto {
    pub item_id: String,
    pub provider_id: String,
    pub tool_name: String,
    pub expected_effect: desk_agent_protocol::capability_provider::CapabilityEffect,
    pub resource_scope: Vec<String>,
    pub operation_scope: Vec<String>,
    pub export_destinations: Vec<desk_agent_protocol::data_lineage::DestinationIdentity>,
    pub suggested_max_uses: u32,
    pub reason: String,
    pub selected_read_device_ref: Option<String>,
    pub browser_action_confirmation: Option<BrowserActionConfirmationDto>,
    pub command_confirmation: Option<CommandConfirmationDto>,
    pub launch_confirmation: Option<LaunchConfirmationDto>,
    pub skill_materialize_confirmation:
        Option<desk_agent_protocol::computer_use::SkillBundleMaterializeConfirmationDto>,
    pub application_scope: Option<desk_agent_protocol::computer_use::UiApplicationScope>,
    pub table_confirmation: Option<TableConfirmationDto>,
    pub work_directory_confirmation: Option<WorkDirectoryConfirmationDto>,
    pub text_file_confirmation: Option<TextFileConfirmationDto>,
    pub restore_changes_confirmation: Option<RestoreChangesConfirmationDto>,
    pub wayland_output_confirmation: Option<WaylandOutputConfirmationDto>,
}

mod browser_action_confirmation;
pub use browser_action_confirmation::{
    BrowserActionConfirmationDto, BrowserActionConfirmationElementDto,
};

mod wayland_output_confirmation;
pub use wayland_output_confirmation::WaylandOutputConfirmationDto;

mod artifact_confirmation;
pub use artifact_confirmation::{
    FormulaCellSummaryDto, TableConfirmationDto, WorkDirectoryConfirmationDto,
};

mod text_file_confirmation;
pub use text_file_confirmation::TextFileConfirmationDto;

mod restore_changes_confirmation;
pub use restore_changes_confirmation::{RestoreChangeFileDto, RestoreChangesConfirmationDto};

impl PermissionRequestDto {
    pub fn with_awaiting_owner(mut self, awaiting_owner: bool) -> Self {
        self.awaiting_owner = awaiting_owner;
        self
    }

    pub fn with_decision(
        mut self,
        event: Option<&desk_diagnose_core::dynamic_run::PermissionDecidedEvent>,
    ) -> Self {
        use desk_diagnose_core::dynamic_run::{PermissionDecisionSource, PermissionItemDecision};
        self.decision = event
            .filter(|event| event.request_id == self.request_id)
            .map(|event| {
                let source = match event.decision_source.actor() {
                    desk_diagnose_core::dynamic_run::PermissionDecisionActor::Owner => {
                        PermissionDecisionSourceDto::Owner
                    }
                    desk_diagnose_core::dynamic_run::PermissionDecisionActor::OwnerNoReview => {
                        PermissionDecisionSourceDto::OwnerNoReview
                    }
                    desk_diagnose_core::dynamic_run::PermissionDecisionActor::AiApproval => {
                        PermissionDecisionSourceDto::AiApproval
                    }
                    desk_diagnose_core::dynamic_run::PermissionDecisionActor::System => {
                        PermissionDecisionSourceDto::System
                    }
                    desk_diagnose_core::dynamic_run::PermissionDecisionActor::Mixed => {
                        PermissionDecisionSourceDto::MixedReview
                    }
                };
                let (reviews, failures, system_reason) = match &event.decision_source {
                    PermissionDecisionSource::UserDecision
                    | PermissionDecisionSource::OwnerNoReview { .. } => (None, None, None),
                    PermissionDecisionSource::AutomaticReview {
                        reviews, failures, ..
                    } => (Some(reviews.as_slice()), Some(failures.as_slice()), None),
                    PermissionDecisionSource::SystemDecision {
                        reason_code,
                        reason,
                    } => (None, None, Some((reason_code, reason))),
                };
                PermissionDecisionSummaryDto {
                    source,
                    decided_at: event.event.created_at.clone(),
                    items: event
                        .items
                        .iter()
                        .map(|item| {
                            let review = reviews.and_then(|reviews| {
                                reviews.iter().find(|review| review.item_id == item.item_id)
                            });
                            let failure = failures.and_then(|rows| {
                                rows.iter().find(|row| row.item_id == item.item_id)
                            });
                            let approved =
                                matches!(&item.decision, PermissionItemDecision::Approve { .. });
                            let reason_code = review
                                .map(|r| r.reason_code.clone())
                                .or_else(|| failure.map(|f| f.reason_code.clone()))
                                .or_else(|| system_reason.map(|(code, _)| code.to_string()));
                            PermissionItemDecisionSummaryDto {
                                source: if failure.is_some() || system_reason.is_some() {
                                    PermissionDecisionSourceDto::System
                                } else if review.is_some() {
                                    PermissionDecisionSourceDto::AiApproval
                                } else if matches!(
                                    source,
                                    PermissionDecisionSourceDto::OwnerNoReview
                                ) {
                                    PermissionDecisionSourceDto::OwnerNoReview
                                } else {
                                    PermissionDecisionSourceDto::Owner
                                },
                                outcome: if approved {
                                    "approved"
                                } else if failure.is_some() || system_reason.is_some() {
                                    desk_diagnose_core::approval_review::system_review_outcome(
                                        reason_code.as_deref().unwrap_or("approval_processing"),
                                    )
                                } else {
                                    "denied"
                                }
                                .into(),
                                item_id: item.item_id.clone(),
                                approved,
                                reason_code,
                                reason: review
                                    .map(|r| r.reason.clone())
                                    .or_else(|| failure.map(|f| f.reason.clone()))
                                    .or_else(|| {
                                        system_reason.map(|(_, reason)| reason.to_string())
                                    }),
                            }
                        })
                        .collect(),
                }
            });
        self
    }

    /// Projects a stored request for the owner. `run_id` binds interactive
    /// commands to their derived execution id.
    pub fn with_file_evidence(
        request: desk_diagnose_core::dynamic_run::PermissionRequest,
        run_id: &str,
        messages: &[desk_diagnose_core::chat::ChatMessage],
    ) -> Self {
        let interactive_ids = request
            .items
            .iter()
            .map(|item| {
                item.command_confirmation
                    .as_ref()
                    .filter(|confirmation| confirmation.is_interactive())
                    .map(|confirmation| {
                        desk_diagnose_core::command_confirmation::interactive_exec_request_id(
                            run_id,
                            &request.request_id,
                            &confirmation.canonical_input_digest_sha256,
                        )
                    })
            })
            .collect::<Vec<_>>();
        let mut dto = Self::project(request, Some(messages));
        for (item, exec_request_id) in dto.items.iter_mut().zip(interactive_ids) {
            if let (Some(interactive), Some(exec_request_id)) = (
                item.command_confirmation
                    .as_mut()
                    .and_then(|confirmation| confirmation.interactive.as_mut()),
                exec_request_id,
            ) {
                interactive.exec_request_id = exec_request_id;
            }
        }
        dto
    }
}

/// Owner-visible native launch identity; no opaque approval token is exposed.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct LaunchConfirmationDto {
    pub target: desk_agent_protocol::application_launch::ApplicationTarget,
    pub resolved_target: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub run_as_admin: bool,
    pub target_device_id: String,
    pub target_session_id: String,
    pub one_shot: bool,
}

/// Owner-visible projection of the exact persisted command plan.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CommandConfirmationDto {
    pub command: String,
    pub shell: String,
    pub cwd: Option<String>,
    pub target_device_id: String,
    pub target_session_id: String,
    pub timeout_ms: u32,
    pub max_stdout_bytes: u32,
    pub max_stderr_bytes: u32,
    pub execution_basis: desk_agent_protocol::exec::ExecExecutionBasis,
    pub one_shot: bool,
    /// The command runs in the background as a resident service until it is
    /// stopped or its conversation is deleted, without a time limit;
    /// `timeout_ms` does not apply to it.
    pub run_in_background: bool,
    /// Present for an interactive (PTY) command: the client opens a terminal
    /// carrier for exactly this execution before approving.
    pub interactive: Option<InteractiveCommandDto>,
    /// Best-effort snapshot taken before the command runs: covered
    /// directories, exclusions, limits and unprotected areas. Absent for a
    /// read-only command or when there is nothing to snapshot.
    pub snapshot: Option<desk_agent_protocol::exec::ExecSnapshotNotice>,
    /// How the command runs: sandboxed with its writable locations, or
    /// unrestricted with a prominent or neutral mark.
    pub sandbox: CommandSandboxDto,
}

/// Owner-visible execution mode of a pending command, from its frozen
/// sandbox notice.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CommandSandboxDto {
    pub mode: desk_agent_protocol::exec::ExecSandboxMode,
    /// `sandboxed`, or for an unrestricted command `prominent` (changes
    /// outside the snapshot directories cannot be undone) or `neutral`.
    pub attention: desk_agent_protocol::exec::ExecSandboxAttention,
    /// Write roots of a sandboxed command (its snapshot directories); empty
    /// when it may write only temporary locations or runs unrestricted.
    pub writable_roots: Vec<desk_agent_protocol::exec::ExecSnapshotRootLabel>,
    /// Locations a sandboxed command may always write: its own temporary
    /// directory and, per platform, the macOS user temporary directory or
    /// Linux `/dev/shm`.
    pub implicit_writable: Vec<desk_agent_protocol::exec::ExecSandboxImplicitWritable>,
    /// The account an unrestricted command runs as, present when it is an
    /// administrator, SYSTEM or root.
    pub identity: Option<desk_agent_protocol::exec::ExecIdentity>,
}

impl CommandSandboxDto {
    fn project(
        confirmation: &desk_diagnose_core::command_confirmation::CommandConfirmation,
    ) -> Self {
        let notice = &confirmation.sandbox;
        let sandboxed = notice.mode == desk_agent_protocol::exec::ExecSandboxMode::Sandboxed;
        Self {
            mode: notice.mode,
            attention: notice.attention,
            writable_roots: confirmation
                .snapshot
                .as_deref()
                .filter(|_| sandboxed)
                .map(|snapshot| snapshot.roots.clone())
                .unwrap_or_default(),
            implicit_writable: notice.implicit_writable.clone(),
            identity: notice.displayed_identity(),
        }
    }
}

/// Binding a client needs to prepare the terminal carrier of a pending
/// interactive command.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct InteractiveCommandDto {
    /// Server-derived execution id the carrier is prepared for.
    pub exec_request_id: String,
    /// Host connection the command runs on.
    pub target_connection_id: String,
    /// The command runs `sudo`/`doas`; the owner may be asked for a password.
    pub elevated: bool,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRequestDto {
    pub schema_version: u16,
    pub request_id: String,
    pub input_revision: u64,
    pub state: PermissionRequestStateDto,
    pub items: Vec<GrantRequestItemDto>,
    pub created_at: String,
    pub decision: Option<PermissionDecisionSummaryDto>,
    /// Whether the owner must decide this pending request now (e.g. interactive
    /// command or AI approval review ended unavailable). Computed by the host.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub awaiting_owner: bool,
    /// The approval group of one model step this request belongs to; the
    /// step continues once every request of the group is decided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<PermissionRequestGroupDto>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRequestGroupDto {
    pub group_id: String,
    /// The request's position in the step's execution order, from 0.
    pub order: u16,
    pub size: u16,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PermissionDecisionSummaryDto {
    pub source: PermissionDecisionSourceDto,
    pub decided_at: String,
    pub items: Vec<PermissionItemDecisionSummaryDto>,
}

#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecisionSourceDto {
    Owner,
    OwnerNoReview,
    AiApproval,
    System,
    MixedReview,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PermissionItemDecisionSummaryDto {
    pub source: PermissionDecisionSourceDto,
    pub outcome: String,
    pub item_id: String,
    pub approved: bool,
    pub reason_code: Option<String>,
    pub reason: Option<String>,
}

impl From<desk_diagnose_core::dynamic_run::TaskStatus> for TaskStatusDto {
    fn from(status: desk_diagnose_core::dynamic_run::TaskStatus) -> Self {
        use desk_diagnose_core::dynamic_run::TaskStatus;
        match status {
            TaskStatus::Todo => Self::Todo,
            TaskStatus::InProgress => Self::InProgress,
            TaskStatus::Blocked => Self::Blocked,
            TaskStatus::Done => Self::Done,
            TaskStatus::Skipped => Self::Skipped,
        }
    }
}

impl From<desk_diagnose_core::dynamic_run::TaskStatusProjection> for TaskStatusProjectionDto {
    fn from(projection: desk_diagnose_core::dynamic_run::TaskStatusProjection) -> Self {
        Self {
            schema_version: projection.schema_version,
            revision: projection.revision,
            items: projection
                .items
                .into_iter()
                .map(|item| TaskStatusItemDto {
                    item_id: item.item_id,
                    description: item.description,
                    status: item.status.into(),
                    note: item.note,
                    last_updated_step_id: item.last_updated_step_id,
                })
                .collect(),
            updated_at: projection.updated_at,
        }
    }
}

impl From<desk_diagnose_core::dynamic_run::PermissionRequestState> for PermissionRequestStateDto {
    fn from(state: desk_diagnose_core::dynamic_run::PermissionRequestState) -> Self {
        use desk_diagnose_core::dynamic_run::PermissionRequestState;
        match state {
            PermissionRequestState::Pending => Self::Pending,
            PermissionRequestState::NeedsRevalidation => Self::NeedsRevalidation,
            PermissionRequestState::Approved => Self::Approved,
            PermissionRequestState::PartiallyApproved => Self::PartiallyApproved,
            PermissionRequestState::Denied => Self::Denied,
            PermissionRequestState::Replaced => Self::Replaced,
            PermissionRequestState::Withdrawn => Self::Withdrawn,
        }
    }
}

impl From<desk_diagnose_core::dynamic_run::PermissionRequest> for PermissionRequestDto {
    fn from(request: desk_diagnose_core::dynamic_run::PermissionRequest) -> Self {
        Self::project(request, None)
    }
}

impl PermissionRequestDto {
    fn project(
        request: desk_diagnose_core::dynamic_run::PermissionRequest,
        owner_messages: Option<&[desk_diagnose_core::chat::ChatMessage]>,
    ) -> Self {
        Self {
            schema_version: request.schema_version,
            request_id: request.request_id,
            input_revision: request.input_revision,
            state: request.state.into(),
            items: request
                .items
                .into_iter()
                .map(|item| {
                    let browser_action_confirmation = browser_action_confirmation::project(&item);
                    let launch_confirmation = item
                        .launch_confirmation
                        .as_ref()
                        .filter(|_| {
                            item.tool_name == desk_diagnose_core::tool_names::APP_LAUNCH
                                && item.validate().is_ok()
                        })
                        .map(|binding| LaunchConfirmationDto {
                            target: binding.request().target.clone(),
                            resolved_target: binding.identity().canonical_target.clone(),
                            args: binding.request().args.clone(),
                            cwd: binding.identity().resolved_cwd.clone(),
                            run_as_admin: binding.request().run_as_admin,
                            target_device_id: binding.subject().device_id.clone(),
                            target_session_id: binding.subject().session_id.clone(),
                            one_shot: true,
                        });
                    let skill_materialize_confirmation = item
                        .skill_materialize_confirmation
                        .as_ref()
                        .filter(|_| {
                            item.tool_name
                                == desk_diagnose_core::tool_names::SKILL_MATERIALIZE_BUNDLE
                                && item.validate().is_ok()
                        })
                        .map(|binding| binding.confirmation.clone());
                    let command_confirmation =
                        item.command_confirmation
                            .as_ref()
                            .filter(|confirmation| {
                                item.tool_name == desk_agent_protocol::tool_names::COMMAND_RUN
                                    && item.canonical_input_json.as_deref().is_some_and(
                                        |canonical| confirmation.validate(canonical).is_ok(),
                                    )
                            })
                            .map(|confirmation| CommandConfirmationDto {
                                command: confirmation.proposal.command.clone(),
                                shell: confirmation.proposal.shell.clone(),
                                cwd: confirmation.displayed_cwd().map(str::to_owned),
                                target_device_id: confirmation.target_device_id.clone(),
                                target_session_id: confirmation.target_session_id.clone(),
                                timeout_ms: confirmation.plan.timeout_ms,
                                max_stdout_bytes: confirmation.plan.max_stdout_bytes,
                                max_stderr_bytes: confirmation.plan.max_stderr_bytes,
                                execution_basis: confirmation.plan.execution_basis,
                                one_shot: true,
                                run_in_background: confirmation.plan.run_mode.is_background(),
                                interactive: confirmation.is_interactive().then(|| {
                                    InteractiveCommandDto {
                                        exec_request_id: String::new(),
                                        target_connection_id: confirmation
                                            .target_connection_id()
                                            .to_owned(),
                                        elevated: confirmation.is_elevated(),
                                    }
                                }),
                                snapshot: confirmation.snapshot.as_deref().cloned(),
                                sandbox: CommandSandboxDto::project(confirmation),
                            });
                    let application_scope = desk_diagnose_core::application_ui::from_canonical(
                        &item.tool_name,
                        item.canonical_input_json.as_deref(),
                    );
                    let wayland_output_confirmation = wayland_output_confirmation::project(&item);
                    let review = owner_messages
                        .filter(|_| item.command_confirmation.is_none() && item.validate().is_ok());
                    let mut dto = GrantRequestItemDto {
                        wayland_output_confirmation,
                        application_scope,
                        item_id: item.item_id,
                        provider_id: item.provider_id,
                        tool_name: item.tool_name,
                        expected_effect: item.expected_effect,
                        resource_scope: item.resource_scope,
                        operation_scope: item.operation_scope,
                        export_destinations: item.export_destinations,
                        suggested_max_uses: item.suggested_max_uses,
                        selected_read_device_ref: item
                            .selected_device_target
                            .map(|target| target.target_ref),
                        reason: item.reason,
                        browser_action_confirmation,
                        command_confirmation,
                        launch_confirmation,
                        skill_materialize_confirmation,
                        text_file_confirmation: None,
                        restore_changes_confirmation: None,
                        table_confirmation: None,
                        work_directory_confirmation: None,
                    };
                    if let Some(messages) = review
                        && let Some(input) = item.canonical_input_json
                    {
                        dto.project_file_review(input, messages);
                    }
                    dto
                })
                .collect(),
            created_at: request.created_at,
            decision: None,
            awaiting_owner: false,
            group: request.group.map(|group| PermissionRequestGroupDto {
                group_id: group.group_id,
                order: group.order,
                size: group.size,
            }),
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AiAgentSessionSummaryDto {
    /// Opaque server-side selector. Authorization is rechecked when it is used.
    pub session_id: String,
    /// Validated client continuation intent.
    pub conversation_id: Option<String>,
    pub title: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub active: bool,
    pub message_count: usize,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AiAgentSessionListDto {
    pub sessions: Vec<AiAgentSessionSummaryDto>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct AiAgentAttentionQuery {
    pub offset: Option<usize>,
    pub limit: Option<usize>,
}

/// Durable owner action needed outside the currently open conversation. The
/// identifier changes with the authoritative state version, so clients can
/// deduplicate reminders without persisting a second copy of session content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AiAgentAttentionReason {
    GoalOpenApproval,
    PermissionApproval,
    /// A proposal or directory request the owner must decide.
    DecisionApproval,
    OwnerQuestion,
    GoalNeedsInput,
    GoalBudget,
    GoalStalled,
    GoalBlocked,
    GoalDeadlineSoon,
    SubAgentResult,
    IssueReplyNeedsAttention,
}

impl AiAgentAttentionReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GoalOpenApproval => "goal_open_approval",
            Self::PermissionApproval => "permission_approval",
            Self::OwnerQuestion => "owner_question",
            Self::DecisionApproval => "decision_approval",
            Self::GoalNeedsInput => "goal_needs_input",
            Self::GoalBudget => "goal_budget",
            Self::GoalStalled => "goal_stalled",
            Self::GoalBlocked => "goal_blocked",
            Self::GoalDeadlineSoon => "goal_deadline_soon",
            Self::SubAgentResult => "subagent_result",
            Self::IssueReplyNeedsAttention => "issue_reply_needs_attention",
        }
    }
}

#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AiAgentAttentionItemDto {
    pub attention_id: String,
    pub session_id: String,
    pub client_conversation_id: Option<String>,
    pub device_id: String,
    pub goal_id: Option<String>,
    pub request_id: Option<String>,
    pub reason: AiAgentAttentionReason,
    pub state_version: u64,
    pub updated_at_unix_ms: u64,
    pub deadline_unix_ms: Option<u64>,
    pub workbench: Option<AiAgentAttentionWorkRef>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AiAgentAttentionWorkRef {
    pub workbench_id: String,
    pub request_id: String,
    /// The work's subagent the item is about, if any.
    pub subagent_id: Option<String>,
}

impl AiAgentAttentionWorkRef {
    pub fn from_session(
        parent: &desk_diagnose_core::session::PersistedAgentSession,
        subagent_id: Option<String>,
    ) -> Option<Self> {
        let workbench_id = parent.agent_role.workbench_id()?;
        let request_id = parent.agent_role.workbench_request_id()?;
        (parent.conversation_id
            == desk_diagnose_core::native_ids::workbench_work_conversation(
                &parent.actor_id,
                workbench_id,
                request_id,
            ))
        .then(|| Self {
            workbench_id: workbench_id.into(),
            request_id: request_id.into(),
            subagent_id,
        })
    }
}

impl AiAgentAttentionItemDto {
    pub fn from_issue_reply(
        actor: &str,
        workbench: &str,
        request: &str,
        artifact: &str,
        updated_at: i64,
    ) -> Self {
        let updated_at = u64::try_from(updated_at).unwrap_or_default();
        let identity = format!("issue-reply:{artifact}:{updated_at}");
        Self {
            attention_id: format!("attention-{:x}", Sha256::digest(identity.as_bytes())),
            session_id: desk_diagnose_core::native_ids::workbench_work_conversation(
                actor, workbench, request,
            ),
            client_conversation_id: None,
            device_id: String::new(),
            goal_id: None,
            request_id: Some(artifact.to_owned()),
            reason: AiAgentAttentionReason::IssueReplyNeedsAttention,
            state_version: updated_at,
            updated_at_unix_ms: updated_at,
            deadline_unix_ms: None,
            workbench: Some(AiAgentAttentionWorkRef {
                workbench_id: workbench.to_owned(),
                request_id: request.to_owned(),
                subagent_id: None,
            }),
        }
    }

    pub fn for_goal(goal: &desk_diagnose_core::goal::GoalRun, now_unix_ms: u64) -> Vec<Self> {
        use desk_diagnose_core::goal::{GoalPauseReason, GoalState, GoalWaitReason};
        let reason = match goal.state {
            GoalState::Waiting(GoalWaitReason::User)
            | GoalState::Paused(GoalPauseReason::NeedsNextStep) => {
                Some(AiAgentAttentionReason::GoalNeedsInput)
            }
            GoalState::Paused(GoalPauseReason::Budget) => Some(AiAgentAttentionReason::GoalBudget),
            GoalState::Paused(GoalPauseReason::Stalled) => {
                Some(AiAgentAttentionReason::GoalStalled)
            }
            GoalState::Paused(
                GoalPauseReason::Recovery
                | GoalPauseReason::ContextTooSmall
                | GoalPauseReason::AttachmentMissing
                | GoalPauseReason::AttachmentCapacity,
            )
            | GoalState::Blocked => Some(AiAgentAttentionReason::GoalBlocked),
            _ => None,
        };
        let mut items = reason
            .map(|reason| vec![Self::from_goal(goal, reason)])
            .unwrap_or_default();
        if !goal.state.is_terminal()
            && goal.deadline_unix_ms != i64::MAX as u64
            && now_unix_ms < goal.deadline_unix_ms
            && goal.deadline_unix_ms - now_unix_ms <= 24 * 60 * 60 * 1_000
        {
            items.push(Self::from_goal(
                goal,
                AiAgentAttentionReason::GoalDeadlineSoon,
            ));
        }
        items
    }

    pub fn from_goal(
        goal: &desk_diagnose_core::goal::GoalRun,
        reason: AiAgentAttentionReason,
    ) -> Self {
        let identity = format!(
            "goal:{}:{}:{}",
            goal.goal_id,
            goal.state_version,
            reason.as_str()
        );
        Self {
            attention_id: format!("attention-{:x}", Sha256::digest(identity.as_bytes())),
            session_id: goal.conversation_id.clone(),
            client_conversation_id: None,
            device_id: goal.device_id.clone(),
            goal_id: Some(goal.goal_id.clone()),
            request_id: None,
            reason,
            state_version: goal.state_version,
            updated_at_unix_ms: goal.updated_at_unix_ms,
            deadline_unix_ms: (goal.deadline_unix_ms != i64::MAX as u64)
                .then_some(goal.deadline_unix_ms),
            workbench: None,
        }
    }

    pub fn from_goal_open(request: &desk_diagnose_core::goal::GoalOpenRequest) -> Self {
        let identity = format!(
            "goal-open:{}:{}",
            request.request_id, request.input_revision
        );
        Self {
            attention_id: format!("attention-{:x}", Sha256::digest(identity.as_bytes())),
            session_id: request.conversation_id.clone(),
            client_conversation_id: None,
            device_id: request.device_id.clone(),
            goal_id: request.target_goal_id.clone(),
            request_id: Some(request.request_id.clone()),
            reason: AiAgentAttentionReason::GoalOpenApproval,
            state_version: request.input_revision,
            updated_at_unix_ms: request.created_at_unix_ms,
            deadline_unix_ms: Some(request.expires_at_unix_ms),
            workbench: None,
        }
    }

    pub fn from_permission(
        session_id: &str,
        device_id: &str,
        request: &desk_diagnose_core::dynamic_run::PermissionRequest,
        updated_at_unix_ms: u64,
    ) -> Self {
        let identity = format!(
            "permission:{}:{}",
            request.request_id, request.input_revision
        );
        Self {
            attention_id: format!("attention-{:x}", Sha256::digest(identity.as_bytes())),
            session_id: session_id.to_owned(),
            client_conversation_id: None,
            device_id: device_id.to_owned(),
            goal_id: None,
            request_id: Some(request.request_id.clone()),
            reason: AiAgentAttentionReason::PermissionApproval,
            state_version: request.input_revision,
            updated_at_unix_ms,
            deadline_unix_ms: None,
            workbench: None,
        }
    }

    /// A proposal or directory request the conversation paused on and the
    /// owner must decide.
    pub fn from_decision(
        session_id: &str,
        device_id: &str,
        pause: &desk_diagnose_core::proposal_review::DecisionPause,
        deadline_unix_ms: Option<u64>,
        updated_at_unix_ms: u64,
    ) -> Self {
        let identity = format!(
            "decision:{}:{}:{}",
            pause.kind.as_str(),
            pause.id,
            pause.input_revision
        );
        Self {
            attention_id: format!("attention-{:x}", Sha256::digest(identity.as_bytes())),
            session_id: session_id.to_owned(),
            client_conversation_id: None,
            device_id: device_id.to_owned(),
            goal_id: None,
            request_id: Some(pause.id.clone()),
            reason: if pause.kind
                == desk_diagnose_core::proposal_review::DecisionKind::OwnerQuestion
            {
                AiAgentAttentionReason::OwnerQuestion
            } else {
                AiAgentAttentionReason::DecisionApproval
            },
            state_version: pause.input_revision,
            updated_at_unix_ms,
            deadline_unix_ms,
            workbench: None,
        }
    }

    pub fn from_command_approval(
        session_id: &str,
        device_id: &str,
        request_id: &str,
        updated_at_unix_ms: u64,
        deadline_unix_ms: Option<u64>,
    ) -> Self {
        let identity = format!("command-approval:{request_id}");
        Self {
            attention_id: format!("attention-{:x}", Sha256::digest(identity.as_bytes())),
            session_id: session_id.to_owned(),
            client_conversation_id: None,
            device_id: device_id.to_owned(),
            goal_id: None,
            request_id: Some(request_id.to_owned()),
            reason: AiAgentAttentionReason::PermissionApproval,
            state_version: 1,
            updated_at_unix_ms,
            deadline_unix_ms,
            workbench: None,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AiAgentAttentionListDto {
    pub items: Vec<AiAgentAttentionItemDto>,
    pub has_more: bool,
    pub off_page_reminder_available: bool,
}

#[cfg(test)]
mod tests {
    #[test]
    fn approval_projection_omits_oss_money_and_preserves_manager_costs() {
        use desk_diagnose_core::approval_delegation::ApprovalDelegation;
        let oss = ApprovalDelegation::new_usage_only(
            "delegation".into(),
            "conversation".into(),
            "owner".into(),
            "device".into(),
            "owner-enabled".into(),
            1000,
        )
        .unwrap();
        let public = serde_json::to_value(super::ApprovalDelegationDto::from(&oss)).unwrap();
        assert!(public.get("costUsedMicros").is_none());
        assert_eq!(public["tokensUsed"], 0);
        let mut manager = ApprovalDelegation::new(
            "delegation".into(),
            "conversation".into(),
            "owner".into(),
            "device".into(),
            "owner-enabled".into(),
            1000,
        )
        .unwrap();
        manager.reserve(100, 200).unwrap();
        manager.settle(100, 200, Some(7), Some(9)).unwrap();
        let public = serde_json::to_value(super::ApprovalDelegationDto::from(&manager)).unwrap();
        assert_eq!(public["costUsedMicros"], 9);
        assert_eq!(public["tokensUsed"], 7);
    }

    use super::*;

    #[test]
    fn attention_identity_tracks_goal_state_version_and_reason() {
        use desk_diagnose_core::goal::{
            GoalLimits, GoalModelBinding, GoalOpening, GoalPauseReason, GoalRun, GoalState,
        };
        let mut goal = GoalRun::new(
            "goal".into(),
            "run".into(),
            "owner".into(),
            desk_diagnose_core::dynamic_run::AgentInputTarget::fixed("device".into()),
            "device".into(),
            "Finish the report".into(),
            "message".into(),
            GoalOpening::OwnerRequest,
            GoalModelBinding {
                connection_id: "gateway".into(),
                connection_revision: 1,
                profile_revision: 1,
                model_id: "model".into(),
            },
            1,
            1_000,
            GoalLimits::default(),
        )
        .unwrap();
        goal.state = GoalState::Paused(GoalPauseReason::Budget);
        let first = AiAgentAttentionItemDto::for_goal(&goal, 1_000);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].reason, AiAgentAttentionReason::GoalBudget);
        let same = AiAgentAttentionItemDto::for_goal(&goal, 1_000);
        assert_eq!(first[0].attention_id, same[0].attention_id);
        goal.state_version += 1;
        let revised = AiAgentAttentionItemDto::for_goal(&goal, 1_000);
        assert_ne!(first[0].attention_id, revised[0].attention_id);
        assert_eq!(first[0].session_id, "run");
    }

    #[test]
    fn approaching_deadline_is_a_separate_action_without_goal_text() {
        use desk_diagnose_core::goal::{GoalLimits, GoalModelBinding, GoalOpening, GoalRun};
        let mut goal = GoalRun::new(
            "goal".into(),
            "run".into(),
            "owner".into(),
            desk_diagnose_core::dynamic_run::AgentInputTarget::fixed("device".into()),
            "device".into(),
            "Private target details".into(),
            "message".into(),
            GoalOpening::OwnerRequest,
            GoalModelBinding {
                connection_id: "gateway".into(),
                connection_revision: 1,
                profile_revision: 1,
                model_id: "model".into(),
            },
            1,
            1_000,
            GoalLimits::default(),
        )
        .unwrap();
        goal.deadline_unix_ms = 1_000 + 86_400_000;
        let soon = AiAgentAttentionItemDto::for_goal(&goal, goal.deadline_unix_ms - 60_000);
        assert_eq!(soon.len(), 1);
        assert_eq!(soon[0].reason, AiAgentAttentionReason::GoalDeadlineSoon);
        let serialized = serde_json::to_string(&soon).unwrap();
        assert!(!serialized.contains("Private target details"));
    }

    #[test]
    fn context_usage_exposes_only_budget_metadata() {
        let dto = ContextUsageDto::from(desk_diagnose_core::context_usage::ContextUsage {
            used_tokens: 170,
            max_context_tokens: 256,
            trigger_limit_tokens: 204,
            trigger_percent: 80,
            history_used_tokens: 42,
            history_limit_tokens: 76,
            calibration_permille: 1_000,
            usage_source: desk_diagnose_core::token_estimate::ContextUsageSource::Estimated,
            history_is_estimated: true,
            prepared_request_bytes: None,
            latest_model_call: None,
            breakdown: desk_diagnose_core::context_usage::ContextUsageBreakdown {
                messages_tokens: 12,
                tools_tokens: 10,
                replay_tokens: 20,
                projected_tokens: 0,
                calibration_delta_tokens: 0,
            },
            request_budget: Some(desk_diagnose_core::context_usage::ContextRequestBudget {
                system_prompt_tokens: 64,
                tool_definitions_tokens: 32,
                other_overhead_tokens: 24,
                skill_tokens: 8,
            }),
        });
        assert_eq!(
            serde_json::to_value(dto).unwrap(),
            serde_json::json!({
                "usedTokens": 170,
                "maxContextTokens": 256,
                "triggerLimitTokens": 204,
                "triggerPercent": 80,
                "historyUsedTokens": 42,
                "historyLimitTokens": 76,
                "calibrationPermille": 1000,
                "usageSource": "estimated",
                "historyIsEstimated": true,
                "preparedRequestBytes": null,
                "latestModelCall": null,
                "breakdown": {"messagesTokens": 12, "toolsTokens": 10, "replayTokens": 20, "projectedTokens": 0, "calibrationDeltaTokens": 0},
                "requestBudget": {"systemPromptTokens": 64, "toolDefinitionsTokens": 32, "otherOverheadTokens": 24, "skillTokens": 8}
            })
        );
    }

    #[test]
    fn unmeasured_request_budget_is_null_instead_of_zero() {
        let dto = ContextUsageDto::from(desk_diagnose_core::context_usage::ContextUsage {
            used_tokens: 0,
            max_context_tokens: 256,
            trigger_limit_tokens: 204,
            trigger_percent: 80,
            history_used_tokens: 0,
            history_limit_tokens: 128,
            calibration_permille: 1_000,
            usage_source: desk_diagnose_core::token_estimate::ContextUsageSource::Estimated,
            history_is_estimated: true,
            prepared_request_bytes: None,
            latest_model_call: None,
            breakdown: Default::default(),
            request_budget: None,
        });
        let value = serde_json::to_value(dto).unwrap();
        assert!(value["requestBudget"].is_null());
        assert_eq!(value["historyLimitTokens"], 128);
        assert_eq!(value["usedTokens"], 0);
    }

    #[test]
    fn permission_decision_accepts_mobile_camel_case_and_legacy_snake_case() {
        for fields in [
            serde_json::json!({
                "resourceScope": ["selected:server_resolved"],
                "operationScope": ["use_selected_object"],
                "exportDestinations": [],
                "ttlSeconds": 300,
                "maxUses": 1
            }),
            serde_json::json!({
                "resource_scope": ["selected:server_resolved"],
                "operation_scope": ["use_selected_object"],
                "export_destinations": [],
                "ttl_seconds": 300,
                "max_uses": 1
            }),
        ] {
            let mut item = serde_json::json!({
                "itemId": "inspect",
                "decision": "approve"
            });
            item.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            let body: PermissionDecisionBody = serde_json::from_value(serde_json::json!({
                "connection": "host",
                "conversation": "conversation",
                "requestId": "permission",
                "items": [item]
            }))
            .unwrap();
            assert_eq!(body.items.len(), 1);
        }
    }

    #[test]
    fn browser_action_confirmation_projects_five_actions_truncates_and_hides_values() {
        use desk_agent_protocol::{
            browser_control::{
                BROWSER_CONTROL_SCHEMA_VERSION, BrowserAdapterRef, BrowserElementRef,
                BrowserElementRole, BrowserEngineKind, BrowserOrigin, BrowserOriginKind,
                BrowserPageRef,
            },
            capability_provider::CapabilityEffect,
            computer_use::{ObjectKind, ObjectRef},
        };
        use desk_diagnose_core::ai_agent;
        use desk_diagnose_core::dynamic_run::GrantRequestItem;

        let origin = BrowserOrigin {
            kind: BrowserOriginKind::Https,
            host_ascii: "example.com".into(),
            port: 443,
        };
        let page = BrowserPageRef {
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            adapter: BrowserAdapterRef {
                engine: BrowserEngineKind::ChromeExtension,
                device_id: "device".into(),
                os_session_id: "session".into(),
                browser_major_version: 151,
                browser_version: "151.0".into(),
                adapter_id: "chrome-extension".into(),
                adapter_version: "1".into(),
                profile_incarnation: "profile".into(),
                connection_revision: 7,
            },
            page_id: "page".into(),
            page_incarnation: "page-incarnation".into(),
            origin: origin.clone(),
            document_revision: 3,
            url_sha256: "a".repeat(64),
            observed_at_unix_ms: 200,
        };
        let make_el = |i: usize, role: BrowserElementRole, name: &str| BrowserElementRef {
            page_id: page.page_id.clone(),
            page_incarnation: page.page_incarnation.clone(),
            document_revision: page.document_revision,
            element_id: format!("el-{i}"),
            role,
            accessible_name: name.into(),
            value: None,
            element_revision: 1,
        };
        let make_item = |tool_name: &str,
                         provider_id: &str,
                         effect: CapabilityEffect,
                         input: serde_json::Value| {
            let canonical = input.to_string();
            let digest = format!("{:x}", sha2::Sha256::digest(canonical.as_bytes()));
            GrantRequestItem {
                item_id: format!("item-{tool_name}"),
                provider_id: provider_id.into(),
                tool_name: tool_name.into(),
                expected_effect: effect,
                resource_scope: vec!["browser_surface:selected".into()],
                operation_scope: vec!["use_selected_object".into()],
                export_destinations: Vec::new(),
                canonical_input_json: Some(canonical),
                canonical_input_digest_sha256: Some(digest),
                command_confirmation: None,
                launch_confirmation: None,
                skill_materialize_confirmation: None,
                selected_device_target: None,
                suggested_max_uses: 1,
                reason: "Confirm browser action".into(),
            }
        };

        // 1. open_page
        let open_item = make_item(
            "browser_navigate",
            ai_agent::BROWSER_NAVIGATE_PROVIDER_ID,
            CapabilityEffect::MutateApplication,
            serde_json::json!({"target": {"url": "https://example.com/inbox", "origin": origin}}),
        );
        let open_dto = browser_action_confirmation::project(&open_item).unwrap();
        assert_eq!(open_dto.origin, "https://example.com");
        assert_eq!(open_dto.action, "open_page");
        assert_eq!(
            open_dto.target_url.as_deref(),
            Some("https://example.com/inbox")
        );
        assert!(open_dto.elements.is_empty());
        assert_eq!(open_dto.omitted_element_count, 0);

        // 2. navigate_page with non-default port
        let custom_origin = BrowserOrigin {
            kind: BrowserOriginKind::HttpLoopback,
            host_ascii: "127.0.0.1".into(),
            port: 8443,
        };
        let nav_item = make_item(
            "browser_navigate",
            ai_agent::BROWSER_NAVIGATE_PROVIDER_ID,
            CapabilityEffect::MutateApplication,
            serde_json::json!({"page": page, "target": {"url": "http://127.0.0.1:8443/app", "origin": custom_origin}}),
        );
        let nav_dto = browser_action_confirmation::project(&nav_item).unwrap();
        assert_eq!(nav_dto.origin, "http://127.0.0.1:8443");
        assert_eq!(nav_dto.action, "navigate_page");
        assert_eq!(
            nav_dto.target_url.as_deref(),
            Some("http://127.0.0.1:8443/app")
        );

        // 3. fill_form: >8 elements capped at 8, omitted count accurate, field value never leaked
        let fields = (0..10)
            .map(|i| {
                serde_json::json!({
                    "element": make_el(i, BrowserElementRole::Textbox, &format!("Field {i}")),
                    "value": "SECRET_FORM_VALUE",
                    "commit_enter": i == 0
                })
            })
            .collect::<Vec<_>>();
        let fill_item = make_item(
            "browser_fill_form",
            ai_agent::BROWSER_FILL_PROVIDER_ID,
            CapabilityEffect::InputFallback,
            serde_json::json!({"page": page, "fields": fields}),
        );
        let fill_dto = browser_action_confirmation::project(&fill_item).unwrap();
        assert_eq!(fill_dto.action, "fill_form");
        assert_eq!(fill_dto.elements.len(), 8);
        assert_eq!(fill_dto.omitted_element_count, 2);
        assert_eq!(fill_dto.elements[0].role, "textbox");
        assert_eq!(fill_dto.elements[0].accessible_name, "Field 0");
        assert!(
            !serde_json::to_string(&fill_dto)
                .unwrap()
                .contains("SECRET_FORM_VALUE")
        );

        // 4. upload_file
        let file_ref = ObjectRef {
            token: "file-tok".into(),
            snapshot_id: "snap-1".into(),
            object_kind: ObjectKind::File,
        };
        let upload_item = make_item(
            "browser_upload_file",
            ai_agent::BROWSER_UPLOAD_PROVIDER_ID,
            CapabilityEffect::InputFallback,
            serde_json::json!({
                "page": page,
                "element": make_el(1, BrowserElementRole::Generic, "Attachment"),
                "file": file_ref,
                "file_name": "report.pdf",
                "media_type": "application/pdf",
                "size_bytes": 2048,
                "digest_sha256": null,
                "source_message_id": "msg-1"
            }),
        );
        let upload_dto = browser_action_confirmation::project(&upload_item).unwrap();
        assert_eq!(upload_dto.action, "upload_file");
        assert_eq!(upload_dto.file_name.as_deref(), Some("report.pdf"));
        assert_eq!(upload_dto.file_size_bytes, Some(2048));
        assert_eq!(upload_dto.elements.len(), 1);

        // 5. activate_element
        let activate_item = make_item(
            "browser_activate_element",
            ai_agent::BROWSER_ACTIVATE_PROVIDER_ID,
            CapabilityEffect::InputFallback,
            serde_json::json!({
                "page": page,
                "element": make_el(2, BrowserElementRole::Button, "Submit"),
            }),
        );
        let activate_dto = browser_action_confirmation::project(&activate_item).unwrap();
        assert_eq!(activate_dto.action, "activate_element");
        assert_eq!(activate_dto.elements[0].role, "button");
        assert_eq!(activate_dto.elements[0].accessible_name, "Submit");
    }

    #[test]
    fn thousand_message_snapshot_pages_are_stable_and_bounded() {
        let messages = (0..1_000)
            .map(|index| {
                ChatMessage::text(
                    format!("message-{index:04}"),
                    desk_diagnose_core::chat::ChatRole::User,
                    format!("text-{index}"),
                )
            })
            .collect::<Vec<_>>();
        let mut before = None;
        let mut recovered = Vec::new();
        loop {
            let projection = project_snapshot_message_page(
                messages.clone(),
                before.as_deref(),
                None,
                PAGE_BYTES,
            )
            .unwrap();
            assert!(projection.messages.len() <= MAX_SNAPSHOT_MESSAGE_PAGE_SIZE);
            assert!(serde_json::to_vec(&projection.messages).unwrap().len() <= PAGE_BYTES);
            recovered.splice(
                0..0,
                projection.messages.iter().map(|message| message.id.clone()),
            );
            if !projection.page.has_more {
                break;
            }
            before = projection.page.next_before_message_id;
        }
        assert_eq!(recovered.len(), 1_000);
        assert_eq!(recovered.first().map(String::as_str), Some("message-0000"));
        assert_eq!(recovered.last().map(String::as_str), Some("message-0999"));
        assert!(project_snapshot_message_page(Vec::new(), None, Some(101), PAGE_BYTES).is_err());
    }
}

#[cfg(test)]
mod scheduled_query_tests {
    use super::*;
    #[test]
    fn personal_snapshot_accepts_a_valid_intent_without_a_connection() {
        let query: AiAgentSessionQuery =
            serde_json::from_value(serde_json::json!({"conversation":" personal-thread "}))
                .unwrap();
        assert_eq!(
            query.snapshot_selection().unwrap(),
            AiAgentSnapshotSelection::PersonalIntent {
                conversation: "personal-thread"
            }
        );
        let invalid: AiAgentSessionQuery =
            serde_json::from_value(serde_json::json!({"conversation":"invalid intent"})).unwrap();
        assert!(invalid.snapshot_selection().is_err());
    }
    #[test]
    fn scheduled_selector_is_complete_and_excludes_other_selectors() {
        let valid = serde_json::json!({"scheduled_task":"task", "scheduled_run":"run"});
        let query: AiAgentSessionQuery = serde_json::from_value(valid.clone()).unwrap();
        assert_eq!(
            query.snapshot_selection().unwrap(),
            AiAgentSnapshotSelection::Scheduled {
                task: "task",
                run: "run"
            }
        );
        for key in ["connection", "conversation", "session"] {
            let mut mixed = valid.clone();
            mixed[key] = serde_json::json!("");
            let query: AiAgentSessionQuery = serde_json::from_value(mixed).unwrap();
            assert!(query.snapshot_selection().is_err());
        }
        for key in ["scheduled_task", "scheduled_run"] {
            let mut partial = valid.clone();
            partial.as_object_mut().unwrap().remove(key);
            let query: AiAgentSessionQuery = serde_json::from_value(partial).unwrap();
            assert!(query.snapshot_selection().is_err());
        }
        let query: AiAgentSessionQuery =
            serde_json::from_value(serde_json::json!({"connection":"host", "conversation":"chat"}))
                .unwrap();
        assert_eq!(
            query.snapshot_selection().unwrap(),
            AiAgentSnapshotSelection::DeviceIntent {
                connection: "host",
                conversation: "chat"
            }
        );
    }

    #[test]
    fn saved_snapshot_selection_uses_the_session_even_with_a_device_selected() {
        let query: AiAgentSessionQuery = serde_json::from_value(serde_json::json!({
            "session": "saved-session", "connection": "another-device", "conversation": "chat"
        }))
        .unwrap();
        assert_eq!(
            query.snapshot_selection().unwrap(),
            AiAgentSnapshotSelection::Saved {
                session: "saved-session"
            }
        );
    }
}

#[cfg(test)]
mod command_task_projection_tests {
    use super::*;
    use desk_agent_protocol::{AgentError, AgentErrorKind, AgentOutcome};

    #[test]
    fn command_projection_preserves_terminal_failure_and_bounds_unicode_output() {
        let task = CommandTaskDto::project(
            "device".into(),
            "task".into(),
            "call".into(),
            "generation".into(),
            "done",
            "2026-09-08T00:00:00Z".into(),
            Some(AgentOutcome::Err(AgentError {
                kind: AgentErrorKind::Cancelled,
                message: "取消".repeat(20_000),
                retryable: false,
                safe_for_model: true,
                error_code: None,
            })),
        );
        assert!(matches!(task.state, BackgroundTaskStateDto::Cancelled));
        assert!(task.result_truncated);
        assert!(task.result.as_ref().unwrap().len() <= 16 * 1024);
        assert_eq!(task.execution_generation, "generation");
    }

    #[test]
    fn execution_receipt_is_not_automatically_a_success() {
        for (started, exit_code, expected) in [
            (true, None, BackgroundTaskStateDto::OutcomeUnknown),
            (false, None, BackgroundTaskStateDto::Failed),
            (true, Some(3), BackgroundTaskStateDto::Failed),
        ] {
            let receipt = desk_agent_protocol::ExecOutput {
                started,
                exit_code,
                termination_signal: None,
                failure: Some(AgentError {
                    kind: AgentErrorKind::Internal,
                    message: "native failure".into(),
                    retryable: false,
                    safe_for_model: true,
                    error_code: None,
                }),
                diagnostics: vec![],
                streams: desk_agent_protocol::ExecOutputStreams::Split {
                    stdout: "retained".into(),
                    stderr: "".into(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    stdout_total_bytes: 0,
                    stderr_total_bytes: 0,
                },
                duration_ms: 1,
                redactions: vec![],
                file_changes: None,
            };
            let task = CommandTaskDto::project(
                "device".into(),
                "task".into(),
                "call".into(),
                "generation".into(),
                "done",
                "now".into(),
                Some(AgentOutcome::Ok(
                    desk_agent_protocol::OperationOutput::Exec(receipt),
                )),
            );
            assert_eq!(
                std::mem::discriminant(&task.state),
                std::mem::discriminant(&expected)
            );
            assert!(task.result.unwrap().contains("retained"));
        }
    }
    #[test]
    fn missing_or_invalid_result_is_unknown_not_success() {
        let task = CommandTaskDto::project(
            "device".into(),
            "task".into(),
            "call".into(),
            "generation".into(),
            "done",
            "now".into(),
            None,
        );
        assert!(matches!(task.state, BackgroundTaskStateDto::OutcomeUnknown));
        assert!(task.result.is_none());
    }
}

#[cfg(test)]
mod reasoning_display_tests {
    use super::*;
    #[test]
    fn reasoning_display_never_makes_an_existing_answer_unreadable() {
        let original = "x".repeat(PAGE_BYTES - 1024);
        let mut message = ChatMessage::text(
            "answer",
            desk_diagnose_core::chat::ChatRole::Assistant,
            original.clone(),
        );
        message.reasoning = Some("思考".repeat(10_000));
        let page = project_snapshot_message_page(vec![message], None, None, PAGE_BYTES).unwrap();
        assert_eq!(page.messages[0].text, original);
        assert_eq!(
            page.messages[0].reasoning.as_deref(),
            Some("思考".repeat(10_000).as_str())
        );
        assert!(serde_json::to_vec(&page.messages).unwrap().len() > PAGE_BYTES);
    }

    #[test]
    fn reasoning_display_projects_reviewed_text_and_never_opaque_replay() {
        use desk_diagnose_core::chat::ChatRole;
        use desk_diagnose_core::replay::{
            ProviderReplayEnvelope, ReplayCodec, ReplayDisposition, SourceContextKey,
        };
        let mut message = ChatMessage::text("answer", ChatRole::Assistant, "answer");
        message.reasoning = Some("reviewed text".into());
        message.replay_disposition = Some(ReplayDisposition::Present {
            envelope: ProviderReplayEnvelope::new(
                ReplayCodec::AnthropicContentBlocks,
                SourceContextKey::derive(
                    desk_diagnose_core::model_profile::WireProtocol::AnthropicMessages,
                    "connection",
                    "model",
                    "model",
                ),
                serde_json::json!([{"type":"redacted_thinking", "data":"opaque-secret"}]),
            ),
        });
        let value = serde_json::to_value(SnapshotMessageDto::from(message)).unwrap();
        // Clients select model replies by this wire role; it is the model
        // protocol's role name, not the product name.
        assert_eq!(value["role"], "assistant");
        assert_eq!(value["reasoning"], "reviewed text");
        assert!(!value.to_string().contains("opaque-secret"));
        let mut user = ChatMessage::text("user", ChatRole::User, "question");
        user.reasoning = Some("not agent content".into());
        assert!(SnapshotMessageDto::from(user).reasoning.is_none());
    }

    #[test]
    fn tool_completion_outcome_is_projected_without_inferencing_from_output() {
        let mut completed = ChatMessage::tool_result("result", "call", "opaque result");
        use desk_agent_protocol::agent_event::{ToolAuthority, ToolAuthorization, ToolStatus};
        completed.tool_ok = Some(true);
        completed.tool_status = Some(ToolStatus::Running);
        completed.authorization = Some(ToolAuthorization {
            authority: ToolAuthority::CommandTemplate,
            concrete_call_reviewed: false,
        });
        let projected = SnapshotMessageDto::from(completed);
        assert_eq!(projected.tool_ok, Some(true));
        let wire = serde_json::to_value(projected).unwrap();
        assert_eq!(wire["toolOk"], true);
        assert_eq!(wire["toolStatus"], "running");
        assert_eq!(wire["authorization"]["authority"], "command_template");
        assert_eq!(wire["authorization"]["concrete_call_reviewed"], false);

        let old = SnapshotMessageDto::from(ChatMessage::tool_result(
            "old-result",
            "old-call",
            "opaque result",
        ));
        assert!(old.tool_ok.is_none());
        assert!(serde_json::to_value(old).unwrap().get("toolOk").is_none());
    }
}

/// Opaque conversation id is a selector, never access authority.
#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
pub struct AgentImageQuery {
    pub session: String,
    pub attachment: Option<String>,
    pub before: Option<String>,
}

/// Selects the conversation whose owner secrets are listed.
#[derive(Debug, serde::Deserialize, utoipa::ToSchema, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AgentSecretQuery {
    pub session_id: String,
}

/// One secret the owner entered in a conversation; never its value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AgentSecretView {
    pub secret_ref: String,
    pub kind: String,
    /// Unix milliseconds.
    pub created_at: i64,
}

/// Delete one secret of a conversation; its placeholder stops working.
#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DeleteAgentSecret {
    pub session_id: String,
    pub secret_ref: String,
}

/// Raw image response; the HTTP body contains bytes rather than a JSON array.
#[derive(utoipa::ToSchema)]
#[schema(value_type = String, format = Binary)]
pub struct AgentImageBytes(pub Vec<u8>);

#[cfg(test)]
mod goal_time_contract_tests {
    use super::*;
    use desk_diagnose_core::goal::{GoalLimits, GoalModelBinding, GoalOpening, GoalRun};

    #[test]
    fn finite_and_unlimited_goal_snapshots_match_the_mobile_contract() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/goal_time_contract.json"))
                .unwrap();
        for unlimited in [false, true] {
            let limits = if unlimited {
                GoalLimits {
                    active_time_ms: u64::MAX,
                    model_tokens: u64::MAX,
                    model_calls: u32::MAX,
                    tool_calls: u32::MAX,
                    slices: u32::MAX,
                    stalled_slices: u32::MAX,
                }
            } else {
                GoalLimits {
                    active_time_ms: 60000,
                    model_tokens: 1000,
                    model_calls: 10,
                    tool_calls: 20,
                    slices: 3,
                    stalled_slices: 2,
                }
            };
            let mut goal = GoalRun::new(
                "goal".into(),
                "run".into(),
                "owner".into(),
                desk_diagnose_core::dynamic_run::AgentInputTarget::fixed("device".into()),
                "device".into(),
                "Verify recovery".into(),
                "message".into(),
                GoalOpening::OwnerRequest,
                GoalModelBinding {
                    connection_id: "gateway".into(),
                    connection_revision: 1,
                    profile_revision: 1,
                    model_id: "model".into(),
                },
                1,
                1000,
                limits,
            )
            .unwrap();
            if !unlimited {
                goal.deadline_unix_ms = 86401000;
            }
            let value = serde_json::to_value(AiAgentGoalDto::from(&goal)).unwrap();
            assert_eq!(
                value,
                fixture[if unlimited { "unlimited" } else { "finite" }]
            );
            let attention =
                AiAgentAttentionItemDto::from_goal(&goal, AiAgentAttentionReason::GoalBudget);
            assert_eq!(attention.deadline_unix_ms, (!unlimited).then_some(86401000));
            if unlimited {
                assert!(AiAgentAttentionItemDto::for_goal(&goal, 1000).is_empty());
            }
        }
    }
}

#[cfg(test)]
mod source_window_tests {
    use super::*;
    use desk_diagnose_core::chat::{ChatRole, ToolCall};

    #[test]
    fn one_original_answer_keeps_every_citation_when_it_exceeds_the_page_target() {
        use desk_diagnose_core::{
            ai_agent::{citation::AnswerCitations, seam::AgentReadRoot},
            native_ids,
        };
        let text = "x".repeat(PAGE_BYTES - 300);
        let page = project_snapshot_message_page(
            vec![ChatMessage::text("answer", ChatRole::Assistant, &text)],
            None,
            None,
            PAGE_BYTES,
        )
        .unwrap();
        let roots = (0..20)
            .map(|value| AgentReadRoot {
                source_id: native_ids::fixture_source_id(&value),
                source_revision: 1,
            })
            .collect::<Vec<_>>();
        let citations = roots
            .iter()
            .map(
                |root| desk_agent_protocol::ai_agent::source::AgentCitation {
                    answer_message_id: "answer".into(),
                    answer_revision: 1,
                    source_id: root.source_id.clone(),
                    source_revision: 1,
                    source_device: None,
                },
            )
            .collect::<Vec<_>>();
        let expected = citations.len();
        let page = page
            .with_citations(
                std::collections::BTreeMap::from([(
                    "answer".into(),
                    AnswerCitations {
                        citations,
                        incomplete: false,
                    },
                )]),
                PAGE_BYTES,
                None,
            )
            .unwrap();
        assert_eq!(page.messages.len(), 1);
        assert_eq!(page.messages[0].text, text);
        assert_eq!(page.messages[0].citations.len(), expected);
        assert!(!page.messages[0].citations_incomplete);
        assert!(serde_json::to_vec(&page.messages).unwrap().len() > PAGE_BYTES);
    }

    #[test]
    fn source_window_locates_old_messages_and_keeps_the_original_older_cursor() {
        let messages = (0..1000)
            .map(|index| {
                ChatMessage::text(
                    format!("message-{index:04}"),
                    ChatRole::User,
                    format!("原文 {index}"),
                )
            })
            .collect();
        let page = project_snapshot_message_window(
            messages,
            None,
            Some("message-0500"),
            Some(10),
            PAGE_BYTES,
        )
        .unwrap();
        assert_eq!(page.messages.len(), 10);
        assert_eq!(page.messages.first().unwrap().id, "message-0496");
        assert_eq!(page.messages.last().unwrap().id, "message-0505");
        assert_eq!(page.messages[4].text, "原文 500");
        assert!(page.page.has_more);
        assert_eq!(
            page.page.next_before_message_id.as_deref(),
            Some("message-0496")
        );
    }

    #[test]
    fn source_window_keeps_the_complete_native_group_and_rejects_bad_selectors() {
        let messages = vec![
            ChatMessage::text("input", ChatRole::User, "original requirement"),
            ChatMessage::agent_tool_calls(
                "producer",
                "",
                vec![
                    ToolCall {
                        id: "native-call".into(),
                        name: "system_read_info".into(),
                        arguments_json: "{}".into(),
                    }
                    .to_ref(),
                ],
            ),
            ChatMessage::tool_result("native-result", "native-call", "original native result"),
            ChatMessage::text("answer", ChatRole::Assistant, "later answer"),
        ];
        let page = project_snapshot_message_window(
            messages.clone(),
            None,
            Some("native-result"),
            Some(3),
            PAGE_BYTES,
        )
        .unwrap();
        assert_eq!(
            page.messages
                .iter()
                .map(|message| message.id.as_str())
                .collect::<Vec<_>>(),
            ["producer", "native-result", "answer"]
        );
        assert_eq!(
            page.page.next_before_message_id.as_deref(),
            Some("producer")
        );
        assert!(
            project_snapshot_message_window(
                messages.clone(),
                Some("input"),
                Some("native-result"),
                None,
                PAGE_BYTES
            )
            .is_err()
        );
        assert!(
            project_snapshot_message_window(
                messages.clone(),
                None,
                Some("native-result"),
                Some(1),
                PAGE_BYTES
            )
            .is_err()
        );
        assert!(
            project_snapshot_message_window(
                messages.clone(),
                None,
                Some("unknown"),
                None,
                PAGE_BYTES
            )
            .is_err()
        );
        assert!(
            project_snapshot_message_window(messages, None, Some(""), None, PAGE_BYTES).is_err()
        );
    }

    #[test]
    fn oversized_following_content_cannot_displace_the_requested_source() {
        let messages = vec![
            ChatMessage::text("source", ChatRole::Assistant, "requested original"),
            ChatMessage::text("large", ChatRole::User, "x".repeat(PAGE_BYTES + 1)),
        ];
        let page =
            project_snapshot_message_window(messages, None, Some("source"), Some(10), PAGE_BYTES)
                .unwrap();
        assert_eq!(page.messages.len(), 1);
        assert_eq!(page.messages[0].id, "source");
        assert!(!page.page.has_more);
    }
}

#[cfg(test)]
mod configured_page_budget_tests {
    use super::*;
    use desk_diagnose_core::ai_agent::citation::AnswerCitations;
    use desk_diagnose_core::chat::{ChatRole, ToolCall};

    fn messages() -> Vec<ChatMessage> {
        let mut producer = ChatMessage::text("producer", ChatRole::Assistant, "working");
        producer.tool_calls = vec![
            ToolCall {
                id: "tool-call".into(),
                name: "read".into(),
                arguments_json: "{}".into(),
            }
            .to_ref(),
        ];
        let mut output = ChatMessage::text("output", ChatRole::Tool, "原文".repeat(60000));
        output.tool_call_id = Some("tool-call".into());
        vec![
            ChatMessage::text("earlier", ChatRole::User, "earlier input"),
            producer,
            output,
        ]
    }

    #[test]
    fn one_large_native_group_is_whole_and_previous_pages_make_progress() {
        let original = messages();
        let page = project_snapshot_message_page(original.clone(), None, None, 1024).unwrap();
        assert_eq!(
            page.messages
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            ["producer", "output"]
        );
        assert_eq!(page.messages[1].text, original[2].text);
        assert_eq!(
            page.page.next_before_message_id.as_deref(),
            Some("producer")
        );
        let previous =
            project_snapshot_message_page(original, Some("producer"), None, 1024).unwrap();
        assert_eq!(previous.messages[0].id, "earlier");
        assert!(!previous.page.has_more);
    }

    #[test]
    fn b5_device_display_names_apply_before_pagination_and_window_sizing() {
        let long_name = "Production-MacBook-".repeat(20);
        let mut aliases = std::collections::BTreeMap::new();
        aliases.insert("pub-1".into(), "dev1".into());
        aliases.insert("pub-removed".into(), "dev2".into());
        let mut names = std::collections::BTreeMap::new();
        names.insert("pub-1".into(), long_name.clone());

        let mut msg1 = ChatMessage::text("m1", ChatRole::Assistant, "first");
        msg1.tool_calls = vec![
            ToolCall {
                id: "c1".into(),
                name: "system_read_info".into(),
                arguments_json: r#"{"target_ref":"pub-1"}"#.into(),
            }
            .to_ref(),
        ];
        msg1.normalized_inputs.insert(
            "c1".into(),
            desk_diagnose_core::model_input::lenient::NormalizedInput {
                original: r#"{"target_ref":"dev1"}"#.into(),
                notice: String::new(),
            },
        );
        let mut msg2 = ChatMessage::text("m2", ChatRole::Assistant, "second");
        msg2.tool_calls = vec![
            ToolCall {
                id: "c2".into(),
                name: "subagent_manage".into(),
                arguments_json: r#"{"device_refs":["pub-1","pub-removed"]}"#.into(),
            }
            .to_ref(),
        ];
        msg2.normalized_inputs.insert(
            "c2".into(),
            desk_diagnose_core::model_input::lenient::NormalizedInput {
                original: r#"{"device_refs":["dev1","dev2"]}"#.into(),
                notice: String::new(),
            },
        );

        let display = SnapshotDeviceDisplay {
            aliases: Some(&aliases),
            names: Some(&names),
            owner_uploads: None,
            device_uploads: None,
        };
        // Tight page budget fits only one formatted message because long_name expanded before sizing.
        let tight = project_snapshot_message_page_with_devices(
            vec![msg1.clone(), msg2.clone()],
            None,
            None,
            long_name.len() + 260,
            display,
        )
        .unwrap();
        assert_eq!(tight.messages.len(), 1);
        assert_eq!(tight.messages[0].id, "m2");
        let args2: serde_json::Value =
            serde_json::from_str(&tight.messages[0].tool_calls[0].arguments_json).unwrap();
        assert_eq!(
            args2["device_refs"],
            serde_json::json!([long_name, "未知设备（dev2）"])
        );

        // Locate window also formats device names.
        let window = project_snapshot_message_window_with_devices(
            vec![msg1, msg2],
            None,
            Some("m1"),
            Some(10),
            8192,
            display,
        )
        .unwrap();
        let args1: serde_json::Value =
            serde_json::from_str(&window.messages[0].tool_calls[0].arguments_json).unwrap();
        assert_eq!(args1["target_ref"], long_name);
    }

    #[test]
    fn citations_page_whole_neighbors_without_removing_the_requested_source_group() {
        let original = vec![
            ChatMessage::text("older", ChatRole::User, "older"),
            ChatMessage::text("anchor", ChatRole::Assistant, "source"),
            ChatMessage::text("following", ChatRole::User, "later"),
        ];
        let page =
            project_snapshot_message_window(original, None, Some("anchor"), None, 4096).unwrap();
        let citation = desk_agent_protocol::ai_agent::source::AgentCitation {
            answer_message_id: "anchor".into(),
            answer_revision: 1,
            source_id: "source".repeat(500),
            source_revision: 1,
            source_device: None,
        };
        let page = page
            .with_citations(
                std::collections::BTreeMap::from([(
                    "anchor".into(),
                    AnswerCitations {
                        citations: vec![citation],
                        incomplete: false,
                    },
                )]),
                512,
                Some("anchor"),
            )
            .unwrap();
        assert_eq!(page.messages.len(), 1);
        assert_eq!(page.messages[0].id, "anchor");
        assert_eq!(page.messages[0].citations.len(), 1);
        assert!(!page.messages[0].citations_incomplete);
        assert_eq!(page.page.next_before_message_id.as_deref(), Some("anchor"));
    }

    #[test]
    fn a_nondefault_page_target_changes_paging_without_truncating_answers() {
        let original = (0..6)
            .map(|i| {
                ChatMessage::text(
                    format!("message-{i}"),
                    ChatRole::Assistant,
                    "x".repeat(2000),
                )
            })
            .collect::<Vec<_>>();
        let small = project_snapshot_message_page(original.clone(), None, None, 5000).unwrap();
        let large = project_snapshot_message_page(original, None, None, 20000).unwrap();
        assert_eq!(small.messages.len(), 2);
        assert_eq!(large.messages.len(), 6);
        assert!(small.messages.iter().all(|m| m.text.len() == 2000));
        assert!(small.page.has_more);
    }
}

#[cfg(test)]
mod command_snapshot_card_tests {
    use super::*;
    use desk_agent_protocol::capability_provider::CapabilityEffect;
    use desk_agent_protocol::computer_use::{ObjectKind, ObjectRef};
    use desk_agent_protocol::exec::ExecSnapshotRootKind;
    use desk_diagnose_core::dynamic_run::{
        GrantRequestItem, PermissionRequest, PermissionRequestState,
    };
    use desk_diagnose_core::file_scope::{TrustedDirectoryGrant, TrustedDirectoryGrants};
    use sha2::{Digest, Sha256};

    fn directory() -> ObjectRef {
        ObjectRef {
            token: "dir".into(),
            snapshot_id: "gen".into(),
            object_kind: ObjectKind::Directory,
        }
    }

    fn request(item: GrantRequestItem) -> PermissionRequest {
        PermissionRequest {
            schema_version: desk_diagnose_core::dynamic_run::PERMISSION_REQUEST_SCHEMA_VERSION,
            request_id: "request".into(),
            input_revision: 1,
            state: PermissionRequestState::Pending,
            items: vec![item],
            created_at: "2026-11-16T00:00:00Z".into(),
            input_source: None,
            group: None,
        }
    }

    fn item(tool: &str, provider: &str, canonical: String) -> GrantRequestItem {
        GrantRequestItem {
            item_id: "item".into(),
            provider_id: provider.into(),
            tool_name: tool.into(),
            expected_effect: CapabilityEffect::WriteArtifact,
            resource_scope: vec![],
            operation_scope: vec![],
            export_destinations: vec![],
            canonical_input_digest_sha256: Some(format!(
                "{:x}",
                Sha256::digest(canonical.as_bytes())
            )),
            canonical_input_json: Some(canonical),
            command_confirmation: None,
            selected_device_target: None,
            launch_confirmation: None,
            skill_materialize_confirmation: None,
            suggested_max_uses: 1,
            reason: "requested".into(),
        }
    }

    #[test]
    fn only_owner_review_includes_exact_artifact_input_and_bounded_sample() {
        use desk_diagnose_core::ai_agent::*;
        let input = serde_json::json!({"file_name":"summary.xlsx", "table":{
            "columns":["code","total","note","extra","hidden"],
            "rows":vec![serde_json::json!(["001",{"decimal":"12.50"},null,"例".repeat(100),9]);5],
        }})
        .to_string();
        for (tool, provider) in [
            ("spreadsheet_create_file", SPREADSHEET_ARTIFACT_PROVIDER_ID),
            ("document_create_report", WORD_DOCUMENT_PROVIDER_ID),
        ] {
            let make = || request(item(tool, provider, input.clone()));
            assert!(
                PermissionRequestDto::from(make()).items[0]
                    .table_confirmation
                    .is_none()
            );
            let dto = PermissionRequestDto::with_file_evidence(make(), "run", &[]);
            let card = dto.items[0].table_confirmation.as_ref().unwrap();
            assert_eq!(card.input_json, input);
            assert_eq!((card.columns, card.rows), (Some(5), Some(5)));
            assert_eq!(card.sample.len(), 4);
            assert_eq!(card.sample[0], ["code", "total", "note", "extra"]);
            assert_eq!(&card.sample[1][..3], ["001", "12.50", ""]);
            assert_eq!(card.sample[1][3].chars().count(), 64);
        }
        // Preview-based spreadsheet creation backfills columns/rows/sample when
        // the matching spreadsheet_preview_merge tool result is in messages.
        let preview_input = serde_json::json!({
            "file_name": "formula.xlsx",
            "preview_id": "prev-1",
            "formula_cell": {
                "target_cell": "Merged!C2",
                "formula": "=SUM(Merged!A2:B2)",
                "locale": "en-US-a1"
            }
        })
        .to_string();
        let owner_msg = desk_diagnose_core::model_message_labels::model_bound_user_message(
            "owner-1".into(),
            "Create merged formula workbook".into(),
            desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                connection_id: "model".into(),
                connection_revision: 1,
                model_id: "model".into(),
                profile_revision: 1,
            },
        )
        .unwrap();
        let preview_body = serde_json::json!({
            "preview_id": "prev-1",
            "columns": ["item", "a", "b"],
            "rows": [["x", "1", "2"], ["y", "3", "4"]],
        })
        .to_string();
        let mut preview_msg =
            ChatMessage::tool_result("preview-msg", "preview-call", preview_body.clone());
        preview_msg.tool_ok = Some(true);
        preview_msg.data_envelope = desk_diagnose_core::model_message_labels::named_envelope(
            &desk_diagnose_core::model_content::ModelContent::builder()
                .unverified(&desk_diagnose_core::model_content::Unverified::new(
                    &preview_body,
                ))
                .build(),
            owner_msg.data_envelope.as_ref(),
            "preview-call",
            desk_agent_protocol::tool_names::SPREADSHEET_PREVIEW_MERGE,
            false,
        )
        .unwrap();
        let resolved_dto = PermissionRequestDto::with_file_evidence(
            request(item(
                "spreadsheet_create_file",
                SPREADSHEET_ARTIFACT_PROVIDER_ID,
                preview_input.clone(),
            )),
            "run",
            &[owner_msg, preview_msg],
        );
        let resolved_card = resolved_dto.items[0].table_confirmation.as_ref().unwrap();
        assert_eq!(resolved_card.preview_id.as_deref(), Some("prev-1"));
        assert_eq!(
            (resolved_card.columns, resolved_card.rows),
            (Some(3), Some(2))
        );
        assert_eq!(resolved_card.sample.len(), 3);
        assert_eq!(resolved_card.sample[0], ["item", "a", "b"]);
        assert_eq!(resolved_card.sample[1], ["x", "1", "2"]);

        // When the preview message is truncated/missing, return None for
        // columns/rows instead of fabricating zeros.
        let preview_dto = PermissionRequestDto::with_file_evidence(
            request(item(
                "spreadsheet_create_file",
                SPREADSHEET_ARTIFACT_PROVIDER_ID,
                preview_input.clone(),
            )),
            "run",
            &[],
        );
        let preview_card = preview_dto.items[0].table_confirmation.as_ref().unwrap();
        assert_eq!(preview_card.preview_id.as_deref(), Some("prev-1"));
        assert_eq!((preview_card.columns, preview_card.rows), (None, None));
        assert!(preview_card.sample.is_empty());
        assert_eq!(
            preview_card
                .formula_cell
                .as_ref()
                .map(|c| c.target_cell.as_str()),
            Some("Merged!C2")
        );
        assert_eq!(preview_card.input_json, preview_input);
        for (parent, path) in [("/work", "/work/new"), (r"C:\work", r"C:\work\new")] {
            let make = || {
                request(item(
                    "directory_create",
                    WORK_DIRECTORY_PROVIDER_ID,
                    serde_json::json!({"parent_path":parent,"name":"new","purpose":"reports"})
                        .to_string(),
                ))
            };
            assert!(
                PermissionRequestDto::from(make()).items[0]
                    .work_directory_confirmation
                    .is_none()
            );
            let dto = PermissionRequestDto::with_file_evidence(make(), "run", &[]);
            let card = dto.items[0].work_directory_confirmation.as_ref().unwrap();
            assert_eq!(card.path, path);
            assert_eq!(card.purpose, "reports");
        }
    }

    #[test]
    fn command_card_shows_the_best_effort_snapshot() {
        let mut policy = desk_diagnose_core::command_confirmation::test_policy();
        policy.directory_grants = TrustedDirectoryGrants::for_test(
            "device-1",
            vec![TrustedDirectoryGrant {
                directory_request_id: "r1".into(),
                canonical_path: "/work/repo".into(),
                directory: directory(),
            }],
        );
        let canonical =
            r#"{"command":"make fmt","schema_version":2,"shell":"bash","timeout_ms":30000}"#;
        let confirmation = policy.prepare(canonical, 1).unwrap();
        let mut command = item(
            desk_agent_protocol::tool_names::COMMAND_RUN,
            desk_diagnose_core::ai_agent::SYSTEM_COMMAND_PROVIDER_ID,
            canonical.into(),
        );
        command.expected_effect = CapabilityEffect::RunCommand;
        command.resource_scope = confirmation.resource_scope().unwrap();
        command.command_confirmation = Some(confirmation);
        let dto = PermissionRequestDto::with_file_evidence(request(command), "run", &[]);
        let snapshot = dto.items[0]
            .command_confirmation
            .as_ref()
            .unwrap()
            .snapshot
            .as_ref()
            .unwrap();
        assert_eq!(snapshot.roots[0].kind, ExecSnapshotRootKind::Grant);
        assert_eq!(snapshot.roots[0].path, "/work/repo");
        assert_eq!(snapshot.max_files, 20_000);
        assert!(!snapshot.unprotected.is_empty());
        let json = serde_json::to_value(&dto).unwrap();
        assert_eq!(
            json["items"][0]["commandConfirmation"]["snapshot"]["roots"][0]["path"],
            "/work/repo"
        );
    }

    #[test]
    fn skill_materialize_confirmation_projects_summary_without_raw_bytes() {
        let mut entry = item(
            desk_diagnose_core::tool_names::SKILL_MATERIALIZE_BUNDLE,
            desk_diagnose_core::ai_agent::SKILL_BUNDLE_PROVIDER_ID,
            r#"{"directory_request_id":"dir1","include_assets":true,"paths":[],"skill_ref":"platform/brand-kit"}"#.into(),
        );
        entry.resource_scope = vec!["object:file_dir".into()];
        entry.operation_scope = vec!["write_artifact".into()];
        entry.suggested_max_uses = 1;
        entry.skill_materialize_confirmation = Some(
            desk_diagnose_core::skill_materialize::SkillMaterializeConfirmationBinding {
                skill_id: "sk-1".into(),
                confirmation:
                    desk_agent_protocol::computer_use::SkillBundleMaterializeConfirmationDto {
                        skill_name: "brand-kit".into(),
                        skill_version: 2,
                        target_directory_label: "/work/brand".into(),
                        include_assets: true,
                        bundle_sha256: "b".repeat(64),
                        file_count: 3,
                        asset_count: 1,
                        total_bytes: 2048,
                        sample_paths: vec!["SKILL.md".into(), "assets/font.ttf".into()],
                    },
            },
        );
        let dto = PermissionRequestDto::from(request(entry));
        let json = serde_json::to_value(&dto).unwrap();
        let conf = &json["items"][0]["skillMaterializeConfirmation"];
        assert_eq!(conf["skillName"], "brand-kit");
        assert_eq!(conf["skillVersion"], 2);
        assert_eq!(conf["targetDirectoryLabel"], "/work/brand");
        assert_eq!(conf["fileCount"], 3);
        assert_eq!(conf["assetCount"], 1);
    }

    #[test]
    fn command_card_shows_the_execution_mode_writable_locations_and_identity() {
        use desk_agent_protocol::exec::{
            ExecIdentity, ExecSandboxAttention, ExecSandboxImplicitWritable, ExecSandboxMode,
            ExecSandboxSupport, ExecSandboxUnsupportedReason,
        };
        use desk_diagnose_core::command_confirmation::DeviceExecSandbox;
        let card = |support, identity, os: &str, grants: bool, sandbox: &str| {
            let mut policy = desk_diagnose_core::command_confirmation::test_policy();
            policy.exec_sandbox = DeviceExecSandbox::for_test(support, identity, os);
            if grants {
                policy.directory_grants = TrustedDirectoryGrants::for_test(
                    "device-1",
                    vec![TrustedDirectoryGrant {
                        directory_request_id: "r1".into(),
                        canonical_path: "/work/repo".into(),
                        directory: directory(),
                    }],
                );
            }
            let canonical = format!(
                r#"{{"command":"make fmt","schema_version":2,"shell":"bash"{sandbox},"timeout_ms":30000}}"#
            );
            let confirmation = policy.prepare(&canonical, 1).unwrap();
            let mut command = item(
                desk_agent_protocol::tool_names::COMMAND_RUN,
                desk_diagnose_core::ai_agent::SYSTEM_COMMAND_PROVIDER_ID,
                canonical,
            );
            command.expected_effect = CapabilityEffect::RunCommand;
            command.resource_scope = confirmation.resource_scope().unwrap();
            command.command_confirmation = Some(confirmation);
            let dto = PermissionRequestDto::with_file_evidence(request(command), "run", &[]);
            serde_json::to_value(&dto).unwrap()["items"][0]["commandConfirmation"]["sandbox"]
                .clone()
        };
        let standard = ExecIdentity {
            elevated: false,
            system: false,
            root: false,
        };
        let admin = ExecIdentity {
            elevated: true,
            ..standard
        };
        // Sandboxed: write roots plus the platform's implicit locations.
        let sandboxed = card(ExecSandboxSupport::Supported, admin, "macos", true, "");
        assert_eq!(
            sandboxed,
            serde_json::json!({
                "mode": ExecSandboxMode::Sandboxed,
                "attention": ExecSandboxAttention::Sandboxed,
                "writableRoots": [{"kind":"grant","path":"/work/repo"}],
                "implicitWritable": [
                    ExecSandboxImplicitWritable::ExecTempDir,
                    ExecSandboxImplicitWritable::UserTempDir
                ],
                "identity": null
            })
        );
        let linux = card(
            ExecSandboxSupport::Supported,
            standard,
            "linux",
            false,
            r#","sandbox":true"#,
        );
        assert_eq!(linux["writableRoots"], serde_json::json!([]));
        assert_eq!(
            linux["implicitWritable"],
            serde_json::json!(["exec_temp_dir", "dev_shm"])
        );
        // Unrestricted with roots on an unsupported device: prominent and
        // the administrator identity is shown.
        let unsupported =
            ExecSandboxSupport::Unsupported(ExecSandboxUnsupportedReason::NotImplemented);
        let prominent = card(unsupported, admin, "windows", true, "");
        assert_eq!(prominent["mode"], "unrestricted");
        assert_eq!(prominent["attention"], "prominent");
        assert_eq!(prominent["writableRoots"], serde_json::json!([]));
        assert_eq!(prominent["implicitWritable"], serde_json::json!([]));
        assert_eq!(
            prominent["identity"],
            serde_json::json!({"elevated":true,"system":false,"root":false})
        );
        // Rootless omitted: neutral, and a standard user is not called out.
        let neutral = card(unsupported, standard, "windows", false, "");
        assert_eq!(neutral["attention"], "neutral");
        assert_eq!(neutral["identity"], serde_json::Value::Null);
    }

    #[test]
    fn evidence_summary_retains_only_verified_text_create_artifacts() {
        let media = "text/plain;charset=utf-8";
        let digest = "a".repeat(64);
        let artifact = serde_json::json!({
            "file":{"token":"file","snapshot_id":"snapshot","object_kind":"file"},
            "file_name":"notes.txt","size_bytes":1,"digest_sha256":digest,"media_type":media,
            "content":{"kind":"artifact","artifact_id":"file","sha256":digest,"size_bytes":1,"media_type":media}
        });
        let recovery = serde_json::json!({"recovery_id":"c".repeat(64), "created_at_unix_ms":1, "expires_at_unix_ms":2, "cleanup_pending":false});
        let source = desk_diagnose_core::model_message_labels::model_bound_user_message(
            "owner".into(),
            "Create a file".into(),
            desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                connection_id: "model".into(),
                connection_revision: 1,
                model_id: "model".into(),
                profile_revision: 1,
            },
        )
        .unwrap();
        let mut result = ChatMessage::tool_result("receipt", "create-call", "");
        result.data_envelope = source.data_envelope;
        for (state, file, count) in [
            ("verified", artifact.clone(), 1),
            ("outcome_unknown", artifact, 0),
            ("outcome_unknown", serde_json::Value::Null, 0),
        ] {
            result.text = serde_json::json!({"work_id":"w","action_request_id":"request","execution_generation":"generation",
                "result":state,"facts":[],"message":null,"output":{"kind":"text_create","value":{"artifact":file,"recovery":recovery}}}).to_string();
            let summary = build_evidence_summary(std::slice::from_ref(&result), &[]);
            assert_eq!(summary.artifacts.len(), count);
            if count > 0 {
                assert_eq!(summary.artifacts[0].file_name, "notes.txt");
            }
        }
    }

    #[test]
    fn restore_card_displays_each_root_and_actual_overwrite_action() {
        let target = directory();
        let file = ObjectRef {
            object_kind: ObjectKind::File,
            ..target.clone()
        };
        let entry = serde_json::json!({"root":{"kind":"grant", "directory_request_id":"directory-1","directory":target},
            "target":target, "authorization_source":"directory_grant","rel_path":"a","kind":"deleted",
            "before_sha256":"a".repeat(64), "after_sha256":null,
            "overwrite":{"read_call_id":"read","file":file,"sha256":"b".repeat(64)}});
        let mut second = entry.clone();
        second["root"]["directory_request_id"] = serde_json::json!("directory-2");
        second["root"]["directory"]["token"] = serde_json::json!("second-root");
        second["target"]["token"] = serde_json::json!("second-root");
        second["overwrite"] = serde_json::Value::Null;
        let canonical = serde_json::json!({"change":"c1","record":{"device":"device","recovery_id":"c".repeat(64),
            "source_result_call_id":"mutation","source_envelope_id":"source","grant_paths":{"directory-1":"/data/team","directory-2":"/data/archive"},"overwrite_sources":[{"read_message_id":"read-message","read_envelope_id":"read-envelope","conflict_message_id":"conflict-message","conflict_envelope_id":"conflict-envelope"}],"entries":[entry,second]}});
        let restore = item(
            desk_agent_protocol::tool_names::FILE_RESTORE_CHANGES,
            desk_diagnose_core::ai_agent::TEXT_FILE_PROVIDER_ID,
            canonical.to_string(),
        );
        let dto = PermissionRequestDto::with_file_evidence(request(restore), "run", &[]);
        let card = dto.items[0].restore_changes_confirmation.as_ref().unwrap();
        assert_eq!(card.file_count, 2);
        assert_eq!(card.files[0].path, card.files[1].path);
        assert_eq!(card.files[1].root_label, "/data/archive");
        let row = &card.files[0];
        assert_eq!(row.root_label, "/data/team");
        assert_eq!(row.action, "rewrite_previous");
        assert!(row.overwrite);
        assert_eq!(row.read_call_id.as_deref(), Some("read"));
        assert_eq!(row.expected_sha256, Some("b".repeat(64)));
    }

    #[test]
    fn restore_card_refuses_unfrozen_inputs() {
        let restore = item(
            desk_agent_protocol::tool_names::FILE_RESTORE_CHANGES,
            desk_diagnose_core::ai_agent::TEXT_FILE_PROVIDER_ID,
            r#"{"change":"c1"}"#.into(),
        );
        let dto = PermissionRequestDto::with_file_evidence(request(restore), "run", &[]);
        assert!(dto.items[0].restore_changes_confirmation.is_none());
    }
}

#[cfg(test)]
mod snapshot_section_tests {
    use super::*;

    fn snapshot(has_more: bool) -> AiAgentSessionSnapshotDto {
        AiAgentSessionSnapshotDto {
            temporary_conversation: Some(false),
            control_revision: 2,
            main_stopped: false,
            subagents: Default::default(),
            action_permission_reasons: BTreeMap::from([("work".into(), "why".into())]),
            device_aliases: BTreeMap::from([("dev1".into(), "device-1".into())]),
            file_scope: FileScopeDto::default(),
            decision_pause: None,
            terminal_error: None,
            goal: None,
            pending_goal_open_request: None,
            skill_proposals: Vec::new(),
            approval_delegation: None,
            approval_model_readiness: ApprovalModelReadinessDto {
                available: true,
                reason: None,
            },
            session_id: "session".into(),
            session_generation: 1,
            seq: 3,
            active: false,
            request_id: None,
            active_execution_generation: None,
            unresolved_outcome: None,
            latest_input_seq: 1,
            input_revision: 1,
            handled_input_seq: 1,
            steer_target: None,
            steering_members: Vec::new(),
            main_requests: Vec::new(),
            task_status_projection: None,
            permission_requests: Vec::new(),
            background_tasks: Vec::new(),
            command_tasks: Vec::new(),
            capability_grants: Vec::new(),
            evidence_counts: EvidenceCountsDto {
                nodes: 2,
                artifacts: 1,
            },
            section_digests: BTreeMap::new(),
            omitted_sections: Vec::new(),
            visual_evidence: Vec::new(),
            messages: Vec::new(),
            message_page: SnapshotMessagePageDto {
                has_more,
                next_before_message_id: None,
                limit: 100,
            },
            context_usage: None,
            context_notices: Vec::new(),
            context_attachments: Vec::new(),
            pending_safety_review: false,
            interactive_message_id: None,
            pending_safety_message_ids: Vec::new(),
            safety_retraction_revision: 0,
        }
    }

    fn known(full: &serde_json::Value) -> String {
        full["sectionDigests"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(name, digest)| format!("{name}:{}", digest.as_str().unwrap()))
            .collect::<Vec<_>>()
            .join(",")
    }

    #[test]
    fn a_full_read_carries_every_section_and_its_digest() {
        let complete = snapshot(false);
        let full = sectioned_snapshot(&complete, None).unwrap();
        let mut expected = serde_json::to_value(&complete).unwrap();
        expected["sectionDigests"] = full["sectionDigests"].clone();
        assert_eq!(full, expected);
        assert_eq!(full["omittedSections"], serde_json::json!([]));
        assert_eq!(full["sectionDigests"].as_object().unwrap().len(), 5);
        // An empty section is sent as an empty value, not left out.
        assert_eq!(full["commandTasks"], serde_json::json!([]));
        assert_eq!(
            full["deviceAliases"],
            serde_json::json!({"dev1": "device-1"})
        );
    }

    #[test]
    fn held_sections_are_left_out_and_restore_the_same_snapshot() {
        let complete = snapshot(false);
        let full = sectioned_snapshot(&complete, None).unwrap();
        let partial = sectioned_snapshot(&complete, Some(&known(&full))).unwrap();
        let omitted = partial["omittedSections"].as_array().unwrap();
        assert_eq!(omitted.len(), 5);
        for field in [
            "messages",
            "messagePage",
            "commandTasks",
            "permissionRequests",
            "capabilityGrants",
            "skillProposals",
        ] {
            assert!(partial.get(field).is_none(), "{field}");
        }
        assert_eq!(partial["seq"], 3);
        assert_eq!(partial["evidenceCounts"], full["evidenceCounts"]);
        assert_eq!(partial["sectionDigests"], full["sectionDigests"]);
        // Restoring the held sections gives back the full read.
        let mut restored = partial.clone();
        for field in [
            "messages",
            "messagePage",
            "commandTasks",
            "permissionRequests",
            "capabilityGrants",
            "skillProposals",
        ] {
            restored[field] = full[field].clone();
        }
        restored["omittedSections"] = serde_json::json!([]);
        assert_eq!(restored, full);
    }

    #[test]
    fn only_a_changed_section_is_sent_again() {
        let held = sectioned_snapshot(&snapshot(false), None).unwrap();
        let changed = sectioned_snapshot(&snapshot(true), Some(&known(&held))).unwrap();
        // The page cursor belongs to the messages section.
        assert_eq!(changed["messagePage"]["hasMore"], true);
        assert!(changed.get("messages").is_some());
        assert_eq!(
            changed["omittedSections"],
            serde_json::json!([
                "commandTasks",
                "permissionRequests",
                "capabilityGrants",
                "skillProposals"
            ])
        );
        assert_ne!(
            changed["sectionDigests"]["messages"],
            held["sectionDigests"]["messages"]
        );
    }

    #[test]
    fn unknown_or_malformed_held_sections_leave_nothing_out() {
        let complete = snapshot(false);
        for known in ["", "messages", "messages:zz,bogus:1,:", "commandTasks:"] {
            let value = sectioned_snapshot(&complete, Some(known)).unwrap();
            assert_eq!(value["omittedSections"], serde_json::json!([]), "{known}");
        }
    }

    #[test]
    fn snapshot_message_uploads_use_camel_case_and_count_toward_group_bytes() {
        let uploads = vec![
            desk_diagnose_core::session::OwnerUploadRef {
                attachment_id: "att-1".into(),
                message_id: "m1".into(),
                kind: desk_diagnose_core::conversation_attachment::ContentKind::Text,
                file_name: "a.log".into(),
                media_type: "text/plain".into(),
                size_bytes: 120,
                line_count: Some(5),
                width: None,
                height: None,
            },
            desk_diagnose_core::session::OwnerUploadRef {
                attachment_id: "att-2".into(),
                message_id: "m2".into(),
                kind: desk_diagnose_core::conversation_attachment::ContentKind::Image,
                file_name: "shot.png".into(),
                media_type: "image/png".into(),
                size_bytes: 240,
                line_count: None,
                width: Some(640),
                height: Some(480),
            },
        ];
        let device_uploads = vec![desk_diagnose_core::session::DeviceUploadRef {
            upload_id: "du-1".into(),
            message_id: "m2".into(),
            device_ref: "dev-pub-1".into(),
            directory_request_id: "dir-req-1".into(),
            file_name: "dump.tar.gz".into(),
            canonical_path: "/home/u/Downloads/lcxbox-agent-sessions/c1".into(),
            size_bytes: 1_048_576,
        }];
        let m1 = ChatMessage::text("m1", desk_diagnose_core::chat::ChatRole::User, "first");
        let m2 = ChatMessage::text("m2", desk_diagnose_core::chat::ChatRole::User, "second");
        let display = SnapshotDeviceDisplay {
            owner_uploads: Some(&uploads),
            device_uploads: Some(&device_uploads),
            ..Default::default()
        };
        let full = project_snapshot_message_page_with_devices(
            vec![m1.clone(), m2.clone()],
            None,
            None,
            8192,
            display,
        )
        .unwrap();
        assert_eq!(full.messages.len(), 2);
        let serialized = serde_json::to_value(&full.messages).unwrap();
        assert_eq!(serialized[0]["uploads"][0]["attachmentId"], "att-1");
        assert_eq!(serialized[0]["uploads"][0]["kind"], "text");
        assert_eq!(serialized[0]["uploads"][0]["fileName"], "a.log");
        assert_eq!(serialized[0]["uploads"][0]["mediaType"], "text/plain");
        assert_eq!(serialized[0]["uploads"][0]["sizeBytes"], 120);
        assert_eq!(serialized[0]["uploads"][0]["lineCount"], 5);
        assert_eq!(serialized[1]["uploads"][0]["attachmentId"], "att-2");
        assert_eq!(serialized[1]["uploads"][0]["kind"], "image");
        assert_eq!(serialized[1]["uploads"][0]["width"], 640);
        assert_eq!(serialized[1]["uploads"][0]["height"], 480);
        assert!(serialized[1]["uploads"][0].get("lineCount").is_none());
        assert_eq!(serialized[1]["deviceUploads"][0]["uploadId"], "du-1");
        assert_eq!(serialized[1]["deviceUploads"][0]["deviceRef"], "dev-pub-1");
        assert_eq!(serialized[1]["deviceUploads"][0]["fileName"], "dump.tar.gz");
        assert_eq!(serialized[1]["deviceUploads"][0]["sizeBytes"], 1_048_576);

        let single_budget = serde_json::to_vec(&full.messages[1..2]).unwrap().len() + 2;
        let tight = project_snapshot_message_page_with_devices(
            vec![m1, m2],
            None,
            None,
            single_budget,
            display,
        )
        .unwrap();
        assert_eq!(tight.messages.len(), 1);
        assert_eq!(tight.messages[0].id, "m2");
        assert!(tight.page.has_more);
    }

    #[test]
    fn snapshot_model_output_projects_only_divergent_text_and_affects_page_and_digests() {
        use desk_diagnose_core::chat::SentModelOutput;

        let mut projected = ChatMessage::tool_result("m-proj", "c-proj", "raw full payload");
        projected.sent_model_output = Some(SentModelOutput::Projected("compact model view".into()));
        let mut identical = ChatMessage::tool_result("m-ident", "c-ident", "same payload");
        identical.sent_model_output = Some(SentModelOutput::Identical);
        let unset = ChatMessage::tool_result("m-unset", "c-unset", "unsent payload");

        let proj_json = serde_json::to_value(SnapshotMessageDto::from(projected.clone())).unwrap();
        assert_eq!(proj_json["modelOutput"], "compact model view");
        assert_eq!(proj_json["text"], "raw full payload");

        let ident_json = serde_json::to_value(SnapshotMessageDto::from(identical.clone())).unwrap();
        assert!(ident_json.get("modelOutput").is_none());

        let unset_json = serde_json::to_value(SnapshotMessageDto::from(unset.clone())).unwrap();
        assert!(unset_json.get("modelOutput").is_none());

        let page_full = project_snapshot_message_page_with_devices(
            vec![unset.clone(), projected.clone()],
            None,
            None,
            8192,
            SnapshotDeviceDisplay::default(),
        )
        .unwrap();
        assert_eq!(page_full.messages.len(), 2);
        let single_budget = serde_json::to_vec(&page_full.messages[1..2]).unwrap().len() + 2;
        let page_tight = project_snapshot_message_page_with_devices(
            vec![unset, projected.clone()],
            None,
            None,
            single_budget,
            SnapshotDeviceDisplay::default(),
        )
        .unwrap();
        assert_eq!(page_tight.messages.len(), 1);
        assert_eq!(page_tight.messages[0].id, "m-proj");
        assert!(page_tight.page.has_more);

        let mut snap_a = snapshot(false);
        snap_a.messages = vec![SnapshotMessageDto::from(identical)];
        let mut snap_b = snapshot(false);
        snap_b.messages = vec![SnapshotMessageDto::from(projected)];
        let digests_a = sectioned_snapshot(&snap_a, None).unwrap();
        let digests_b = sectioned_snapshot(&snap_b, None).unwrap();
        assert_ne!(
            digests_a["sectionDigests"]["messages"],
            digests_b["sectionDigests"]["messages"]
        );
    }

    #[test]
    fn app_launch_projects_launch_confirmation_dto() {
        use desk_agent_protocol::application_launch::{
            ApplicationTarget, ApplicationTargetKind, LaunchApplicationRequest,
            ResolvedApplicationIdentity,
        };
        use desk_agent_protocol::capability_provider::CapabilityEffect;
        use desk_diagnose_core::application_launch::{
            LaunchApprovalBinding, LaunchApprovalSubject,
        };
        use desk_diagnose_core::dynamic_run::{GrantRequestItem, PermissionRequest};
        use sha2::{Digest, Sha256};

        let input = LaunchApplicationRequest {
            target: ApplicationTarget {
                kind: ApplicationTargetKind::Executable,
                value: "/app".into(),
            },
            args: vec!["--flag".into()],
            cwd: None,
            run_as_admin: false,
        };
        let identity = ResolvedApplicationIdentity {
            canonical_target: "/app".into(),
            identity_digest: "file-digest".into(),
            resolved_cwd: Some("/home/owner".into()),
            user_identity: "owner".into(),
            session_identity: "session".into(),
        };
        let binding = LaunchApprovalBinding::prepare(
            LaunchApprovalSubject {
                actor_id: "owner".into(),
                device_id: "device".into(),
                session_id: "session".into(),
                input_revision: 1,
                policy_revision: 1,
                readiness_revision: 1,
            },
            input.clone(),
            identity,
        )
        .unwrap();
        let canonical = serde_json::to_string(&input).unwrap();
        let item = GrantRequestItem {
            item_id: "launch".into(),
            provider_id: "app.launch".into(),
            tool_name: desk_diagnose_core::tool_names::APP_LAUNCH.into(),
            expected_effect: CapabilityEffect::LaunchApp,
            resource_scope: binding.resource_scope(),
            operation_scope: vec![desk_diagnose_core::tool_names::APP_LAUNCH.into()],
            export_destinations: vec![],
            canonical_input_digest_sha256: Some(format!(
                "{:x}",
                Sha256::digest(canonical.as_bytes())
            )),
            canonical_input_json: Some(canonical),
            command_confirmation: None,
            selected_device_target: None,
            launch_confirmation: Some(binding),
            skill_materialize_confirmation: None,
            suggested_max_uses: 1,
            reason: "Open app".into(),
        };
        let req = PermissionRequest {
            schema_version: desk_diagnose_core::dynamic_run::PERMISSION_REQUEST_SCHEMA_VERSION,
            request_id: "req-launch".into(),
            input_revision: 1,
            state: desk_diagnose_core::dynamic_run::PermissionRequestState::Pending,
            created_at: "2026-12-26T00:00:00Z".into(),
            input_source: None,
            group: None,
            items: vec![item],
        };
        let dto = PermissionRequestDto::from(req);
        let projected = dto.items[0]
            .launch_confirmation
            .as_ref()
            .expect("app_launch must project launch_confirmation");
        assert_eq!(projected.resolved_target, "/app");
        assert_eq!(projected.args, vec!["--flag"]);
        assert!(projected.one_shot);
    }
}
