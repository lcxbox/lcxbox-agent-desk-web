//! Durable, conversation-bound directory consent, independent of tool grants.
//!
//! Hosts must authenticate the owner and validate the device-issued directory
//! before calling this reducer. Persist changes under the session store's CAS
//! transaction; this module does not provide a distributed lock or dispatch
//! authority. A scope match never grants read egress or a file mutation.

use desk_agent_protocol::computer_use::{ObjectKind, ObjectRef};
use serde::{Deserialize, Serialize};

use crate::session::{AgentSessionSurface, PersistedAgentSession};

pub mod transaction;
pub(crate) mod windows_path;

pub fn approved_directories(
    session: &PersistedAgentSession,
    now_unix_ms: u64,
) -> Result<Vec<ObjectRef>, FileScopeError> {
    approved_device_directories(session, &session.device_id, now_unix_ms)
}

/// The conversation's own approved directories on a device. A child and its
/// main conversation approve directories independently.
pub fn approved_device_directories(
    session: &PersistedAgentSession,
    device_id: &str,
    now_unix_ms: u64,
) -> Result<Vec<ObjectRef>, FileScopeError> {
    own_device_directories(session, device_id, now_unix_ms)
}

/// One directory a session currently has approved on a device, as trusted
/// command policy input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedDirectoryGrant {
    pub directory_request_id: String,
    pub canonical_path: String,
    pub directory: ObjectRef,
}

/// The session's currently approved directories on one device. Built only from an authoritative session, so a caller
/// without one cannot produce it; command policy requires it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedDirectoryGrants {
    device_id: String,
    grants: Vec<TrustedDirectoryGrant>,
}

impl TrustedDirectoryGrants {
    /// Derive the grants for `device_id`, ordered by directory request id. A
    /// session whose file scope does not cover the device (another surface or
    /// device) contributes no own approvals, exactly as directory selection
    /// finds none there.
    pub fn from_session(
        session: &PersistedAgentSession,
        device_id: &str,
        now_unix_ms: u64,
    ) -> Self {
        let mut grants = Vec::new();
        if let Ok(subject) =
            session.file_scope_subject(&session.actor_id, device_id, &session.conversation_id)
        {
            for record in session.file_scope.records() {
                if let Ok(directory) = session.file_scope.approved_directory(
                    &subject,
                    session.file_scope.revision(),
                    &record.proposal.request_id,
                    now_unix_ms,
                ) {
                    grants.push(TrustedDirectoryGrant {
                        directory_request_id: record.proposal.request_id.clone(),
                        canonical_path: record.proposal.canonical_path.clone(),
                        directory: directory.clone(),
                    });
                }
            }
        }
        grants.sort_by(|a, b| a.directory_request_id.cmp(&b.directory_request_id));
        grants.dedup_by(|a, b| a.directory_request_id == b.directory_request_id);
        Self {
            device_id: device_id.into(),
            grants,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(device_id: &str, grants: Vec<TrustedDirectoryGrant>) -> Self {
        Self {
            device_id: device_id.into(),
            grants,
        }
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    pub fn grants(&self) -> &[TrustedDirectoryGrant] {
        &self.grants
    }

    /// The approval with this id, while it still names this directory.
    pub fn find(
        &self,
        directory_request_id: &str,
        directory: &ObjectRef,
    ) -> Option<&TrustedDirectoryGrant> {
        self.grants.iter().find(|grant| {
            grant.directory_request_id == directory_request_id && grant.directory == *directory
        })
    }
}

fn own_device_directories(
    session: &PersistedAgentSession,
    device_id: &str,
    now_unix_ms: u64,
) -> Result<Vec<ObjectRef>, FileScopeError> {
    let subject =
        session.file_scope_subject(&session.actor_id, device_id, &session.conversation_id)?;
    Ok(session
        .file_scope
        .records()
        .iter()
        .filter_map(|record| {
            session
                .file_scope
                .approved_directory(
                    &subject,
                    session.file_scope.revision(),
                    &record.proposal.request_id,
                    now_unix_ms,
                )
                .ok()
                .cloned()
        })
        .collect())
}

/// Record an owner-approved directory on `session` the way an owner decision
/// would, for host tests that need an approved conversation directory.
#[cfg(any(test, feature = "test-support"))]
pub fn approve_for_test(
    session: &mut PersistedAgentSession,
    device_id: &str,
    request_id: &str,
    directory: ObjectRef,
) {
    session.surface = AgentSessionSurface::AiAgent;
    let subject = session
        .file_scope_subject(&session.actor_id, device_id, &session.conversation_id)
        .expect("test session owns its file scope");
    let path = format!("/work/{request_id}");
    let revision = session.file_scope.revision();
    session
        .file_scope
        .propose(
            &subject,
            revision,
            DirectoryProposal {
                source_directory_handle: None,
                request_id: request_id.into(),
                requested_path: path.clone(),
                canonical_path: path,
                directory,
                purpose: "Test directory".into(),
                source: DirectoryConsentSource::ModelProposal,
            },
            1,
        )
        .expect("valid test proposal");
    session
        .file_scope
        .decide(&subject, revision + 1, request_id, true, 1)
        .expect("test approval");
}

pub fn requires_directory_scope(tool_name: &str) -> bool {
    crate::provider_preflight::ArtifactCallPreflight::supports(tool_name)
        || tool_name == crate::tool_names::MATERIALIZE_SKILL_BUNDLE
        || crate::provider_preflight::text_file::TextMutationPreflight::supports(tool_name)
        || matches!(
            tool_name,
            "patch_numbers_copy"
                | "replace_pages_copy_body"
                | "patch_keynote_copy"
                | "patch_powerpoint_copy"
                | "replace_word_copy_body"
                | "patch_excel_copy"
        )
}

/// Resolve an output selector only against durable, approved conversation roots.
/// Omission is unambiguous only when exactly one live root exists.
pub fn select_output_directory(
    session: &PersistedAgentSession,
    call: &crate::chat::ToolCall,
    now_unix_ms: u64,
) -> Result<ObjectRef, FileScopeError> {
    select_device_directory(session, &session.device_id, call, now_unix_ms)
}

pub fn select_device_directory(
    session: &PersistedAgentSession,
    device_id: &str,
    call: &crate::chat::ToolCall,
    now_unix_ms: u64,
) -> Result<ObjectRef, FileScopeError> {
    if call.name == crate::work_directory::TOOL {
        return crate::work_directory::parent(session, device_id, call, now_unix_ms)
            .ok_or(FileScopeError::NotApproved);
    }
    let subject =
        session.file_scope_subject(&session.actor_id, device_id, &session.conversation_id)?;
    let value: serde_json::Value =
        serde_json::from_str(&call.arguments_json).map_err(|_| FileScopeError::InvalidProposal)?;
    if let Some(id) = value.get("directory_request_id") {
        let id = id
            .as_str()
            .filter(|id| valid_id(id))
            .ok_or(FileScopeError::InvalidProposal)?;
        return session
            .file_scope
            .approved_directory(&subject, session.file_scope.revision(), id, now_unix_ms)
            .cloned();
    }
    let mut refs = session.file_scope.records().iter().filter_map(|record| {
        session
            .file_scope
            .approved_directory(
                &subject,
                session.file_scope.revision(),
                &record.proposal.request_id,
                now_unix_ms,
            )
            .ok()
    });
    let selected = refs.next().ok_or(FileScopeError::NotApproved)?.clone();
    if refs.next().is_some() {
        return Err(FileScopeError::InvalidProposal);
    }
    Ok(selected)
}

/// Extra directory boundary for file creation, never a replacement for an exact
/// tool grant. Call against the authoritative session inside issuance/dispatch
/// transactions so a revoked root cannot survive in a cached tool selection.
pub fn validate_artifact_scope(
    session: &PersistedAgentSession,
    tool_name: &str,
    resources: &[String],
    now_unix_ms: u64,
) -> Result<(), FileScopeError> {
    validate_device_artifact_scope(
        session,
        &session.device_id,
        tool_name,
        resources,
        now_unix_ms,
    )
}

pub fn validate_device_artifact_scope(
    session: &PersistedAgentSession,
    device_id: &str,
    tool_name: &str,
    resources: &[String],
    now_unix_ms: u64,
) -> Result<(), FileScopeError> {
    if tool_name == crate::work_directory::TOOL {
        return crate::work_directory::validate_scope(session, device_id, resources, now_unix_ms);
    }
    let expected_resources = if tool_name == crate::tool_names::CONVERT_DOCUMENT {
        2
    } else if crate::provider_preflight::ArtifactCallPreflight::supports(tool_name)
        || tool_name == crate::tool_names::MATERIALIZE_SKILL_BUNDLE
    {
        1
    } else if crate::provider_preflight::text_file::TextMutationPreflight::supports(tool_name)
        || matches!(
            tool_name,
            "patch_numbers_copy"
                | "replace_pages_copy_body"
                | "patch_keynote_copy"
                | "patch_powerpoint_copy"
                | "replace_word_copy_body"
                | "patch_excel_copy"
        )
    {
        // The other exact reference is the selected source file/live target.
        // Its independent preflight still owns source identity validation.
        2
    } else {
        return Ok(());
    };
    let subject =
        session.file_scope_subject(&session.actor_id, device_id, &session.conversation_id)?;
    if resources.len() != expected_resources {
        return Err(FileScopeError::NotApproved);
    }
    let own = session.file_scope.records().iter().filter_map(|record| {
        session
            .file_scope
            .approved_directory(
                &subject,
                session.file_scope.revision(),
                &record.proposal.request_id,
                now_unix_ms,
            )
            .ok()
    });
    for reference in own {
        let labels =
            crate::capability_grant::fresh_object_resource_scope(std::slice::from_ref(reference));
        if labels.len() == 1
            && resources
                .iter()
                .filter(|resource| *resource == &labels[0])
                .count()
                == 1
        {
            return Ok(());
        }
    }
    Err(FileScopeError::NotApproved)
}

pub const MAX_SESSION_DIRECTORY_RECORDS: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileScopeSubject {
    pub actor_id: String,
    pub device_id: String,
    /// The trusted, subject-namespaced storage identity, not a browser tab id.
    pub conversation_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectoryConsentSource {
    ModelProposal,
    OwnerSelection,
}

/// Metadata returned by an authenticated device resolution, not model input.
/// The exact canonical path is shown to the owner before confirmation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectoryProposal {
    #[serde(default)]
    pub source_directory_handle: Option<String>,
    pub request_id: String,
    pub requested_path: String,
    pub canonical_path: String,
    pub directory: ObjectRef,
    pub purpose: String,
    pub source: DirectoryConsentSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectoryConsentState {
    Pending,
    Approved,
    Rejected,
    Revoked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectoryConsent {
    pub device_id: String,
    pub proposal: DirectoryProposal,
    pub state: DirectoryConsentState,
    pub review_context: Option<crate::directory_review::DirectoryReviewContext>,
    pub decision: Option<crate::directory_review::DirectoryDecision>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileScopeOwner {
    actor_id: String,
    conversation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionFileScope {
    owner: Option<FileScopeOwner>,
    revision: u64,
    records: Vec<DirectoryConsent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileScopeError {
    WrongSubject,
    InvalidProposal,
    StaleRevision,
    RequestConflict,
    InvalidTransition,
    CapacityExceeded,
    NotApproved,
}

impl SessionFileScope {
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn records(&self) -> &[DirectoryConsent] {
        &self.records
    }

    pub(crate) fn records_mut(&mut self) -> &mut [DirectoryConsent] {
        &mut self.records
    }

    #[cfg(test)]
    /// Call only in the transaction that retains the immutable operation ledger.
    /// Hosts must replay that ledger before applying an incoming request, so
    /// pruning metadata cannot make an old proposal a new authorization.
    pub fn archive_terminal_records(&mut self) {
        self.records.retain(|record| {
            matches!(
                record.state,
                DirectoryConsentState::Pending | DirectoryConsentState::Approved
            )
        });
    }

    fn check_subject(&self, subject: &FileScopeSubject) -> Result<(), FileScopeError> {
        if [
            &subject.actor_id,
            &subject.device_id,
            &subject.conversation_id,
        ]
        .iter()
        .any(|value| !valid_id(value))
            || self.owner.as_ref().is_some_and(|bound| {
                bound.actor_id != subject.actor_id
                    || bound.conversation_id != subject.conversation_id
            })
        {
            return Err(FileScopeError::WrongSubject);
        }
        Ok(())
    }

    fn next_revision(&self, expected: u64) -> Result<u64, FileScopeError> {
        if self.revision != expected {
            return Err(FileScopeError::StaleRevision);
        }
        self.revision
            .checked_add(1)
            .ok_or(FileScopeError::StaleRevision)
    }

    /// Retrying an identical proposal never resets its decision or renews it.
    pub fn propose(
        &mut self,
        subject: &FileScopeSubject,
        expected_revision: u64,
        proposal: DirectoryProposal,
        now_unix_ms: u64,
    ) -> Result<bool, FileScopeError> {
        self.check_subject(subject)?;
        validate_proposal(&proposal, now_unix_ms)?;
        if let Some(existing) = self
            .records
            .iter()
            .find(|record| record.proposal.request_id == proposal.request_id)
        {
            if existing.device_id != subject.device_id {
                return Err(FileScopeError::WrongSubject);
            }
            return if existing.proposal == proposal {
                Ok(false)
            } else {
                Err(FileScopeError::RequestConflict)
            };
        }
        let revision = self.next_revision(expected_revision)?;
        if self.records.len() >= MAX_SESSION_DIRECTORY_RECORDS {
            return Err(FileScopeError::CapacityExceeded);
        }
        self.records.push(DirectoryConsent {
            device_id: subject.device_id.clone(),
            proposal,
            state: DirectoryConsentState::Pending,
            review_context: None,
            decision: None,
        });
        self.owner = Some(FileScopeOwner {
            actor_id: subject.actor_id.clone(),
            conversation_id: subject.conversation_id.clone(),
        });
        self.revision = revision;
        Ok(true)
    }

    /// The owner confirms the immutable device-resolved proposal, not a path
    /// supplied again by the model. Manual selection uses this same transition.
    pub fn decide(
        &mut self,
        subject: &FileScopeSubject,
        expected_revision: u64,
        request_id: &str,
        approve: bool,
        now_unix_ms: u64,
    ) -> Result<bool, FileScopeError> {
        self.check_subject(subject)?;
        let index = self.index(subject, request_id)?;
        let desired = if approve {
            DirectoryConsentState::Approved
        } else {
            DirectoryConsentState::Rejected
        };
        let record = &self.records[index];
        if approve {
            validate_proposal(&record.proposal, now_unix_ms)?;
        }
        if record.state == desired {
            return Ok(false);
        }
        if record.state != DirectoryConsentState::Pending {
            return Err(FileScopeError::InvalidTransition);
        }
        let revision = self.next_revision(expected_revision)?;
        self.records[index].state = desired;
        self.revision = revision;
        Ok(true)
    }

    /// Rejects a pending model request the owner withdrew by stopping its
    /// conversation, recording `decision`. Returns whether it was pending.
    pub fn withdraw_pending(
        &mut self,
        request_id: &str,
        decision: crate::directory_review::DirectoryDecision,
    ) -> bool {
        let Some(record) = self.records.iter_mut().find(|record| {
            record.proposal.request_id == request_id
                && record.state == DirectoryConsentState::Pending
        }) else {
            return false;
        };
        let Some(revision) = self.revision.checked_add(1) else {
            return false;
        };
        record.state = DirectoryConsentState::Rejected;
        record.decision = Some(decision);
        self.revision = revision;
        true
    }

    /// Cancellation and revocation invalidate even previously frozen revisions.
    pub fn revoke(
        &mut self,
        subject: &FileScopeSubject,
        expected_revision: u64,
        request_id: &str,
    ) -> Result<bool, FileScopeError> {
        self.check_subject(subject)?;
        let index = self.index(subject, request_id)?;
        let state = self.records[index].state;
        if state == DirectoryConsentState::Revoked {
            return Ok(false);
        }
        if state == DirectoryConsentState::Rejected {
            return Err(FileScopeError::InvalidTransition);
        }
        let revision = self.next_revision(expected_revision)?;
        self.records[index].state = DirectoryConsentState::Revoked;
        self.revision = revision;
        Ok(true)
    }

    /// Returns only the exact approved root. Child resolution must be done by
    /// the device using directory handles, never a textual path-prefix check.
    /// Callers must separately validate tool grants and the device identity.
    pub fn approved_directory(
        &self,
        subject: &FileScopeSubject,
        expected_revision: u64,
        request_id: &str,
        now_unix_ms: u64,
    ) -> Result<&ObjectRef, FileScopeError> {
        Ok(&self
            .approved_directory_record(subject, expected_revision, request_id, now_unix_ms)?
            .proposal
            .directory)
    }

    pub fn approved_directory_record(
        &self,
        subject: &FileScopeSubject,
        expected_revision: u64,
        request_id: &str,
        now_unix_ms: u64,
    ) -> Result<&DirectoryConsent, FileScopeError> {
        self.check_subject(subject)?;
        if self.revision != expected_revision {
            return Err(FileScopeError::StaleRevision);
        }
        let record = &self.records[self.index(subject, request_id)?];
        if record.state != DirectoryConsentState::Approved {
            return Err(FileScopeError::NotApproved);
        }
        validate_proposal(&record.proposal, now_unix_ms)?;
        Ok(record)
    }

    pub fn live_approved_directory_authority(
        &self,
        subject: &FileScopeSubject,
        min_revision: u64,
        request_id: &str,
        now_unix_ms: u64,
    ) -> Result<
        (
            u64,
            desk_agent_protocol::capability_grant::DirectoryConsentAuthority,
            &ObjectRef,
        ),
        FileScopeError,
    > {
        self.check_subject(subject)?;
        if self.revision < min_revision {
            return Err(FileScopeError::StaleRevision);
        }
        let record = &self.records[self.index(subject, request_id)?];
        if record.state != DirectoryConsentState::Approved {
            return Err(FileScopeError::NotApproved);
        }
        validate_proposal(&record.proposal, now_unix_ms)?;
        let consent_source =
            directory_consent_authority(record).ok_or(FileScopeError::NotApproved)?;
        Ok((self.revision, consent_source, &record.proposal.directory))
    }

    fn index(&self, subject: &FileScopeSubject, request_id: &str) -> Result<usize, FileScopeError> {
        let index = self
            .records
            .iter()
            .position(|record| record.proposal.request_id == request_id)
            .ok_or(FileScopeError::NotApproved)?;
        if self.records[index].device_id != subject.device_id {
            return Err(FileScopeError::WrongSubject);
        }
        Ok(index)
    }
}

impl PersistedAgentSession {
    /// The host must first authenticate this actor as the device owner.
    pub fn file_scope_subject(
        &self,
        actor_id: &str,
        device_id: &str,
        conversation_id: &str,
    ) -> Result<FileScopeSubject, FileScopeError> {
        if self.surface != AgentSessionSurface::AiAgent
            || self.actor_id != actor_id
            || self.conversation_id != conversation_id
        {
            return Err(FileScopeError::WrongSubject);
        }
        let subject = FileScopeSubject {
            actor_id: actor_id.into(),
            device_id: device_id.into(),
            conversation_id: conversation_id.into(),
        };
        let storage_device = self
            .client_conversation_id
            .as_deref()
            .map_or(device_id, |id| transaction::storage_device_id(&subject, id));
        if self.device_id != storage_device
            && !(self.device_id.is_empty()
                && self.agent_role.subagent().is_some()
                && self.admits_agent_device(device_id))
        {
            return Err(FileScopeError::WrongSubject);
        }
        self.file_scope.check_subject(&subject)?;
        Ok(subject)
    }

    /// A subagent has no client conversation intent; its own conversation is
    /// the owner's control selector, never a grant from its main conversation.
    pub fn file_scope_selector(&self) -> Option<&str> {
        if self.surface != AgentSessionSurface::AiAgent {
            return None;
        }
        if let Some(identity) = self.agent_role.subagent() {
            if self.client_conversation_id.is_some()
                || identity.validate(&self.conversation_id).is_err()
            {
                return None;
            }
            Some(&self.conversation_id)
        } else {
            self.client_conversation_id.as_deref()
        }
    }
}

fn valid_id(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}

pub fn directory_consent_authority(
    record: &DirectoryConsent,
) -> Option<desk_agent_protocol::capability_grant::DirectoryConsentAuthority> {
    use crate::dynamic_run::PermissionDecisionSource;
    use desk_agent_protocol::capability_grant::DirectoryConsentAuthority;

    if record.state != DirectoryConsentState::Approved {
        return None;
    }
    match (
        record.proposal.source,
        record.decision.as_ref().map(|d| &d.source),
    ) {
        (DirectoryConsentSource::OwnerSelection, None)
        | (DirectoryConsentSource::OwnerSelection, Some(PermissionDecisionSource::UserDecision)) => {
            Some(DirectoryConsentAuthority::OwnerSelection)
        }
        (DirectoryConsentSource::ModelProposal, Some(PermissionDecisionSource::UserDecision)) => {
            Some(DirectoryConsentAuthority::UserDecision)
        }
        (
            DirectoryConsentSource::ModelProposal,
            Some(PermissionDecisionSource::AutomaticReview { .. }),
        ) => Some(DirectoryConsentAuthority::AiApproval),
        _ => None,
    }
}

fn validate_proposal(proposal: &DirectoryProposal, _now: u64) -> Result<(), FileScopeError> {
    if !valid_id(&proposal.request_id)
        || !valid_id(&proposal.directory.token)
        || !valid_id(&proposal.directory.snapshot_id)
        || proposal.directory.object_kind != ObjectKind::Directory
        || proposal.canonical_path.trim().is_empty()
        || proposal.requested_path.trim().is_empty()
        || proposal.requested_path.len() > 4096
        || proposal.requested_path.chars().any(char::is_control)
        || proposal.canonical_path.len() > 4096
        || proposal.canonical_path.chars().any(char::is_control)
        || proposal.purpose.trim().is_empty()
        || proposal.purpose.len() > 2048
        || proposal.purpose.chars().any(char::is_control)
    {
        return Err(FileScopeError::InvalidProposal);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
