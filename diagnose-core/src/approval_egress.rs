//! Exact, fail-closed export of a permission review to the independent model.
//!
//! An owner delegation enables review, but it does not turn an arbitrary
//! assembled string into an authorized source. This
//! gate checks current message bytes and envelopes and the persisted request before
//! returning the only prompt bytes a caller may send.

use std::collections::BTreeSet;

use desk_agent_protocol::data_lineage::{
    ContentRef, DATA_ENVELOPE_SCHEMA_VERSION, DataEnvelope, DataProvenance, DestinationIdentity,
    RetentionBoundary, Sensitivity,
};
use sha2::{Digest, Sha256};

use crate::approval_delegation::ApprovalDelegation;
use crate::approval_review::{
    ApprovalEvidenceTrust, ApprovalInputKind, ApprovalReviewCandidate, ApprovalReviewError,
    ApprovalSource, MAX_APPROVAL_CONTEXT_BYTES, SecretSourceRecord,
    is_historical_permission_pause_result, permission_item_action_json, review_user_prompt,
};
use crate::chat::{ChatMessage, ChatRole};
use crate::dynamic_run::{PermissionRequest, PermissionRequestState};
use crate::goal::GoalRun;
use crate::model_egress::message_content_bytes;
use crate::session::{AgentSessionSurface, PersistedAgentSession};
use crate::sink_authorizer::{
    DefaultSinkAuthorizer, ExportDataAuthorization, SinkAuthorizer, SinkInput, SinkProjectionAudit,
    authorize_export,
};
use desk_agent_protocol::capability_grant::CapabilityRiskTier;

#[derive(Debug, Clone)]
pub struct AuthorizedApprovalReview {
    /// Read-only copy of the originating session's aliases; never grants authority.
    pub ui_references: crate::ui_references::UiReferenceState,
    pub result_locators: Vec<crate::result_model_ids::ResultLocator>,
    pub prompt: String,
    pub prompt_envelope: DataEnvelope,
    /// Identities and digests of current evidence authorized for this review.
    pub source_audit: SinkProjectionAudit,
    /// The exact derived prompt authorized for the independent reviewer.
    pub prompt_audit: SinkProjectionAudit,
    /// Platform credential rules taken when the review is claimed. The
    /// reservation and the request sent for one attempt both use them, so the
    /// reserved text is exactly the text sent.
    pub custom_redaction: std::sync::Arc<crate::redaction::CustomRules>,
    /// The owner's secrets bound to the reviewed conversation, frozen by the
    /// host with `custom_redaction` for the reservation and the request.
    pub known_secrets: std::sync::Arc<crate::redaction::KnownSecrets>,
}

impl AuthorizedApprovalReview {
    pub fn model_request_for_attempt(
        &self,
        candidate: &ApprovalReviewCandidate,
        attempt: &crate::approval_review::ReviewAttemptState,
    ) -> Result<crate::seam::ModelRequest, ApprovalReviewError> {
        attempt
            .validate()
            .map_err(|_| ApprovalReviewError::InvalidContext)?;
        let mut request = self.model_request(candidate)?;
        request.messages[0]
            .rewrite_instructions(crate::approval_review::APPROVAL_REVIEW_SYSTEM_PROMPT.to_owned());
        crate::approval_review::apply_format_feedback(&mut request, attempt.feedback);
        Ok(request)
    }

    pub fn model_request(
        &self,
        candidate: &ApprovalReviewCandidate,
    ) -> Result<crate::seam::ModelRequest, ApprovalReviewError> {
        let mut request =
            crate::approval_review::reviewer_model_request(candidate, self.prompt.clone())?;
        self.prompt_envelope
            .validate()
            .map_err(|_| ApprovalReviewError::InvalidContext)?;
        if self.prompt_audit.envelope_ids != vec![self.prompt_envelope.envelope_id.clone()]
            || self.prompt_audit.total_bytes != self.prompt.len()
        {
            return Err(ApprovalReviewError::InvalidContext);
        }
        // Evidence is quoted under call-local numbers; let each number show
        // the aliases its original message shows.
        let evidence: Vec<_> = candidate
            .context
            .evidence
            .iter()
            .enumerate()
            .map(|(index, evidence)| {
                (
                    crate::approval_review::evidence_number(index),
                    evidence.event_id.clone(),
                )
            })
            .collect();
        bind_review_sources(
            &mut request,
            &self.ui_references,
            &self.result_locators,
            &evidence,
        );
        request.custom_redaction = self.custom_redaction.clone();
        request.known_secrets = self.known_secrets.clone();
        request
            .messages
            .get_mut(1)
            .ok_or(ApprovalReviewError::InvalidContext)?
            .set_label(Some(self.prompt_envelope.clone()));
        Ok(request)
    }
}

/// Resolve local evidence numbers without changing the original locator IDs.
pub(crate) fn bind_review_sources(
    request: &mut crate::seam::ModelRequest,
    references: &crate::ui_references::UiReferenceState,
    locators: &[crate::result_model_ids::ResultLocator],
    evidence: &[(String, String)],
) {
    request.ui_references = Some(references.with_evidence_sources(evidence));
    request.result_locators = locators.to_vec();
    for locator in &mut request.result_locators {
        if locator.text_read.is_some() {
            locator.review_evidence = evidence
                .iter()
                .find(|(_, original)| *original == locator.message_id)
                .map(|(number, _)| number.clone());
        }
    }
}

/// Call only with a candidate assembled from the current persisted permission
/// request. Missing, altered, oversized, expired or non-exportable evidence
/// returns `InvalidContext`; the caller must fail closed without dispatch.
#[allow(clippy::too_many_arguments)]
/// `secret_sources` are the host-loaded records of the owner secrets the
/// action uses; see [`crate::approval_review::attach_secret_sources`].
pub fn authorize_permission_review_egress(
    candidate: &ApprovalReviewCandidate,
    session: &PersistedAgentSession,
    request: &PermissionRequest,
    goal: Option<&GoalRun>,
    delegation: &ApprovalDelegation,
    destination: &DestinationIdentity,
    now_unix_ms: u64,
    secret_sources: &[SecretSourceRecord],
) -> Result<AuthorizedApprovalReview, ApprovalReviewError> {
    authorize_permission_review_egress_with_archive(
        candidate,
        session,
        &[],
        request,
        goal,
        delegation,
        destination,
        now_unix_ms,
        secret_sources,
    )
}

/// Cold-archive-aware synchronous variant of [`authorize_permission_review_egress`].
/// Callers preload only the cold messages referenced by `goal.source_message_id`
/// or `candidate.context.evidence` before entering this pure check.
#[allow(clippy::too_many_arguments)]
pub fn authorize_permission_review_egress_with_archive(
    candidate: &ApprovalReviewCandidate,
    session: &PersistedAgentSession,
    archived_messages: &[ChatMessage],
    request: &PermissionRequest,
    goal: Option<&GoalRun>,
    delegation: &ApprovalDelegation,
    destination: &DestinationIdentity,
    now_unix_ms: u64,
    secret_sources: &[SecretSourceRecord],
) -> Result<AuthorizedApprovalReview, ApprovalReviewError> {
    validate_permission_review_current(candidate, session, request, goal, delegation, now_unix_ms)?;
    let user = session
        .authorization_requirement()
        .ok_or(ApprovalReviewError::InvalidContext)?;
    let action_source = crate::permission_tools::proposing_call(session, &request.request_id)
        .map(|(message, _)| &session.conversation[message])
        .ok_or(ApprovalReviewError::InvalidContext)?;

    let mut source_ids = BTreeSet::new();
    source_ids.insert(user.message_id.as_str());
    source_ids.insert(action_source.message_id.as_str());
    if let Some(goal) = goal {
        let source = session
            .conversation
            .iter()
            .find(|message| message.message_id == goal.source_message_id)
            .or_else(|| {
                archived_messages
                    .iter()
                    .find(|message| message.message_id == goal.source_message_id)
            })
            .ok_or(ApprovalReviewError::InvalidContext)?;
        // The durable approved goal may be an AI-authored restatement of owner intent.
        // Its identity, revision and text are already bound to the current candidate.
        if source.role != ChatRole::User {
            return Err(ApprovalReviewError::InvalidContext);
        }
        source_ids.insert(source.message_id.as_str());
    }
    for evidence in &candidate.context.evidence {
        let message = crate::approval_review::review_evidence_message(session, &evidence.event_id)
            .or_else(|| {
                archived_messages
                    .iter()
                    .find(|message| message.message_id == evidence.event_id)
            })
            .ok_or(ApprovalReviewError::InvalidContext)?;
        if is_historical_permission_pause_result(message) {
            return Err(ApprovalReviewError::InvalidContext);
        }
        let expected_trust = ApprovalEvidenceTrust::for_message(session, message)
            .ok_or(ApprovalReviewError::InvalidContext)?;
        if message.text != evidence.text || evidence.trust != expected_trust {
            return Err(ApprovalReviewError::InvalidContext);
        }
        source_ids.insert(message.message_id.as_str());
    }
    if !source_ids.contains(user.message_id.as_str()) {
        return Err(ApprovalReviewError::InvalidContext);
    }

    authorize_review_sources(
        candidate,
        session,
        archived_messages,
        delegation,
        destination,
        now_unix_ms,
        source_ids,
        secret_sources,
    )
}

/// Check the current operation and source without repeating an already completed
/// model export or depending on today's reviewer connection configuration.
#[allow(clippy::too_many_arguments)]
pub fn validate_permission_review_current(
    candidate: &ApprovalReviewCandidate,
    session: &PersistedAgentSession,
    request: &PermissionRequest,
    goal: Option<&GoalRun>,
    delegation: &ApprovalDelegation,
    now_unix_ms: u64,
) -> Result<(), ApprovalReviewError> {
    candidate.validate()?;
    request
        .validate()
        .map_err(|_| ApprovalReviewError::InvalidContext)?;
    if session.surface != AgentSessionSurface::AiAgent
        || request.state != PermissionRequestState::Pending
        || !session
            .permission_requests
            .iter()
            .any(|stored| stored == request)
        || candidate.conversation_id != session.conversation_id
        || candidate.owner_id != session.actor_id
        || candidate.device_id != session.device_id
        || candidate.input_revision != session.input_revision
        || candidate.input_revision != request.input_revision
        || candidate.delegation_id != delegation.delegation_id
        || candidate.delegation_revision != delegation.revision
        || candidate.expires_at_unix_ms <= now_unix_ms
    {
        return Err(ApprovalReviewError::InvalidContext);
    }
    delegation
        .require_current_for_session(session)
        .map_err(|_| ApprovalReviewError::InvalidContext)?;
    if candidate.goal_id.as_deref() != goal.map(|goal| goal.goal_id.as_str())
        || candidate.goal_revision != goal.map(|goal| goal.goal_revision)
        || candidate.context.goal_text.as_deref() != goal.map(|goal| goal.goal_text.as_str())
        || candidate.context.goal_revision != candidate.goal_revision
    {
        return Err(ApprovalReviewError::InvalidContext);
    }
    let (request_id, item_id) = match &candidate.source {
        ApprovalSource::PermissionItem {
            request_id,
            item_id,
        } => (request_id, item_id),
        _ => return Err(ApprovalReviewError::InvalidCandidate),
    };
    if request_id != &request.request_id {
        return Err(ApprovalReviewError::InvalidContext);
    }
    let item = request
        .items
        .iter()
        .find(|item| &item.item_id == item_id)
        .ok_or(ApprovalReviewError::InvalidContext)?;
    if candidate.tool_name != item.tool_name
        || candidate.action_json
            != permission_item_action_json(&session.conversation, item, candidate.input_kind)?
    {
        return Err(ApprovalReviewError::InvalidContext);
    }
    let descriptor: serde_json::Value = serde_json::from_str(&candidate.descriptor_json)
        .map_err(|_| ApprovalReviewError::InvalidContext)?;
    if descriptor
        .get("tool_name")
        .and_then(serde_json::Value::as_str)
        != Some(item.tool_name.as_str())
        || descriptor
            .get("provider_id")
            .and_then(serde_json::Value::as_str)
            != Some(item.provider_id.as_str())
    {
        return Err(ApprovalReviewError::InvalidContext);
    }

    let user = session
        .authorization_requirement()
        .ok_or(ApprovalReviewError::InvalidContext)?;
    if candidate.context.current_user_requirement != user.text {
        return Err(ApprovalReviewError::InvalidContext);
    }
    Ok(())
}

/// A host-rebuilt source binding. For command work and concrete UI calls the
/// caller must derive every field from the persisted work/call and held turn,
/// then compare it here before any prompt leaves the process.
pub struct SourceReviewBinding<'a> {
    pub device_id: &'a str,
    pub source: &'a ApprovalSource,
    pub tool_call_id: &'a str,
    pub turn_id: &'a str,
    pub lease_token: u64,
    pub tool_name: &'a str,
    pub action_json: &'a str,
    pub descriptor_json: &'a str,
    pub risk: CapabilityRiskTier,
    pub input_kind: ApprovalInputKind,
    pub input_revision: u64,
    pub expires_at_unix_ms: u64,
}

#[allow(clippy::too_many_arguments)]
pub fn authorize_source_review_egress(
    candidate: &ApprovalReviewCandidate,
    binding: &SourceReviewBinding<'_>,
    session: &PersistedAgentSession,
    goal: Option<&GoalRun>,
    delegation: &ApprovalDelegation,
    destination: &DestinationIdentity,
    now_unix_ms: u64,
    secret_sources: &[SecretSourceRecord],
) -> Result<AuthorizedApprovalReview, ApprovalReviewError> {
    validate_source_review_current(candidate, binding, session, goal, delegation, now_unix_ms)?;
    let user = session
        .authorization_requirement()
        .ok_or(ApprovalReviewError::InvalidContext)?;
    let action_source = session
        .conversation
        .iter()
        .find(|message| {
            message.role == ChatRole::Assistant
                && (message.turn_id.as_deref() == Some(binding.turn_id)
                    || session.released_step_source(message, binding.tool_call_id))
                && message
                    .tool_calls
                    .iter()
                    .any(|call| call.id == binding.tool_call_id && call.name == binding.tool_name)
        })
        .ok_or(ApprovalReviewError::InvalidContext)?;
    let mut source_ids = BTreeSet::new();
    source_ids.insert(user.message_id.as_str());
    source_ids.insert(action_source.message_id.as_str());
    if let Some(goal) = goal {
        let source = session
            .conversation
            .iter()
            .find(|message| message.message_id == goal.source_message_id)
            .ok_or(ApprovalReviewError::InvalidContext)?;
        // Every review uses the current approved goal, including later operations.
        // AI-proposed goal text need not be a literal substring of the owner input.
        if source.role != ChatRole::User {
            return Err(ApprovalReviewError::InvalidContext);
        }
        source_ids.insert(source.message_id.as_str());
    }
    for evidence in &candidate.context.evidence {
        let message = crate::approval_review::review_evidence_message(session, &evidence.event_id)
            .ok_or(ApprovalReviewError::InvalidContext)?;
        if is_historical_permission_pause_result(message) {
            return Err(ApprovalReviewError::InvalidContext);
        }
        let expected_trust = ApprovalEvidenceTrust::for_message(session, message)
            .ok_or(ApprovalReviewError::InvalidContext)?;
        if message.text != evidence.text || evidence.trust != expected_trust {
            return Err(ApprovalReviewError::InvalidContext);
        }
        source_ids.insert(message.message_id.as_str());
    }
    authorize_review_sources(
        candidate,
        session,
        &[],
        delegation,
        destination,
        now_unix_ms,
        source_ids,
        secret_sources,
    )
}

pub fn validate_source_review_current(
    candidate: &ApprovalReviewCandidate,
    binding: &SourceReviewBinding<'_>,
    session: &PersistedAgentSession,
    goal: Option<&GoalRun>,
    delegation: &ApprovalDelegation,
    now_unix_ms: u64,
) -> Result<(), ApprovalReviewError> {
    candidate.validate()?;
    if session.surface != AgentSessionSurface::AiAgent
        || match candidate.source {
            ApprovalSource::GoalProposal { .. } => {
                !session.agent_role.is_main()
                    || !session.turn_state.can_claim()
                    || session.main_stopped
            }
            // These requests end their turn and are reviewed while it is paused;
            // the paused turn keeps its id and lease token until the resume.
            ApprovalSource::ScheduleProposal { .. }
            | ApprovalSource::SkillProposal { .. }
            | ApprovalSource::DirectoryProposal { .. } => {
                session.turn_state.is_active() || session.main_stopped
            }
            _ => !session.turn_state.is_active(),
        }
        || session.current_turn_id.as_deref() != Some(binding.turn_id)
        || session.lease_token != binding.lease_token
        || session.input_revision != binding.input_revision
        || candidate.source != *binding.source
        || matches!(candidate.source, ApprovalSource::PermissionItem { .. })
        || candidate.tool_name != binding.tool_name
        || candidate.action_json != binding.action_json
        || candidate.descriptor_json != binding.descriptor_json
        || candidate.risk != binding.risk
        || candidate.input_kind != binding.input_kind
        || candidate.input_revision != binding.input_revision
        || candidate.expires_at_unix_ms != binding.expires_at_unix_ms
        || candidate.conversation_id != session.conversation_id
        || candidate.owner_id != session.actor_id
        || candidate.device_id != binding.device_id
        || (binding.device_id != session.device_id
            && (!matches!(binding.source, ApprovalSource::ConcreteCall { .. })
                || !session.has_admitted_agent_input()
                || !session.admits_agent_device(binding.device_id)))
        || candidate.delegation_id != delegation.delegation_id
        || candidate.delegation_revision != delegation.revision
        || candidate.expires_at_unix_ms <= now_unix_ms
    {
        return Err(ApprovalReviewError::InvalidContext);
    }
    delegation
        .require_current_for_session(session)
        .map_err(|_| ApprovalReviewError::InvalidContext)?;
    if candidate.goal_id.as_deref() != goal.map(|goal| goal.goal_id.as_str())
        || candidate.goal_revision != goal.map(|goal| goal.goal_revision)
        || candidate.context.goal_text.as_deref() != goal.map(|goal| goal.goal_text.as_str())
    {
        return Err(ApprovalReviewError::InvalidContext);
    }
    let user = session
        .authorization_requirement()
        .ok_or(ApprovalReviewError::InvalidContext)?;
    if candidate.context.current_user_requirement != user.text {
        return Err(ApprovalReviewError::InvalidContext);
    }
    let _action_source = session
        .conversation
        .iter()
        .find(|message| {
            message.role == ChatRole::Assistant
                && (message.turn_id.as_deref() == Some(binding.turn_id)
                    || session.released_step_source(message, binding.tool_call_id))
                && message
                    .tool_calls
                    .iter()
                    .any(|call| call.id == binding.tool_call_id && call.name == binding.tool_name)
        })
        .ok_or(ApprovalReviewError::InvalidContext)?;
    Ok(())
}

/// The owner records quoted in the review as the sources of the secrets the
/// action uses. Each must still hold the quoted text: a record in the
/// reviewed conversation is taken from it, one elsewhere (a subagent's root
/// conversation) from the host-loaded `records`.
fn secret_source_messages<'a>(
    candidate: &ApprovalReviewCandidate,
    session: &'a PersistedAgentSession,
    archived_messages: &'a [ChatMessage],
    records: &'a [SecretSourceRecord],
) -> Result<Vec<&'a crate::chat::ChatMessage>, ApprovalReviewError> {
    let mut messages: Vec<&crate::chat::ChatMessage> = Vec::new();
    for source in &candidate.context.secret_sources {
        let message = if source.conversation_id == session.conversation_id {
            session
                .conversation
                .iter()
                .find(|message| message.message_id == source.message_id)
                .or_else(|| {
                    archived_messages
                        .iter()
                        .find(|message| message.message_id == source.message_id)
                })
        } else {
            records
                .iter()
                .find(|record| {
                    record.conversation_id == source.conversation_id
                        && record.message.message_id == source.message_id
                })
                .map(|record| &record.message)
        }
        .filter(|message| message.text == source.text)
        .ok_or(ApprovalReviewError::InvalidContext)?;
        if !messages.iter().any(|known| std::ptr::eq(*known, message)) {
            messages.push(message);
        }
    }
    Ok(messages)
}

#[allow(clippy::too_many_arguments)]
fn authorize_review_sources(
    candidate: &ApprovalReviewCandidate,
    session: &PersistedAgentSession,
    archived_messages: &[ChatMessage],
    delegation: &ApprovalDelegation,
    destination: &DestinationIdentity,
    now_unix_ms: u64,
    source_ids: BTreeSet<&str>,
    secret_sources: &[SecretSourceRecord],
) -> Result<AuthorizedApprovalReview, ApprovalReviewError> {
    let authorization = ExportDataAuthorization {
        authorization_id: delegation.authorization_id().to_owned(),
        source_envelope_ids: Vec::new(),
        destination: destination.clone(),
        max_sensitivity: Sensitivity::Sensitive,
        expires_at_unix_ms: candidate.expires_at_unix_ms,
        max_bytes: MAX_APPROVAL_CONTEXT_BYTES as u64,
    };
    let links = &candidate.context.linked;
    links.require_current(session)?;
    let source_ids = source_ids
        .into_iter()
        .chain(links.message_ids())
        .collect::<BTreeSet<_>>();
    let mut source_payloads = Vec::with_capacity(source_ids.len());
    let mut exported = Vec::with_capacity(source_ids.len());
    let mut retention = RetentionBoundary {
        expires_at_unix_ms: Some(candidate.expires_at_unix_ms),
        delete_with_run: true,
    };
    let mut sensitivity = Sensitivity::Public;
    let mut messages = source_ids
        .into_iter()
        .map(|message_id| {
            crate::approval_review::review_evidence_message(session, message_id)
                .or_else(|| {
                    archived_messages
                        .iter()
                        .find(|message| message.message_id == message_id)
                })
                .ok_or(ApprovalReviewError::InvalidContext)
        })
        .collect::<Result<Vec<_>, _>>()?;
    // Each secret source is exported under its own record's label and counts
    // toward the review capacity like any other source.
    for message in secret_source_messages(candidate, session, archived_messages, secret_sources)? {
        if !messages.iter().any(|known| std::ptr::eq(*known, message)) {
            messages.push(message);
        }
    }
    for message in messages {
        let message_id = message.message_id.as_str();
        if !message.image_data_urls.is_empty() {
            return Err(ApprovalReviewError::InvalidContext);
        }
        // Attachment storage proofs are not model input. Authorize the current
        // reference, page or released receipt against its current label below;
        // never restore the original body or export the bookkeeping metadata.
        let source = message
            .data_envelope
            .as_ref()
            .ok_or(ApprovalReviewError::InvalidContext)?;
        let bytes =
            message_content_bytes(message).map_err(|_| ApprovalReviewError::InvalidContext)?;
        let mut exact = authorization.clone();
        exact.source_envelope_ids = vec![source.envelope_id.clone()];
        let exported_id = format!(
            "approval-export-{:x}",
            Sha256::digest(
                format!(
                    "{}:{message_id}:{}",
                    candidate.candidate_id, source.envelope_id
                )
                .as_bytes()
            ),
        );
        let (mut projection, record) = authorize_export(source, &exported_id, &exact, now_unix_ms)
            .map_err(|_| ApprovalReviewError::InvalidContext)?;
        projection.provenance.source_envelope_ids = record.input_envelope_ids;
        if is_completed_history_receipt(session, message) {
            // The current explicit review delegation authorizes recollection of
            // this verified completion, never reuse of its execution references.
            projection.retention = RetentionBoundary {
                expires_at_unix_ms: Some(candidate.expires_at_unix_ms),
                delete_with_run: true,
            };
        }
        retention = retention.most_restrictive(projection.retention);
        if let ContentRef::EphemeralObservation {
            expires_at_unix_ms, ..
        } = &projection.content
        {
            retention = retention.most_restrictive(RetentionBoundary {
                expires_at_unix_ms: Some(*expires_at_unix_ms),
                delete_with_run: true,
            });
        }
        sensitivity = sensitivity.max(projection.sensitivity);
        source_payloads.push(bytes);
        exported.push(projection);
    }
    // Register every frozen grant write-root displayed to the approval AI as
    // `ReviewedStoredText::Directory` before sending, so egress authorization,
    // audit, and denial provenance cover roots even when no message names them.
    let action_value: serde_json::Value = serde_json::from_str(&candidate.action_json)
        .map_err(|_| ApprovalReviewError::InvalidCandidate)?;
    let frozen_roots =
        crate::proposal_review::provenance::command_confirmation_directory_roots(&action_value)
            .map_err(|()| ApprovalReviewError::InvalidContext)?;
    for (request_id, path) in frozen_roots
        .into_iter()
        .chain(links.directories().cloned())
        .collect::<BTreeSet<_>>()
    {
        let known = session.file_scope.records().iter().any(|record| {
            record.proposal.request_id == request_id && record.proposal.canonical_path == path
        });
        if !known {
            return Err(ApprovalReviewError::InvalidContext);
        }
        let root = crate::model_content::StoredRoot::device_reported(
            "directory",
            &request_id,
            "path",
            &path,
            vec![destination.clone()],
        )
        .map_err(|_| ApprovalReviewError::InvalidContext)?;
        let mut exact = authorization.clone();
        exact.source_envelope_ids = vec![root.label.envelope_id.clone()];
        let exported_id = format!(
            "approval-export-dir-{:x}",
            Sha256::digest(
                format!(
                    "{}:{request_id}:{}",
                    candidate.candidate_id, root.label.envelope_id
                )
                .as_bytes()
            ),
        );
        let (mut projection, record) =
            authorize_export(&root.label, &exported_id, &exact, now_unix_ms)
                .map_err(|_| ApprovalReviewError::InvalidContext)?;
        projection.provenance.source_envelope_ids = record.input_envelope_ids;
        retention = retention.most_restrictive(projection.retention);
        sensitivity = sensitivity.max(projection.sensitivity);
        source_payloads.push(path.into_bytes());
        exported.push(projection);
    }
    let inputs = exported
        .iter()
        .zip(&source_payloads)
        .map(|(envelope, bytes)| SinkInput { envelope, bytes })
        .collect::<Vec<_>>();
    let source_audit = DefaultSinkAuthorizer
        .authorize(
            destination,
            &inputs,
            now_unix_ms,
            MAX_APPROVAL_CONTEXT_BYTES,
        )
        .map_err(|_| ApprovalReviewError::InvalidContext)?
        .audit;

    let prompt = review_user_prompt(candidate)?;
    if prompt.len() > MAX_APPROVAL_CONTEXT_BYTES {
        return Err(ApprovalReviewError::InvalidContext);
    }
    let prompt_envelope = DataEnvelope {
        schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
        envelope_id: format!("approval-prompt-{}", candidate.candidate_id),
        content: ContentRef::Projection {
            projection: "approval-prompt".into(),
            size_bytes: prompt.len() as u64,
            media_type: "text/plain".into(),
        },
        provenance: DataProvenance {
            source_provider_id: "agent-approval".into(),
            source_tool_name: "approval_review_projection".into(),
            source_object_id: Some(candidate.candidate_id.clone()),
            source_envelope_ids: exported
                .iter()
                .map(|source| source.envelope_id.clone())
                .collect(),
        },
        sensitivity,
        allowed_destinations: vec![destination.clone()],
        retention,
    };
    let prompt_audit = DefaultSinkAuthorizer
        .authorize(
            destination,
            &[SinkInput {
                envelope: &prompt_envelope,
                bytes: prompt.as_bytes(),
            }],
            now_unix_ms,
            MAX_APPROVAL_CONTEXT_BYTES,
        )
        .map_err(|_| ApprovalReviewError::InvalidContext)?
        .audit;
    Ok(AuthorizedApprovalReview {
        ui_references: session.ui_references.clone(),
        result_locators: crate::result_model_ids::locators(&session.conversation),
        prompt,
        prompt_envelope,
        source_audit,
        prompt_audit,
        custom_redaction: crate::redaction::custom::installed(),
        known_secrets: Default::default(),
    })
}

pub(crate) fn is_completed_history_receipt(
    session: &PersistedAgentSession,
    message: &crate::chat::ChatMessage,
) -> bool {
    let Some(source) = &message.data_envelope else {
        return false;
    };
    let Some(call_id) = &message.tool_call_id else {
        return false;
    };
    let typed_completion =
        serde_json::from_str::<desk_agent_protocol::OperationOutput>(&message.text)
            .ok()
            .is_some_and(|output| matches!(output, desk_agent_protocol::OperationOutput::Exec(_)));
    matches!(message.role, ChatRole::Tool | ChatRole::UntrustedOutput)
        && message.image_data_urls.is_empty()
        && message.attachment_read.is_none()
        && matches!(
            source.content,
            ContentRef::ImmutableBlob { .. } | ContentRef::Projection { .. }
        )
        && !is_historical_permission_pause_result(message)
        && matches!(
            source.provenance.source_tool_name.as_str(),
            crate::tool_names::COMMAND_RUN | crate::tool_names::BACKGROUND_WAIT_TASK
        )
        && ((message.tool_ok.is_some() && message.background_task_id.is_none()) || typed_completion)
        && !message.background_task_id.as_ref().is_some_and(|id| {
            session
                .execution_state
                .tasks()
                .iter()
                .any(|action| action.action_request_id == *id)
        })
        && session.conversation.iter().any(|parent| {
            parent.role == ChatRole::Assistant
                && parent.tool_calls.iter().any(|call| {
                    &call.id == call_id
                        && (call.name == source.provenance.source_tool_name
                            // A command that settled within `stop_task` is
                            // recorded as that call's result under the
                            // command's own receipt.
                            || (call.name == crate::tool_names::COMMAND_STOP
                                && source.provenance.source_tool_name
                                    == crate::tool_names::COMMAND_RUN))
                })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approval_review::{
        ApprovalAuthorityFact, ApprovalAuthorityStatus, ApprovalEvidence, ApprovalInputKind,
        PermissionReviewInput, SourceReviewInput, permission_review_candidate,
        source_review_candidate,
    };
    use crate::chat::{ChatMessage, ToolCallRef};
    use crate::dynamic_run::{GrantRequestItem, PERMISSION_REQUEST_SCHEMA_VERSION};
    use desk_agent_protocol::capability_grant::CapabilityRiskTier;
    use desk_agent_protocol::capability_provider::CapabilityEffect;

    fn exported_id(authorized: &AuthorizedApprovalReview, message: &ChatMessage) -> String {
        let candidate = authorized
            .prompt_envelope
            .provenance
            .source_object_id
            .as_deref()
            .unwrap();
        let source = &message.data_envelope.as_ref().unwrap().envelope_id;
        format!(
            "approval-export-{:x}",
            Sha256::digest(format!("{candidate}:{}:{source}", message.message_id).as_bytes()),
        )
    }

    fn envelope_for(message: &ChatMessage, sensitivity: Sensitivity) -> DataEnvelope {
        let bytes = message_content_bytes(message).unwrap();
        let digest = format!("{:x}", Sha256::digest(&bytes));
        DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: format!("envelope-{}", message.message_id),
            content: ContentRef::ImmutableBlob {
                blob_id: format!("blob-{}", message.message_id),
                sha256: digest.clone(),
                size_bytes: bytes.len() as u64,
                media_type: "text/plain".into(),
            },
            provenance: DataProvenance {
                source_provider_id: "test-owner".into(),
                source_tool_name: "test-message".into(),
                source_object_id: None,
                source_envelope_ids: vec![],
            },
            sensitivity,
            allowed_destinations: vec![],
            retention: RetentionBoundary {
                expires_at_unix_ms: None,
                delete_with_run: true,
            },
        }
    }

    fn review_projections() -> Vec<ChatMessage> {
        use crate::conversation_attachment::{delivery, model_read};

        let original = ChatMessage::tool_result("raw", "observe", "original-private-body");
        let original_envelope = envelope_for(&original, Sensitivity::Sensitive);
        let mut reference = ChatMessage::tool_result(
            "reference",
            "observe",
            r#"{"attachment_id":"ui-result","notice":"read the attachment"}"#,
        );
        reference.data_envelope = delivery::projection_envelope(
            Some(&original_envelope),
            reference.text.as_bytes(),
            "reference",
            &reference.message_id,
        )
        .unwrap();
        reference.raw_result = Some(Box::new(delivery::RawResult {
            original_sha256: original_envelope.content_sha256().unwrap().to_owned(),
            original_envelope: Some(original_envelope.clone()),
            restorable: true,
            template: Some(serde_json::json!({"hidden": "original-private-body"})),
            slots: vec![delivery::RawSlot {
                path: "result".into(),
                attachment_id: "ui-result".into(),
            }],
            envelope: Some(original_envelope.clone()),
        }));

        let mut page = ChatMessage::tool_result(
            "page",
            "read",
            r#"{"attachment_id":"ui-result","body":"current-ui-evidence"}"#,
        );
        page.data_envelope = delivery::projection_envelope(
            Some(&original_envelope),
            page.text.as_bytes(),
            "page",
            &page.message_id,
        )
        .unwrap();
        page.attachment_read = Some(Box::new(model_read::ReadReceipt {
            input: model_read::Input {
                attachment_id: "ui-result".into(),
                cursor: None,
                query: None,
                start_line: None,
                end_line: None,
                regex: true,
                case_sensitive: true,
                context_lines: 0,
                max_bytes: None,
            },
            projection_version: 1,
            body_bytes: "current-ui-evidence".len(),
            original_envelope: Some(original_envelope.clone()),
            consumed: true,
            released: false,
        }));
        let mut released = page.clone();
        released.message_id = "released-page".into();
        // A released receipt derives from the model output that made the read.
        let mut issuing = ChatMessage::agent_tool_calls(
            "read-call",
            "",
            vec![crate::chat::ToolCallRef {
                id: "read".into(),
                name: crate::tool_names::CONVERSATION_READ_ATTACHMENT.into(),
                arguments_json: "{}".into(),
            }],
        );
        issuing.data_envelope = Some(original_envelope.clone());
        let mut conversation = vec![issuing, released];
        crate::conversation_attachment::model_read::release_consumed(
            &mut conversation,
            &Default::default(),
        )
        .unwrap();
        let released = conversation.pop().unwrap();
        vec![reference, page, released]
    }

    fn source_review_session() -> PersistedAgentSession {
        let mut session = PersistedAgentSession::new(
            "conversation",
            "owner",
            "device",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-09-23T00:00:00Z",
        );
        session.surface = AgentSessionSurface::AiAgent;
        session.input_revision = 1;
        session.latest_input_seq = 1;
        session
            .begin_turn(
                "turn",
                None,
                None,
                1,
                session.scope_snapshot.clone(),
                "2026-09-23T00:00:00Z",
            )
            .unwrap();
        let mut user = ChatMessage::text("user", ChatRole::User, "Run the approved check");
        user.data_envelope = Some(envelope_for(&user, Sensitivity::UserContent));
        let mut agent = ChatMessage::agent_tool_calls(
            "assistant",
            "",
            vec![ToolCallRef {
                id: "command-call".into(),
                name: "command_run".into(),
                arguments_json: r#"{"shell":"powershell","command":"Get-Date"}"#.into(),
            }],
        );
        agent.turn_id = Some("turn".into());
        agent.data_envelope = Some(envelope_for(&agent, Sensitivity::UserContent));
        session.conversation.extend([user, agent]);
        session
    }

    fn authorize_projected_source(
        session: &PersistedAgentSession,
        source: ApprovalSource,
    ) -> Result<AuthorizedApprovalReview, ApprovalReviewError> {
        authorize_projected_source_on_device(session, source, &session.device_id)
    }

    fn authorize_projected_source_on_device(
        session: &PersistedAgentSession,
        source: ApprovalSource,
        device_id: &str,
    ) -> Result<AuthorizedApprovalReview, ApprovalReviewError> {
        let action_json = r#"{"shell":"powershell","command":"Get-Date"}"#;
        let descriptor_json = r#"{"tool_name":"command_run","provider_id":"manager.exec"}"#;
        authorize_action(
            session,
            source,
            device_id,
            "command_run",
            action_json,
            descriptor_json,
        )
        .map(|(_, review)| review)
    }

    fn authorize_action(
        session: &PersistedAgentSession,
        source: ApprovalSource,
        device_id: &str,
        tool_name: &str,
        action_json: &str,
        descriptor_json: &str,
    ) -> Result<(ApprovalReviewCandidate, AuthorizedApprovalReview), ApprovalReviewError> {
        let delegation = ApprovalDelegation::new(
            "delegation".into(),
            "conversation".into(),
            "owner".into(),
            if session.has_admitted_personal_input() {
                String::new()
            } else {
                "device".into()
            },
            "owner-open".into(),
            1,
        )
        .unwrap();
        let destination = DestinationIdentity::Model {
            connection_id: "review-connection".into(),
            connection_revision: 1,
            model_id: "review-model".into(),
            profile_revision: 1,
        };
        let concrete = matches!(source, ApprovalSource::ConcreteCall { .. });
        let input_kind = if concrete {
            ApprovalInputKind::ConcreteCall
        } else {
            ApprovalInputKind::ExactCall
        };
        let candidate = crate::approval_review::source_review_candidate_for_device(
            SourceReviewInput {
                session,
                delegation: &delegation,
                goal: None,
                source: source.clone(),
                tool_name,
                descriptor_json,
                risk: CapabilityRiskTier::R3,
                input_kind,
                action_json,
                expires_at_unix_ms: 60_000,
                current_authority: vec![ApprovalAuthorityFact {
                    source: source.clone(),
                    status: if concrete {
                        ApprovalAuthorityStatus::ActiveGrant
                    } else {
                        ApprovalAuthorityStatus::Pending
                    },
                    decision_event_id: concrete.then(|| "approval-event".into()),
                    active_grant_ids: if concrete {
                        vec!["grant".into()]
                    } else {
                        vec![]
                    },
                    dispatch_ids: vec![],
                }],
                now_unix_ms: 10,
                skill_base: None,
            },
            device_id,
        )?;
        let binding = SourceReviewBinding {
            device_id,
            source: &source,
            tool_call_id: "command-call",
            turn_id: "turn",
            lease_token: session.lease_token,
            tool_name,
            action_json,
            descriptor_json,
            risk: CapabilityRiskTier::R3,
            input_kind,
            input_revision: 1,
            expires_at_unix_ms: 60_000,
        };
        let review = authorize_source_review_egress(
            &candidate,
            &binding,
            session,
            None,
            &delegation,
            &destination,
            10,
            &[],
        )?;
        Ok((candidate, review))
    }

    #[test]
    fn reviewer_sees_bound_focus_beyond_recent_history_without_replaying_window_values() {
        use crate::approval_review::{ReviewContextBinding, candidate_sha256};
        use serde_json::json;
        let mut session = source_review_session();
        let mut agent = session.conversation.pop().unwrap();
        let object =
            |kind, token| json!({"object_kind":kind,"token":token,"snapshot_id":"generation"});
        let app = object("application", "app-native");
        let window = object("window", "window-native");
        let mut query = ChatMessage::agent_tool_calls(
            "query",
            "",
            vec![ToolCallRef {
                id: "inspect".into(),
                name: "desktop_inspect_ui".into(),
                arguments_json: json!({"root":app,"focused_only":true}).to_string(),
            }],
        );
        query.data_envelope = Some(envelope_for(&query, Sensitivity::UserContent));
        let mut result = ChatMessage::tool_result(
            "result",
            "inspect",
            json!({"ReadContext":{"DesktopUiInspect":{
                "application_token":"app-native","nodes":[{"object_ref":app,"name":"Calendar"},
                {"object_ref":window,"role":"window","value":"private-title","is_protected":false}]
            }}})
            .to_string(),
        );
        let mut source = envelope_for(&result, Sensitivity::UserContent);
        source.provenance.source_object_id = Some("device:inspect".into());
        result.data_envelope = Some(source);
        session.conversation.extend([query, result]);
        session
            .ui_references
            .observe(&session.conversation)
            .unwrap();
        let mut projected = session.conversation[2].clone();
        crate::ui_model_ids::project_tool_message(&mut projected, Some(&session.ui_references));
        assert!(!projected.text.contains("application_token"));
        for i in 0..25 {
            let mut other = ChatMessage::text(format!("other-{i}"), ChatRole::Assistant, "checked");
            other.data_envelope = Some(envelope_for(&other, Sensitivity::UserContent));
            session.conversation.push(other);
        }
        let tool = "desktop_send_background_input";
        let action=json!({"application":app,"target":window,"steps":[{"kind":"type_text","text":"hello"}]}).to_string();
        agent.tool_calls[0].name = tool.into();
        agent.tool_calls[0].arguments_json = action.clone();
        agent.data_envelope = Some(envelope_for(&agent, Sensitivity::UserContent));
        session.conversation.push(agent);
        let (mut candidate, authorized) = authorize_action(
            &session,
            ApprovalSource::ConcreteCall {
                call_id: "command-call".into(),
                grant_id: "grant".into(),
            },
            "device",
            tool,
            &action,
            r#"{"tool_name":"desktop_send_background_input","provider_id":"device.computer"}"#,
        )
        .unwrap();
        let request = authorized.model_request(&candidate).unwrap();
        let projected = crate::ui_model_ids::project_request(&request);
        let prompt = &projected.messages[1].text;
        for expected in ["linked_observations", "Calendar", "w1", "focused_only"] {
            assert!(prompt.contains(expected), "{prompt}");
        }
        for private in ["app-native", "window-native", "private-title"] {
            assert!(!prompt.contains(private), "{prompt}");
        }
        let binding = ReviewContextBinding::from_candidate(&candidate);
        let before = candidate_sha256(&candidate).unwrap();
        session
            .conversation
            .push(ChatMessage::text("later", ChatRole::Assistant, "later"));
        binding.restore(&mut candidate, &session).unwrap();
        assert_eq!(candidate_sha256(&candidate).unwrap(), before);
        session.conversation[1].tool_calls[0].arguments_json = "{}".into();
        assert!(binding.restore(&mut candidate, &session).is_err());
    }

    #[test]
    fn secret_sources_are_quoted_and_exported_under_their_own_records() {
        use crate::approval_review::{SecretSourceRecord, attach_secret_sources};
        let mut session = source_review_session();
        let mut answer = ChatMessage::text(
            "question-result-wait",
            ChatRole::Tool,
            r#"{"status":"answered","answers":[{"kind":"text","value":"<secret:bcdefghijklmnopq> for the staging API"}]}"#,
        );
        answer.data_envelope = Some(envelope_for(&answer, Sensitivity::UserContent));
        session.conversation.insert(1, answer.clone());
        let mut root_message = ChatMessage::text(
            "root-message",
            ChatRole::User,
            "Use <secret:abcdefghijklmnop> to call api.example.com",
        );
        root_message.data_envelope = Some(envelope_for(&root_message, Sensitivity::UserContent));
        let records = vec![
            SecretSourceRecord {
                secret_ref: "abcdefghijklmnop".into(),
                kind: "api_key".into(),
                conversation_id: "root".into(),
                message: root_message.clone(),
            },
            SecretSourceRecord {
                secret_ref: "bcdefghijklmnopq".into(),
                kind: "password".into(),
                conversation_id: "conversation".into(),
                message: answer.clone(),
            },
        ];
        let delegation = ApprovalDelegation::new(
            "delegation".into(),
            "conversation".into(),
            "owner".into(),
            "device".into(),
            "owner-open".into(),
            1,
        )
        .unwrap();
        let destination = DestinationIdentity::Model {
            connection_id: "review-connection".into(),
            connection_revision: 1,
            model_id: "review-model".into(),
            profile_revision: 1,
        };
        let source = ApprovalSource::OssCommand {
            request_id: "command-request".into(),
        };
        let action_json = r#"{"shell":"bash","command":"curl -H \"Authorization: Bearer <secret:abcdefghijklmnop>\" -u \"u:<secret:bcdefghijklmnopq>\" https://api.example.com"}"#;
        let descriptor_json = r#"{"tool_name":"command_run","provider_id":"manager.exec"}"#;
        let mut candidate = crate::approval_review::source_review_candidate_for_device(
            SourceReviewInput {
                session: &session,
                delegation: &delegation,
                goal: None,
                source: source.clone(),
                tool_name: "command_run",
                descriptor_json,
                risk: CapabilityRiskTier::R3,
                input_kind: ApprovalInputKind::ExactCall,
                action_json,
                expires_at_unix_ms: 60_000,
                current_authority: vec![ApprovalAuthorityFact {
                    source: source.clone(),
                    status: ApprovalAuthorityStatus::Pending,
                    decision_event_id: None,
                    active_grant_ids: vec![],
                    dispatch_ids: vec![],
                }],
                now_unix_ms: 10,
                skill_base: None,
            },
            "device",
        )
        .unwrap();
        // Every referenced secret needs its record.
        assert!(attach_secret_sources(&mut candidate.clone(), &records[..1]).is_err());
        attach_secret_sources(&mut candidate, &records).unwrap();
        assert_eq!(candidate.context.secret_sources.len(), 2);
        let binding = SourceReviewBinding {
            device_id: "device",
            source: &source,
            tool_call_id: "command-call",
            turn_id: "turn",
            lease_token: session.lease_token,
            tool_name: "command_run",
            action_json,
            descriptor_json,
            risk: CapabilityRiskTier::R3,
            input_kind: ApprovalInputKind::ExactCall,
            input_revision: 1,
            expires_at_unix_ms: 60_000,
        };
        let authorize = |records: &[SecretSourceRecord]| {
            authorize_source_review_egress(
                &candidate,
                &binding,
                &session,
                None,
                &delegation,
                &destination,
                10,
                records,
            )
        };
        // A resumed review restores the quoted records with its evidence.
        let mut resumed = candidate.clone();
        resumed.context.secret_sources.clear();
        crate::approval_review::ReviewContextBinding::from_candidate(&candidate)
            .restore(&mut resumed, &session)
            .unwrap();
        assert_eq!(resumed, candidate);
        let authorized = authorize(&records).unwrap();
        assert!(authorized.prompt.contains("owner_entered_secrets"));
        assert!(authorized.prompt.contains("to call api.example.com"));
        assert!(authorized.prompt.contains("for the staging API"));
        for message in [&root_message, &answer] {
            assert!(
                authorized
                    .source_audit
                    .envelope_ids
                    .contains(&exported_id(&authorized, message)),
                "{}",
                message.message_id
            );
        }
        // The record in another conversation must be supplied and unchanged.
        assert!(authorize(&records[1..]).is_err());
        let mut changed = records.clone();
        changed[0].message.text = "Use <secret:abcdefghijklmnop> for anything".into();
        assert!(authorize(&changed).is_err());
        // A record in the reviewed conversation must still be there as quoted.
        let mut edited = session.clone();
        edited.conversation.remove(1);
        assert!(
            authorize_source_review_egress(
                &candidate,
                &binding,
                &edited,
                None,
                &delegation,
                &destination,
                10,
                &records,
            )
            .is_err()
        );
    }

    #[test]
    fn selected_concrete_review_uses_the_session_delegation_and_exact_action_device() {
        let mut session = source_review_session();
        session.device_id.clear();
        session
            .bind_agent_request_targets(vec!["device-a".into(), "device-b".into()])
            .unwrap();
        let source = ApprovalSource::ConcreteCall {
            call_id: "native-call".into(),
            grant_id: "grant".into(),
        };
        assert!(authorize_projected_source_on_device(&session, source.clone(), "device-a").is_ok());
        assert!(authorize_projected_source_on_device(&session, source.clone(), "device-b").is_ok());
        assert!(authorize_projected_source_on_device(&session, source, "outside-request").is_err());
    }

    #[test]
    fn subagent_reviews_use_the_main_agents_latest_assignment() {
        let mut session = source_review_session();
        let assignment = session.conversation[0].clone();
        session.conversation_id = "child".into();
        session.trigger_origin = crate::session::TriggerOrigin::SubAgentMailbox;
        session.agent_role = crate::subagent::AgentRole::subagent_for_test("conversation");
        for source in [
            ApprovalSource::ManagerCommand {
                work_id: "12".into(),
            },
            ApprovalSource::ConcreteCall {
                call_id: "command-call".into(),
                grant_id: "grant".into(),
            },
        ] {
            let authorized = authorize_projected_source(&session, source).unwrap();
            assert!(authorized.prompt.contains(&assignment.text));
            // The prompt is generated once per candidate and carries no digest.
            assert!(matches!(&authorized.prompt_envelope.content,
                ContentRef::Projection { projection, size_bytes, .. }
                    if projection == "approval-prompt"
                        && *size_bytes == authorized.prompt.len() as u64));
            assert!(
                authorized
                    .source_audit
                    .envelope_ids
                    .contains(&exported_id(&authorized, &assignment))
            );
        }
        // Without an assignment the action has no basis.
        session
            .conversation
            .retain(|message| message.role != ChatRole::User);
        assert!(
            authorize_projected_source(
                &session,
                ApprovalSource::ManagerCommand {
                    work_id: "12".into()
                }
            )
            .is_err()
        );
    }

    #[test]
    fn source_reviews_export_current_attachment_projections_without_restoring_bodies() {
        for source in [
            ApprovalSource::ManagerCommand {
                work_id: "12".into(),
            },
            ApprovalSource::ConcreteCall {
                call_id: "command-call".into(),
                grant_id: "grant".into(),
            },
        ] {
            for projection in review_projections() {
                let mut session = source_review_session();
                session.conversation.push(projection.clone());
                let authorized = authorize_projected_source(&session, source.clone())
                    .unwrap_or_else(|error| {
                        panic!("{source:?} {}: {error:?}", projection.message_id)
                    });
                assert!(
                    authorized
                        .source_audit
                        .envelope_ids
                        .contains(&exported_id(&authorized, &projection))
                );
                assert_eq!(
                    authorized.source_audit.total_bytes,
                    session
                        .conversation
                        .iter()
                        .map(|message| message_content_bytes(message).unwrap().len())
                        .sum::<usize>()
                );
                assert!(!authorized.prompt.contains("original-private-body"));
                assert!(!authorized.prompt.contains("original_envelope"));
                if projection
                    .attachment_read
                    .as_ref()
                    .is_some_and(|receipt| receipt.released)
                {
                    assert!(!authorized.prompt.contains("current-ui-evidence"));
                    assert!(authorized.prompt.contains("its body was released"));
                } else if projection.attachment_read.is_some() {
                    assert!(authorized.prompt.contains("current-ui-evidence"));
                }
            }
        }
    }

    #[test]
    fn completed_command_receipt_outlives_execution_reference_without_widening_other_content() {
        let mut session = source_review_session();
        let mut parent = ChatMessage::agent_tool_calls(
            "old-call",
            "",
            vec![ToolCallRef {
                id: "completed-call".into(),
                name: "command_run".into(),
                arguments_json: "{}".into(),
            }],
        );
        parent.data_envelope = Some(envelope_for(&parent, Sensitivity::Sensitive));
        let mut receipt = ChatMessage::tool_result(
            "completion",
            "completed-call",
            r#"{"exit_code":0,"stdout":"done"}"#,
        );
        receipt.tool_ok = Some(true);
        receipt.data_envelope = Some(envelope_for(&receipt, Sensitivity::Sensitive));
        receipt
            .data_envelope
            .as_mut()
            .unwrap()
            .provenance
            .source_tool_name = "command_run".into();
        receipt
            .data_envelope
            .as_mut()
            .unwrap()
            .retention
            .expires_at_unix_ms = Some(1);
        session.conversation.extend([parent, receipt.clone()]);
        let source = ApprovalSource::ConcreteCall {
            call_id: "command-call".into(),
            grant_id: "grant".into(),
        };
        assert!(authorize_projected_source(&session, source.clone()).is_ok());
        session
            .conversation
            .last_mut()
            .unwrap()
            .text
            .push_str("tampered");
        assert!(authorize_projected_source(&session, source.clone()).is_err());
        *session.conversation.last_mut().unwrap() = receipt.clone();
        session
            .conversation
            .last_mut()
            .unwrap()
            .data_envelope
            .as_mut()
            .unwrap()
            .sensitivity = Sensitivity::Secret;
        assert!(authorize_projected_source(&session, source.clone()).is_err());
        *session.conversation.last_mut().unwrap() = receipt;
        session.conversation.last_mut().unwrap().tool_ok = None;
        assert!(
            !authorize_projected_source(&session, source.clone())
                .unwrap()
                .prompt
                .contains("stdout")
        );
        let message = session.conversation.last_mut().unwrap();
        message.text = serde_json::to_string(&desk_agent_protocol::OperationOutput::Exec(
            desk_agent_protocol::ExecOutput {
                started: true,
                exit_code: Some(0),
                termination_signal: None,
                failure: None,
                diagnostics: vec![],
                duration_ms: 5,
                redactions: vec![],
                file_changes: None,
                streams: desk_agent_protocol::ExecOutputStreams::Split {
                    stdout: "ok".into(),
                    stderr: String::new(),
                    stdout_total_bytes: 2,
                    stderr_total_bytes: 0,
                    stdout_truncated: false,
                    stderr_truncated: false,
                },
            },
        ))
        .unwrap();
        message.role = ChatRole::UntrustedOutput;
        message.background_task_id = Some("completed-work".into());
        message.data_envelope = Some(envelope_for(message, Sensitivity::Sensitive));
        message
            .data_envelope
            .as_mut()
            .unwrap()
            .provenance
            .source_tool_name = "command_run".into();
        message
            .data_envelope
            .as_mut()
            .unwrap()
            .retention
            .expires_at_unix_ms = Some(1);
        assert!(authorize_projected_source(&session, source.clone()).is_ok());
        session.execution_state = crate::session::ExecutionState::Executing {
            action: crate::session::ActionIdentity::agent_exec(1, "completed-work", "execution"),
            run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
        };
        assert!(
            !authorize_projected_source(&session, source)
                .unwrap()
                .prompt
                .contains("redactions_applied")
        );
    }

    /// A command that settled within `command_stop` is recorded under its own
    /// receipt as the stop call's result; it stays reviewable after its
    /// window like the command's own completion. Another tool's call does not
    /// adopt a command receipt.
    #[test]
    fn a_command_receipt_settled_by_stop_task_outlives_its_window() {
        for (tool, kept) in [("command_stop", true), ("command_read_output", false)] {
            let mut session = source_review_session();
            let mut parent = ChatMessage::agent_tool_calls(
                "old-call",
                "",
                vec![ToolCallRef {
                    id: "stop-call".into(),
                    name: tool.into(),
                    arguments_json: "{}".into(),
                }],
            );
            parent.data_envelope = Some(envelope_for(&parent, Sensitivity::Sensitive));
            let mut receipt = ChatMessage::tool_result(
                "signal-exec:task:done",
                "stop-call",
                r#"{"exit_code":143,"stdout":"stopped service"}"#,
            );
            receipt.tool_ok = Some(true);
            receipt.data_envelope = Some(envelope_for(&receipt, Sensitivity::Sensitive));
            let envelope = receipt.data_envelope.as_mut().unwrap();
            envelope.provenance.source_tool_name = "command_run".into();
            envelope.retention.expires_at_unix_ms = Some(1);
            session.conversation.extend([parent, receipt]);
            let source = ApprovalSource::ConcreteCall {
                call_id: "command-call".into(),
                grant_id: "grant".into(),
            };
            assert_eq!(
                authorize_projected_source(&session, source)
                    .unwrap()
                    .prompt
                    .contains("stopped service"),
                kept,
                "{tool}"
            );
        }
    }

    #[test]
    fn attachment_projections_still_require_exact_current_authorized_labels() {
        for projection in review_projections() {
            let mut session = source_review_session();
            session.conversation.push(projection.clone());
            let source = ApprovalSource::ConcreteCall {
                call_id: "command-call".into(),
                grant_id: "grant".into(),
            };
            for invalid in 0..6 {
                let message = session.conversation.last_mut().unwrap();
                *message = projection.clone();
                match invalid {
                    0 => message.text.push_str("tampered"),
                    1 => message.data_envelope = None,
                    2 => message.data_envelope.as_mut().unwrap().sensitivity = Sensitivity::Secret,
                    3 => {
                        message
                            .data_envelope
                            .as_mut()
                            .unwrap()
                            .retention
                            .expires_at_unix_ms = Some(1)
                    }
                    4 => {
                        let (ContentRef::ImmutableBlob { size_bytes, .. }
                        | ContentRef::Projection { size_bytes, .. }) =
                            &mut message.data_envelope.as_mut().unwrap().content
                        else {
                            panic!("expected projected content")
                        };
                        *size_bytes += 1;
                    }
                    5 => message.set_image(Some("data:image/png;base64,aW1hZ2U=".into())),
                    _ => unreachable!(),
                }
                if matches!(invalid, 3 | 5) {
                    let message = message.clone();
                    let authorized = authorize_projected_source(&session, source.clone()).unwrap();
                    assert!(
                        !authorized
                            .source_audit
                            .envelope_ids
                            .contains(&exported_id(&authorized, &message))
                    );
                    continue;
                }
                assert!(
                    matches!(
                        authorize_projected_source(&session, source.clone()),
                        Err(ApprovalReviewError::InvalidContext)
                    ),
                    "projection {} accepted invalid case {invalid}",
                    projection.message_id
                );
            }
        }
    }

    #[test]
    fn exact_review_requires_original_exportable_sources() {
        let now_unix_ms = desk_utils::datetime::parse_rfc3339("2026-09-23T00:00:10Z")
            .map(desk_utils::datetime::unix_millis)
            .unwrap() as u64;
        let destination = DestinationIdentity::Model {
            connection_id: "review-connection".into(),
            connection_revision: 1,
            model_id: "review-model".into(),
            profile_revision: 1,
        };
        let delegation = ApprovalDelegation::new(
            "delegation".into(),
            "conversation".into(),
            "owner".into(),
            "device".into(),
            "owner-open".into(),
            1,
        )
        .unwrap();
        let exact = r#"{"path":"report.txt","content":"Updated"}"#;
        let request = PermissionRequest {
            input_source: None,
            schema_version: PERMISSION_REQUEST_SCHEMA_VERSION,
            request_id: "request".into(),
            input_revision: 1,
            state: PermissionRequestState::Pending,
            items: vec![GrantRequestItem {
                item_id: "write".into(),
                provider_id: "file.workspace".into(),
                tool_name: "write_text_file".into(),
                expected_effect: CapabilityEffect::WriteArtifact,
                resource_scope: vec!["directory:home".into()],
                operation_scope: vec!["write_text_file".into()],
                export_destinations: vec![],
                canonical_input_json: Some(exact.into()),
                canonical_input_digest_sha256: Some(format!(
                    "{:x}",
                    Sha256::digest(exact.as_bytes())
                )),
                command_confirmation: None,
                selected_device_target: None,
                launch_confirmation: None,
                skill_materialize_confirmation: None,
                suggested_max_uses: 1,
                reason: "Update the report".into(),
            }],
            created_at: "2026-09-23T00:00:00Z".into(),
            group: None,
        };
        let mut session = PersistedAgentSession::new(
            "conversation",
            "owner",
            "device",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-09-23T00:00:00Z",
        );
        session.surface = AgentSessionSurface::AiAgent;
        session.input_revision = 1;
        let mut user = ChatMessage::text("user", ChatRole::User, "Update the report");
        user.data_envelope = Some(envelope_for(&user, Sensitivity::UserContent));
        let mut agent = ChatMessage::agent_tool_calls(
            "assistant",
            "",
            vec![ToolCallRef {
                id: "write".into(),
                name: "write_text_file".into(),
                arguments_json: exact.into(),
            }],
        );
        agent.data_envelope = Some(envelope_for(&agent, Sensitivity::UserContent));
        session.conversation.push(user);
        session.conversation.push(agent);
        session.conversation.extend(review_projections());
        session.add_permission_request(request.clone()).unwrap();
        let authority = vec![ApprovalAuthorityFact {
            source: ApprovalSource::PermissionItem {
                request_id: "request".into(),
                item_id: "write".into(),
            },
            status: ApprovalAuthorityStatus::Pending,
            decision_event_id: None,
            active_grant_ids: vec![],
            dispatch_ids: vec![],
        }];
        let candidate = permission_review_candidate(PermissionReviewInput {
            session: &session,
            request: &request,
            item_id: "write",
            delegation: &delegation,
            goal: None,
            descriptor_json: r#"{"tool_name":"write_text_file","provider_id":"file.workspace"}"#,
            risk: CapabilityRiskTier::R2,
            input_kind: ApprovalInputKind::ExactCall,
            current_authority: authority,
            now_unix_ms,
        })
        .unwrap();
        let authorized = authorize_permission_review_egress(
            &candidate,
            &session,
            &request,
            None,
            &delegation,
            &destination,
            now_unix_ms,
            &[],
        )
        .unwrap();
        assert!(!authorized.prompt.contains(&candidate.candidate_id));

        let first = crate::approval_review::ReviewAttemptState::default();
        let second = first
            .next(crate::approval_review::ReviewFormatIssue::UnexpectedFields)
            .unwrap();
        let first_request = authorized
            .model_request_for_attempt(&candidate, &first)
            .unwrap();
        let corrected = authorized
            .model_request_for_attempt(&candidate, &second)
            .unwrap();
        assert_eq!(first_request.messages[1], corrected.messages[1]);
        assert_eq!(
            first_request.messages[1].data_envelope,
            corrected.messages[1].data_envelope
        );
        // Evidence is numbered by position; each number shows the aliases of
        // the message it quotes.
        let mut aliased = authorized.clone();
        let quoted = &candidate.context.evidence[1].event_id;
        aliased
            .ui_references
            .register_attachment("att_quoted", quoted)
            .unwrap();
        let state = serde_json::to_value(
            aliased
                .model_request(&candidate)
                .unwrap()
                .ui_references
                .unwrap(),
        )
        .unwrap();
        // The host's secret snapshot travels with the authorized review into
        // every attempt's request and its egress projection.
        assert!(authorized.known_secrets.is_empty());
        let mut with_secrets = authorized.clone();
        with_secrets.known_secrets = std::sync::Arc::new(crate::redaction::KnownSecrets::new([(
            "abcdefghijklmnop".to_owned(),
            "Update the report".to_owned(),
        )]));
        let secret_request = with_secrets
            .model_request_for_attempt(&candidate, &first)
            .unwrap();
        assert!(std::sync::Arc::ptr_eq(
            &secret_request.known_secrets,
            &with_secrets.known_secrets
        ));
        let projected = crate::ui_model_ids::project_request(&secret_request);
        assert!(
            projected.messages[1]
                .text
                .contains("<secret:abcdefghijklmnop>")
        );
        assert!(!projected.messages[1].text.contains("Update the report"));
        let sources = state["entries"]["att1"]["sources"].as_array().unwrap();
        assert!(sources.contains(&serde_json::json!({"Message":"ev2"})));
        assert!(sources.contains(&serde_json::json!({"Message":quoted})));
        assert!(!sources.contains(&serde_json::json!({"Message":"ev1"})));
        assert_ne!(
            crate::approval_review::reviewer_request_digest(&first_request).unwrap(),
            crate::approval_review::reviewer_request_digest(&corrected).unwrap()
        );
        assert!(
            corrected.messages[0]
                .text
                .contains("SERVER FORMAT CORRECTION")
        );
        let mut changed_candidate = candidate.clone();
        changed_candidate.action_sha256 = "0".repeat(64);
        assert!(
            authorized
                .model_request_for_attempt(&changed_candidate, &second)
                .is_err()
        );
        assert_eq!(authorized.source_audit.envelope_ids.len(), 5);
        assert!(!authorized.prompt.contains("original-private-body"));
        assert_eq!(authorized.prompt_audit.envelope_ids.len(), 1);

        let goal = crate::goal::GoalRun::new(
            "approved-goal".into(),
            session.conversation_id.clone(),
            session.actor_id.clone(),
            crate::dynamic_run::AgentInputTarget::fixed(session.device_id.clone()),
            session.device_id.clone(),
            "Finish the report and deliver the updated artifact".into(),
            "user".into(),
            crate::goal::GoalOpening::AiRequestApproved {
                request_id: "goal-proposal".into(),
                decision_event_id: "goal-decision".into(),
            },
            crate::goal::GoalModelBinding::from_destination(&destination).unwrap(),
            session.input_revision,
            now_unix_ms - 1000,
            crate::goal::GoalLimits::default(),
        )
        .unwrap();
        assert!(!session.conversation[0].text.contains(&goal.goal_text));
        let for_goal = permission_review_candidate(PermissionReviewInput {
            session: &session,
            request: &request,
            item_id: "write",
            delegation: &delegation,
            goal: Some(&goal),
            descriptor_json: &candidate.descriptor_json,
            risk: candidate.risk,
            input_kind: candidate.input_kind,
            current_authority: candidate.context.current_authority.clone(),
            now_unix_ms,
        })
        .unwrap();
        let reviewed = authorize_permission_review_egress(
            &for_goal,
            &session,
            &request,
            Some(&goal),
            &delegation,
            &destination,
            now_unix_ms,
            &[],
        )
        .unwrap();
        assert!(reviewed.prompt.contains(&goal.goal_text));
        let mut changed = goal.clone();
        changed.goal_revision += 1;
        assert!(
            authorize_permission_review_egress(
                &for_goal,
                &session,
                &request,
                Some(&changed),
                &delegation,
                &destination,
                now_unix_ms,
                &[],
            )
            .is_err()
        );
        let mut unlabeled = session.clone();
        unlabeled.conversation[0].data_envelope = None;
        assert!(
            authorize_permission_review_egress(
                &for_goal,
                &unlabeled,
                &request,
                Some(&goal),
                &delegation,
                &destination,
                now_unix_ms,
                &[],
            )
            .is_err()
        );

        let old_pause = "not executed: waiting for user permission decision";
        session.conversation.push(ChatMessage::tool_result(
            "skipped",
            "describe-call",
            old_pause,
        ));
        let mut contaminated = candidate.clone();
        contaminated.context.evidence.push(ApprovalEvidence {
            event_id: "skipped".into(),
            trust: ApprovalEvidenceTrust::UntrustedContent,
            text: old_pause.into(),
        });
        assert!(matches!(
            authorize_permission_review_egress(
                &contaminated,
                &session,
                &request,
                None,
                &delegation,
                &destination,
                10,
                &[],
            ),
            Err(ApprovalReviewError::InvalidContext)
        ));
        session.conversation.pop();

        session.conversation[0].data_envelope = None;
        assert!(matches!(
            authorize_permission_review_egress(
                &candidate,
                &session,
                &request,
                None,
                &delegation,
                &destination,
                10,
                &[],
            ),
            Err(ApprovalReviewError::InvalidContext)
        ));
        session.conversation[0].data_envelope =
            Some(envelope_for(&session.conversation[0], Sensitivity::Secret));
        assert!(matches!(
            authorize_permission_review_egress(
                &candidate,
                &session,
                &request,
                None,
                &delegation,
                &destination,
                10,
                &[],
            ),
            Err(ApprovalReviewError::InvalidContext)
        ));
    }

    #[test]
    fn manager_command_export_requires_the_held_turn_and_exact_work_binding() {
        let destination = DestinationIdentity::Model {
            connection_id: "review-connection".into(),
            connection_revision: 1,
            model_id: "review-model".into(),
            profile_revision: 1,
        };
        let delegation = ApprovalDelegation::new(
            "delegation".into(),
            "conversation".into(),
            "owner".into(),
            "device".into(),
            "owner-open".into(),
            1,
        )
        .unwrap();
        let mut session = PersistedAgentSession::new(
            "conversation",
            "owner",
            "device",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-09-23T00:00:00Z",
        );
        session.surface = AgentSessionSurface::AiAgent;
        session.input_revision = 1;
        session.latest_input_seq = 1;
        session
            .begin_turn(
                "turn",
                None,
                None,
                1,
                session.scope_snapshot.clone(),
                "2026-09-23T00:00:00Z",
            )
            .unwrap();
        let mut user = ChatMessage::text("user", ChatRole::User, "Run the approved check");
        user.data_envelope = Some(envelope_for(&user, Sensitivity::UserContent));
        let mut agent = ChatMessage::agent_tool_calls(
            "assistant",
            "",
            vec![ToolCallRef {
                id: "command-call".into(),
                name: "command_run".into(),
                arguments_json: r#"{"shell":"powershell","command":"Get-Date"}"#.into(),
            }],
        );
        agent.turn_id = Some("turn".into());
        agent.data_envelope = Some(envelope_for(&agent, Sensitivity::UserContent));
        session.conversation.extend([user, agent]);
        let source = ApprovalSource::ManagerCommand {
            work_id: "12".into(),
        };
        let action_json = r#"{"shell":"powershell","command":"Get-Date"}"#;
        let descriptor_json = r#"{"tool_name":"command_run","provider_id":"manager.exec"}"#;
        let candidate = source_review_candidate(SourceReviewInput {
            session: &session,
            delegation: &delegation,
            goal: None,
            source: source.clone(),
            tool_name: "command_run",
            descriptor_json,
            risk: CapabilityRiskTier::R3,
            input_kind: ApprovalInputKind::ExactCall,
            action_json,
            expires_at_unix_ms: 60_000,
            current_authority: vec![ApprovalAuthorityFact {
                source: source.clone(),
                status: ApprovalAuthorityStatus::Pending,
                decision_event_id: None,
                active_grant_ids: vec![],
                dispatch_ids: vec![],
            }],
            now_unix_ms: 10,
            skill_base: None,
        })
        .unwrap();
        let binding = SourceReviewBinding {
            device_id: &session.device_id,
            source: &source,
            tool_call_id: "command-call",
            turn_id: "turn",
            lease_token: session.lease_token,
            tool_name: "command_run",
            action_json,
            descriptor_json,
            risk: CapabilityRiskTier::R3,
            input_kind: ApprovalInputKind::ExactCall,
            input_revision: 1,
            expires_at_unix_ms: 60_000,
        };
        assert!(
            authorize_source_review_egress(
                &candidate,
                &binding,
                &session,
                None,
                &delegation,
                &destination,
                10,
                &[],
            )
            .is_ok()
        );
        let changed_action = SourceReviewBinding {
            action_json: r#"{"shell":"powershell","command":"Remove-Item report.txt"}"#,
            ..binding
        };
        assert!(
            authorize_source_review_egress(
                &candidate,
                &changed_action,
                &session,
                None,
                &delegation,
                &destination,
                10,
                &[],
            )
            .is_err()
        );
        session.lease_token += 1;
        assert!(
            authorize_source_review_egress(
                &candidate,
                &binding,
                &session,
                None,
                &delegation,
                &destination,
                10,
                &[],
            )
            .is_err()
        );
    }

    #[test]
    fn df_frozen_command_roots_enter_egress_before_send_and_trace_denial_provenance() {
        let now_unix_ms = desk_utils::datetime::parse_rfc3339("2026-11-17T00:00:10Z")
            .map(desk_utils::datetime::unix_millis)
            .unwrap() as u64;
        let destination = DestinationIdentity::Model {
            connection_id: "review-connection".into(),
            connection_revision: 1,
            model_id: "review-model".into(),
            profile_revision: 1,
        };
        let delegation = ApprovalDelegation::new(
            "delegation".into(),
            "conversation".into(),
            "owner".into(),
            "device".into(),
            "owner-open".into(),
            1,
        )
        .unwrap();
        let mut session = PersistedAgentSession::new(
            "conversation",
            "owner",
            "device",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-11-17T00:00:00Z",
        );
        session.surface = AgentSessionSurface::AiAgent;
        session.input_revision = 1;
        session.latest_input_seq = 1;
        session
            .begin_turn(
                "turn",
                None,
                None,
                1,
                session.scope_snapshot.clone(),
                "2026-11-17T00:00:00Z",
            )
            .unwrap();
        let subject = session
            .file_scope_subject("owner", "device", "conversation")
            .unwrap();
        let dir_ref = desk_agent_protocol::computer_use::ObjectRef {
            token: "dir-tok".into(),
            object_kind: desk_agent_protocol::computer_use::ObjectKind::Directory,
            snapshot_id: "snap-1".into(),
        };
        let rev = session.file_scope.revision();
        session
            .file_scope
            .propose(
                &subject,
                rev,
                crate::file_scope::DirectoryProposal {
                    request_id: "dir-req-1".into(),
                    requested_path: "/Users/alice/project".into(),
                    canonical_path: "/Users/alice/project".into(),
                    directory: dir_ref.clone(),
                    purpose: "work".into(),
                    source: crate::file_scope::DirectoryConsentSource::ModelProposal,
                    source_directory_handle: None,
                },
                1,
            )
            .unwrap();
        session
            .file_scope
            .decide(&subject, rev + 1, "dir-req-1", true, 1)
            .unwrap();

        let canonical = serde_json::json!({
            "schema_version": desk_agent_protocol::exec::COMMAND_DRAFT_SCHEMA_VERSION,
            "shell": "bash",
            "command": "make build",
            "timeout_ms": 5000
        })
        .to_string();
        let mut command_policy = crate::command_confirmation::test_policy();
        command_policy.actor_id = "owner".into();
        command_policy.target_device_id = "device".into();
        command_policy.directory_grants =
            crate::file_scope::TrustedDirectoryGrants::from_session(&session, "device", 1);
        command_policy.exec_sandbox = crate::command_confirmation::DeviceExecSandbox::for_test(
            desk_agent_protocol::exec::ExecSandboxSupport::Supported,
            desk_agent_protocol::exec::ExecIdentity {
                elevated: false,
                system: false,
                root: false,
            },
            "macos",
        );
        let confirmation = command_policy.prepare(&canonical, 1).unwrap();
        let request = PermissionRequest {
            input_source: None,
            schema_version: PERMISSION_REQUEST_SCHEMA_VERSION,
            request_id: "request".into(),
            input_revision: 1,
            state: PermissionRequestState::Pending,
            items: vec![GrantRequestItem {
                item_id: "call-exec".into(),
                provider_id: "manager.exec".into(),
                tool_name: crate::tool_names::COMMAND_RUN.into(),
                expected_effect: CapabilityEffect::RunCommand,
                resource_scope: confirmation.resource_scope().unwrap(),
                operation_scope: vec!["command_run".into()],
                export_destinations: vec![],
                canonical_input_json: Some(canonical.clone()),
                canonical_input_digest_sha256: Some(format!(
                    "{:x}",
                    Sha256::digest(canonical.as_bytes())
                )),
                command_confirmation: Some(confirmation),
                selected_device_target: None,
                launch_confirmation: None,
                skill_materialize_confirmation: None,
                suggested_max_uses: 1,
                reason: "Run the build".into(),
            }],
            created_at: "2026-11-17T00:00:00Z".into(),
            group: None,
        };
        let mut user = ChatMessage::text("user", ChatRole::User, "Run the build");
        user.data_envelope = Some(envelope_for(&user, Sensitivity::UserContent));
        let mut agent = ChatMessage::agent_tool_calls(
            "assistant",
            "",
            vec![ToolCallRef {
                id: "call-exec".into(),
                name: crate::tool_names::COMMAND_RUN.into(),
                arguments_json: canonical,
            }],
        );
        agent.turn_id = Some("turn".into());
        agent.data_envelope = Some(envelope_for(&agent, Sensitivity::UserContent));
        session.conversation.extend([user, agent]);
        session.add_permission_request(request.clone()).unwrap();

        // Neither the user message nor the command mentions `/Users/alice/project`;
        // it appears ONLY as a frozen write root in command_confirmation.
        let source = ApprovalSource::PermissionItem {
            request_id: "request".into(),
            item_id: "call-exec".into(),
        };
        let descriptor_json = serde_json::json!({
            "tool_name": "command_run",
            "provider_id": "manager.exec",
            "description": "exec",
            "effect": "mutating",
            "risk_tier": "r3"
        })
        .to_string();
        let candidate = permission_review_candidate(PermissionReviewInput {
            session: &session,
            request: &request,
            item_id: "call-exec",
            delegation: &delegation,
            goal: None,
            descriptor_json: &descriptor_json,
            risk: CapabilityRiskTier::R3,
            input_kind: ApprovalInputKind::ExactCall,
            current_authority: vec![ApprovalAuthorityFact {
                source,
                status: ApprovalAuthorityStatus::Pending,
                decision_event_id: None,
                active_grant_ids: vec![],
                dispatch_ids: vec![],
            }],
            now_unix_ms,
        })
        .unwrap();

        let authorized = authorize_permission_review_egress(
            &candidate,
            &session,
            &request,
            None,
            &delegation,
            &destination,
            now_unix_ms,
            &[],
        )
        .expect("frozen write root must be authorized before sending");
        assert!(authorized.prompt.contains("/Users/alice/project"));
        assert!(
            authorized
                .prompt_envelope
                .provenance
                .source_envelope_ids
                .iter()
                .any(|id| id.starts_with("approval-export-dir-")),
            "frozen write root must enter pre-send egress lineage"
        );

        // Denial provenance reuses the same ReviewedStoredText::Directory entry.
        let provenance =
            crate::proposal_review::provenance::ReviewProvenance::from_candidate(&candidate);
        assert!(provenance.verifiable);
        assert!(provenance.stored.iter().any(|item| matches!(
            item,
            crate::proposal_review::provenance::ReviewedStoredText::Directory {
                request_id,
                path,
            } if request_id == "dir-req-1" && path == "/Users/alice/project"
        )));
    }

    #[test]
    fn egress_allows_answered_owner_question_as_owner_instruction_only() {
        use desk_agent_protocol::ai_agent::owner_question::{OwnerAnswer, OwnerQuestionResult};
        let mut session = source_review_session();
        let call = crate::chat::ToolCall {
            id: "ask-call".into(),
            name: crate::tool_names::ASK_USER.into(),
            arguments_json: r#"{"questions":[{"question":"Which dir?"}]}"#.into(),
        };
        let mut issuing = ChatMessage::agent_tool_calls("ask-issuer", "", vec![call.to_ref()])
            .with_turn_id("turn");
        issuing.data_envelope = Some(envelope_for(&issuing, Sensitivity::UserContent));
        session.conversation.push(issuing);
        let questions = crate::owner_question::parse(&call).unwrap();
        session.decision_pause = Some(
            crate::owner_question::publish(
                &mut session,
                &call,
                "ask-issuer",
                "wait-egress".into(),
                1,
                None,
                questions,
            )
            .unwrap(),
        );
        let answer_label = crate::model_message_labels::model_bound_user_message(
            "owner-response-wait-egress".into(),
            "Run in subdirectory".into(),
            DestinationIdentity::Model {
                connection_id: "review-connection".into(),
                connection_revision: 1,
                model_id: "review-model".into(),
                profile_revision: 1,
            },
        )
        .unwrap()
        .data_envelope;
        crate::owner_question::insert_result(
            &mut session,
            &OwnerQuestionResult::Answered {
                answers: vec![OwnerAnswer::Text {
                    value: "Run in subdirectory".into(),
                }],
            },
            answer_label.as_ref(),
        )
        .unwrap();
        session.owner_question.as_mut().unwrap().open = false;

        let source = ApprovalSource::OssCommand {
            request_id: "command-request".into(),
        };
        let authorized = authorize_projected_source(&session, source.clone())
            .expect("answered ask_user with OwnerInstruction must pass egress");
        assert!(authorized.prompt.contains("Run in subdirectory"));

        let delegation = ApprovalDelegation::new(
            "delegation".into(),
            "conversation".into(),
            "owner".into(),
            "device".into(),
            "owner-open".into(),
            1,
        )
        .unwrap();
        let destination = DestinationIdentity::Model {
            connection_id: "review-connection".into(),
            connection_revision: 1,
            model_id: "review-model".into(),
            profile_revision: 1,
        };
        let action_json = r#"{"shell":"powershell","command":"Get-Date"}"#;
        let descriptor_json = r#"{"tool_name":"command_run","provider_id":"manager.exec"}"#;
        let mut bad_candidate = crate::approval_review::source_review_candidate_for_device(
            SourceReviewInput {
                session: &session,
                delegation: &delegation,
                goal: None,
                source: source.clone(),
                tool_name: "command_run",
                descriptor_json,
                risk: CapabilityRiskTier::R3,
                input_kind: ApprovalInputKind::ExactCall,
                action_json,
                expires_at_unix_ms: 60_000,
                current_authority: vec![ApprovalAuthorityFact {
                    source,
                    status: ApprovalAuthorityStatus::Pending,
                    decision_event_id: None,
                    active_grant_ids: vec![],
                    dispatch_ids: vec![],
                }],
                now_unix_ms: 10,
                skill_base: None,
            },
            "device",
        )
        .unwrap();
        let answer_entry = bad_candidate
            .context
            .evidence
            .iter_mut()
            .find(|e| e.event_id == "question-result-wait-egress")
            .unwrap();
        assert_eq!(answer_entry.trust, ApprovalEvidenceTrust::OwnerInstruction);
        answer_entry.trust = ApprovalEvidenceTrust::UntrustedContent;
        assert!(
            authorize_source_review_egress(
                &bad_candidate,
                &SourceReviewBinding {
                    device_id: "device",
                    source: &bad_candidate.source,
                    tool_call_id: "command-call",
                    turn_id: "turn",
                    lease_token: session.lease_token,
                    tool_name: &bad_candidate.tool_name,
                    action_json: &bad_candidate.action_json,
                    descriptor_json: &bad_candidate.descriptor_json,
                    risk: bad_candidate.risk,
                    input_kind: bad_candidate.input_kind,
                    input_revision: bad_candidate.input_revision,
                    expires_at_unix_ms: bad_candidate.expires_at_unix_ms,
                },
                &session,
                None,
                &delegation,
                &destination,
                10,
                &[],
            )
            .is_err()
        );
    }
}
