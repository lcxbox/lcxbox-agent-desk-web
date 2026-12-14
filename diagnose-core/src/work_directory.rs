//! A parent object used for exclusive creation never grants directory browsing.
use crate::{
    chat::{ToolCall, ToolSpec},
    directory_review::DirectoryDecision,
    dynamic_run::{
        PermissionDecidedEvent, PermissionDecisionSource, PermissionItemDecision, PermissionRequest,
    },
    file_scope::{
        DirectoryConsentSource, DirectoryConsentState, DirectoryProposal, FileScopeError,
        MAX_SESSION_DIRECTORY_RECORDS,
    },
    registry::{RegisteredTool, ToolEffect},
    session::PersistedAgentSession,
};
use desk_agent_protocol::{
    AgentError, AgentErrorKind, Capability,
    computer_use::{
        ComputerActionCompleted, ComputerActionOutput, ComputerActionResultClass,
        FileDirectoryResolveParams, ObjectKind, ObjectRef,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::json;

pub const TOOL: &str = "create_work_directory";

pub(crate) fn tool() -> RegisteredTool {
    RegisteredTool {
        spec: ToolSpec {
            name: TOOL.into(),
            description: "Request one exact action to create a new empty child directory and approve only that child for conversation browsing, text search and non-credential text reading. Use the existing absolute canonical parent and one safe name. No parent access, existing directories, shell commands, or subsequent writes are authorized. For an existing directory use request_directory. Wait for the result and use only handles in CURRENT CONVERSATION DIRECTORIES.".into(),
            parameters_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["parent_path", "name", "purpose"],
                "properties": {
                    "parent_path": {"type": "string", "minLength": 1, "maxLength": 4096},
                    "name": {"type": "string", "minLength": 1, "maxLength": 200},
                    "purpose": {"type": "string", "minLength": 1, "maxLength": 2048}
                }
            }),
        },
        required_device_capability: Some(Capability::WorkDirectoryCreateConfirmed),
        effect: ToolEffect::Mutating,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    pub parent_path: String,
    pub name: String,
    pub purpose: String,
}

impl Input {
    fn path(&self) -> String {
        child_path(&self.parent_path, &self.name)
    }
}

pub fn child_path(parent: &str, name: &str) -> String {
    let sep = if parent.starts_with('/') { '/' } else { '\\' };
    if parent.ends_with(sep) {
        format!("{parent}{name}")
    } else {
        format!("{parent}{sep}{name}")
    }
}

pub fn valid_leaf(name: &str) -> bool {
    !name.trim().is_empty()
        && name.len() <= 200
        && !name.ends_with(['.', ' '])
        && !name
            .chars()
            .any(|c| c.is_control() || r#"\/:*?"<>|"#.contains(c))
        && !matches!(
            name.split('.')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_uppercase()
                .as_str(),
            "CON"
                | "PRN"
                | "NUL"
                | "AUX"
                | "CONIN$"
                | "CONOUT$"
                | "COM1"
                | "COM2"
                | "COM3"
                | "COM4"
                | "COM5"
                | "COM6"
                | "COM7"
                | "COM8"
                | "COM9"
                | "LPT1"
                | "LPT2"
                | "LPT3"
                | "LPT4"
                | "LPT5"
                | "LPT6"
                | "LPT7"
                | "LPT8"
                | "LPT9"
        )
}

pub(crate) fn invalid() -> AgentError {
    AgentError {
        kind: AgentErrorKind::InvalidInput,
        message: "Call create_work_directory alone with an existing canonical absolute parent, one new safe directory name and a purpose. No parent access was granted.".into(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

pub(crate) fn parse(call: &ToolCall) -> Result<Input, AgentError> {
    let mut input: Input = serde_json::from_str(&call.arguments_json).map_err(|_| invalid())?;
    // Match the verbatim drive path that the Windows worker returns from canonicalize.
    if matches!(input.parent_path.as_bytes(), [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic())
    {
        input.parent_path.insert_str(0, r"\\?\");
    }
    if !valid_leaf(&input.name)
        || input.parent_path.is_empty()
        || input.parent_path.ends_with(['/', '\\'])
        || input.path().len() > 4096
        || input.parent_path.chars().any(char::is_control)
        || input.purpose.trim().is_empty()
        || input.purpose.len() > 2048
        || input.purpose.chars().any(char::is_control)
    {
        return Err(invalid());
    }
    Ok(input)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Intent {
    device: String,
    call_id: String,
    input: Input,
    anchor: ObjectRef,
    input_revision: u64,
    control_revision: u64,
    scope_revision: u64,
    decision: Option<DirectoryDecision>,
    grant_id: Option<String>,
    grant_expires: u64,
    rejected: bool,
    refusals: Vec<(String, String)>,
}

pub(crate) fn expiry(reference: &ObjectRef) -> Option<u64> {
    desk_utils::datetime::parse_rfc3339(&reference.expires_at)
        .ok()
        .map(desk_utils::datetime::unix_millis)
        .and_then(|n| u64::try_from(n).ok())
}

impl Intent {
    fn current(&self, session: &PersistedAgentSession, device: &str, now: u64) -> bool {
        !self.rejected
            && self.device == device
            && self.input_revision == session.input_revision
            && self.control_revision == session.control_revision
            && self.scope_revision == session.file_scope.revision()
            && self
                .decision
                .as_ref()
                .is_none_or(|_| self.grant_expires > now)
            && expiry(&self.anchor).is_some_and(|t| t > now)
    }
    fn scope(&self) -> Vec<String> {
        crate::capability_grant::fresh_object_resource_scope(std::slice::from_ref(&self.anchor))
    }
}

pub(crate) fn parent(
    session: &PersistedAgentSession,
    device: &str,
    call: &ToolCall,
    now: u64,
) -> Option<ObjectRef> {
    let intent = session.work_directory.as_deref()?;
    (intent.current(session, device, now) && intent.input == parse(call).ok()?)
        .then(|| intent.anchor.clone())
}
pub(crate) fn validate_scope(
    session: &PersistedAgentSession,
    device: &str,
    resources: &[String],
    now: u64,
) -> Result<(), FileScopeError> {
    session
        .work_directory
        .as_deref()
        .filter(|i| i.current(session, device, now) && i.scope() == resources)
        .map(|_| ())
        .ok_or(FileScopeError::NotApproved)
}

/// A new exact parent is resolved once, before the permission item is created.
pub(crate) async fn prepare(
    session: &mut PersistedAgentSession,
    tools: &dyn crate::seam::ToolSeam,
    call: &ToolCall,
    now: u64,
) -> Result<bool, AgentError> {
    if session.permission_requests.len() >= crate::dynamic_run::MAX_PERMISSION_REQUESTS
        || !session
            .agent_role
            .allows_effect(ToolEffect::DirectoryPlanning)
        || !session.trigger_origin.allows_new_mutation()
        || session.file_scope.records().len() >= MAX_SESSION_DIRECTORY_RECORDS
    {
        return Err(invalid());
    }
    let (device, target, input) = if session.uses_request_device_tools() {
        let (target, native) = crate::request_devices::split_device_call(call)?;
        (
            session
                .agent_request_device(&target)
                .ok_or_else(invalid)?
                .device_id
                .clone(),
            Some(target),
            parse(&native)?,
        )
    } else {
        (session.device_id.clone(), None, parse(call)?)
    };
    session
        .file_scope_subject(&session.actor_id, &device, &session.conversation_id)
        .map_err(|_| invalid())?;
    if let Some(intent) = session.work_directory.as_ref() {
        if intent.call_id == call.id {
            return if intent.current(session, &device, now) && intent.input == input {
                Ok(false)
            } else {
                Err(invalid())
            };
        }
        if refused(session, &device, &input.path()) {
            return Err(invalid());
        }
    }
    let refusals = session
        .work_directory
        .as_deref()
        .filter(|i| i.input_revision == session.input_revision)
        .map(|i| i.refusals.clone())
        .unwrap_or_default();
    if refusals.len() >= MAX_SESSION_DIRECTORY_RECORDS {
        return Err(invalid());
    }
    if session.file_scope.records().iter().any(|r| {
        r.state == DirectoryConsentState::Rejected
            && r.device_id == device
            && r.proposal.canonical_path == input.path()
            && r.review_context
                .as_ref()
                .is_some_and(|c| c.input_revision == session.input_revision)
    }) {
        return Err(invalid());
    }
    let candidate = FileDirectoryResolveParams::CreationParent {
        path: input.parent_path.clone(),
        name: input.name.clone(),
    };
    let resolved = if let Some(target) = target {
        let (actual, resolved) = tools
            .resolve_request_device_directory(session, &target, &candidate)
            .await?;
        if actual != device {
            return Err(invalid());
        }
        resolved
    } else {
        tools.resolve_directory_candidate(&candidate).await?
    };
    if resolved.canonical_path != input.parent_path
        || resolved.directory.object_kind != ObjectKind::Directory
        || expiry(&resolved.directory).is_none_or(|t| t <= now)
    {
        return Err(invalid());
    }
    session.work_directory = Some(Box::new(Intent {
        device,
        call_id: call.id.clone(),
        input,
        anchor: resolved.directory,
        input_revision: session.input_revision,
        control_revision: session.control_revision,
        scope_revision: session.file_scope.revision(),
        decision: None,
        grant_id: None,
        grant_expires: 0,
        rejected: false,
        refusals,
    }));
    Ok(true)
}

pub(crate) fn decide(
    intent: &mut Option<Box<Intent>>,
    request: &PermissionRequest,
    event: &PermissionDecidedEvent,
) {
    let Some(intent) = intent.as_mut() else {
        return;
    };
    if request.input_revision != intent.input_revision
        || intent.decision.is_some()
        || intent.rejected
    {
        return;
    }
    let Some(item) = request
        .items
        .iter()
        .find(|i| i.tool_name == TOOL && i.resource_scope == intent.scope())
    else {
        return;
    };
    let Some(result) = event.items.iter().find(|d| d.item_id == item.item_id) else {
        return;
    };
    let actor = event.decision_source.item_actor(&item.item_id);
    let allowed = matches!(
        actor,
        crate::dynamic_run::PermissionDecisionActor::Owner
            | crate::dynamic_run::PermissionDecisionActor::AiApproval
    );
    if let PermissionItemDecision::Approve {
        max_uses: 1,
        ttl_seconds,
        ..
    } = &result.decision
        && allowed
        && let Ok(timestamp) = desk_utils::datetime::parse_rfc3339(&event.event.created_at)
    {
        intent.grant_id = Some(crate::permission_grant::permission_item_grant_id(
            &event.event.run_id,
            request,
            &item.item_id,
        ));
        intent.grant_expires =
            (timestamp.as_millisecond() as u64).saturating_add(u64::from(*ttl_seconds) * 1000);
        let review = match &event.decision_source {
            PermissionDecisionSource::AutomaticReview { reviews, .. } => {
                reviews.iter().find(|r| r.item_id == item.item_id)
            }
            _ => None,
        };
        intent.decision = Some(DirectoryDecision {
            source: event.decision_source.clone(),
            reason: review.map_or_else(
                || "Approved exclusive creation and access to the new directory.".into(),
                |r| r.reason.clone(),
            ),
            candidate_id: review.map(|r| r.candidate_id.clone()),
        });
    } else {
        intent.rejected = true;
        if allowed && matches!(result.decision, PermissionItemDecision::Deny) {
            intent
                .refusals
                .push((intent.device.clone(), intent.input.path()));
        }
    }
}

/// Cancels only the outstanding registration. A granted directory is revoked independently.
pub fn revoke(session: &mut PersistedAgentSession, grant_id: &str) -> bool {
    if let Some(intent) = session.work_directory.as_mut()
        && intent.grant_id.as_deref() == Some(grant_id)
        && intent.decision.take().is_some()
    {
        intent.rejected = true;
        return true;
    }
    false
}

pub fn validate_receipt(parent: &str, name: &str, receipt: &ComputerActionCompleted) -> bool {
    match (&receipt.output, receipt.result) {
        (
            Some(ComputerActionOutput::WorkDirectory(created)),
            ComputerActionResultClass::Verified,
        ) => {
            matches!(receipt.facts.as_slice(),[fact] if fact.index==0&&fact.changed&&fact.verified)
                && created.canonical_path == child_path(parent, name)
                && created.directory.object_kind == ObjectKind::Directory
                && !created.directory.token.is_empty()
                && !created.directory.snapshot_id.is_empty()
        }
        (None, result) => result != ComputerActionResultClass::Verified,
        _ => false,
    }
}

/// Consume the original eligible receipt once. Late observations are data only.
pub(crate) fn register(
    session: &mut PersistedAgentSession,
    call_id: &str,
    receipt: &ComputerActionCompleted,
    now: u64,
) -> bool {
    let Some(intent) = session.work_directory.as_deref() else {
        return false;
    };
    if intent.call_id != call_id
        || !intent.current(session, &intent.device, now)
        || !validate_receipt(&intent.input.parent_path, &intent.input.name, receipt)
    {
        return false;
    }
    let Some(ComputerActionOutput::WorkDirectory(created)) = &receipt.output else {
        return false;
    };
    let Some(decision) = intent.decision.as_ref() else {
        return false;
    };
    let Ok(subject) =
        session.file_scope_subject(&session.actor_id, &intent.device, &session.conversation_id)
    else {
        return false;
    };
    let id = crate::native_ids::stable(
        crate::native_ids::Kind::DirectoryRequest,
        &("work-directory", &session.conversation_id, call_id),
    );
    let proposal = DirectoryProposal {
        request_id: id.clone(),
        requested_path: intent.input.path(),
        canonical_path: created.canonical_path.clone(),
        directory: created.directory.clone(),
        purpose: intent.input.purpose.clone(),
        source: DirectoryConsentSource::ModelProposal,
        source_directory_handle: None,
    };
    let mut scope = session.file_scope.clone();
    if scope.propose(&subject, intent.scope_revision, proposal, now) != Ok(true)
        || scope.decide(&subject, scope.revision(), &id, true, now) != Ok(true)
    {
        return false;
    }
    let Some(record) = scope.records_mut().last_mut() else {
        return false;
    };
    record.decision = Some(decision.clone());
    session.file_scope = scope;
    session.work_directory.as_mut().unwrap().decision = None;
    true
}

pub(crate) fn refused(session: &PersistedAgentSession, device: &str, path: &str) -> bool {
    session.work_directory.as_deref().is_some_and(|i| {
        i.input_revision == session.input_revision
            && i.refusals.iter().any(|(d, p)| d == device && p == path)
    })
}

pub fn approved(session: &PersistedAgentSession, call_id: &str, device: &str, now: u64) -> bool {
    session.work_directory.as_deref().is_some_and(|i| {
        i.call_id == call_id && i.decision.is_some() && i.current(session, device, now)
    })
}

pub fn eligible(
    receipt: &ComputerActionCompleted,
    grant: &desk_agent_protocol::capability_grant::CapabilityGrant,
    deadline: &str,
    now: u64,
) -> bool {
    matches!(receipt.output, Some(ComputerActionOutput::WorkDirectory(_)))
        && receipt.result == ComputerActionResultClass::Verified
        && grant.tool_name == TOOL
        && grant.revoked_at_unix_ms.is_none()
        && grant.expires_at_unix_ms > now
        && desk_utils::datetime::parse_rfc3339(deadline)
            .is_ok_and(|t| t.as_millisecond() > now as i64)
}

pub fn approved_background(
    session: &PersistedAgentSession,
    turn: &str,
    server_call: &str,
    device: &str,
    now: u64,
) -> bool {
    session.work_directory.as_deref().is_some_and(|i| {
        crate::native_ids::background_action(&session.conversation_id, turn, &i.call_id)
            == server_call
            && approved(session, &i.call_id, device, now)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::{
        AgentScope,
        capability_grant::DirectoryConsentAuthority,
        computer_use::{ComputerActionStepFact, FileDirectoryResolveOutput},
    };
    const NOW: u64 = 1_800_000_000_000;

    fn reference(token: &str) -> ObjectRef {
        ObjectRef {
            token: token.into(),
            snapshot_id: "worker:1".into(),
            object_kind: ObjectKind::Directory,
            expires_at: if token == "parent" {
                "2030-01-01T00:00:00Z".into()
            } else {
                String::new()
            },
        }
    }

    fn fixture() -> (PersistedAgentSession, ComputerActionCompleted) {
        let mut session = PersistedAgentSession::new(
            "conversation",
            "owner",
            "device",
            1,
            AgentScope {
                granted: vec![Capability::WorkDirectoryCreateConfirmed],
                expires_at: None,
                policy_name: None,
            },
            "2026-12-14T00:00:00Z",
        );
        session.adopt_client_metadata(
            Some("request"),
            crate::session::AgentSessionSurface::AiAgent,
        );
        session.work_directory = Some(Box::new(Intent {
            device: "device".into(),
            call_id: "create".into(),
            input: Input {
                parent_path: "/home".into(),
                name: "reports".into(),
                purpose: "Write reports".into(),
            },
            anchor: reference("parent"),
            input_revision: session.input_revision,
            control_revision: session.control_revision,
            scope_revision: 0,
            grant_id: Some("grant".into()),
            grant_expires: NOW + 100_000,
            decision: Some(DirectoryDecision {
                source: PermissionDecisionSource::UserDecision,
                reason: "approved".into(),
                candidate_id: None,
            }),
            rejected: false,
            refusals: vec![],
        }));
        let receipt = ComputerActionCompleted {
            work_id: "1".into(),
            action_request_id: "action".into(),
            execution_generation: "generation".into(),
            result: ComputerActionResultClass::Verified,
            facts: vec![ComputerActionStepFact {
                index: 0,
                changed: true,
                verified: true,
                summary: "created".into(),
            }],
            message: None,
            output: Some(ComputerActionOutput::WorkDirectory(
                FileDirectoryResolveOutput {
                    canonical_path: "/home/reports".into(),
                    directory: reference("child"),
                },
            )),
        };
        (session, receipt)
    }

    #[test]
    fn only_real_child_can_be_registered_and_revocation_survives_replay() {
        let (mut session, receipt) = fixture();
        let call = crate::native_ids::background_action("conversation", "turn", "create");
        assert!(approved_background(&session, "turn", &call, "device", NOW));
        assert!(!approved_background(
            &session, "turn", "create", "device", NOW
        ));
        assert!(session.file_scope.records().is_empty());
        assert!(!register(&mut session, "other", &receipt, NOW));
        assert!(register(&mut session, "create", &receipt, NOW));
        let [record] = session.file_scope.records() else {
            panic!()
        };
        assert_eq!(record.proposal.directory, reference("child"));
        assert_eq!(
            crate::file_scope::directory_consent_authority(record),
            Some(DirectoryConsentAuthority::UserDecision)
        );
        let id = record.proposal.request_id.clone();
        let subject = session
            .file_scope_subject("owner", "device", "conversation")
            .unwrap();
        session
            .file_scope
            .revoke(&subject, session.file_scope.revision(), &id)
            .unwrap();
        assert!(!register(&mut session, "create", &receipt, NOW));
        assert_eq!(
            session.file_scope.records()[0].state,
            DirectoryConsentState::Revoked
        );
    }

    #[test]
    fn revocation_and_expiry_before_registration_are_terminal() {
        let (mut session, receipt) = fixture();
        assert!(!revoke(&mut session, "unrelated"));
        assert!(revoke(&mut session, "grant"));
        assert!(!revoke(&mut session, "grant"));
        assert!(!register(&mut session, "create", &receipt, NOW));
        let (mut session, receipt) = fixture();
        assert!(!register(&mut session, "create", &receipt, NOW + 100_000));
        assert!(session.file_scope.records().is_empty());
    }

    #[test]
    fn changed_control_expired_input_or_missing_joint_decision_never_grants_access() {
        for n in 0..5 {
            let (mut session, mut receipt) = fixture();
            match n {
                0 => session.control_revision += 1,
                1 => session.input_revision += 1,
                2 => session.work_directory.as_mut().unwrap().decision = None,
                3 => receipt.result = ComputerActionResultClass::OutcomeUnknown,
                _ => {
                    session.work_directory.as_mut().unwrap().anchor.expires_at =
                        "2020-01-01T00:00:00Z".into()
                }
            }
            assert!(!register(&mut session, "create", &receipt, NOW));
            assert!(session.file_scope.records().is_empty());
        }
    }

    #[test]
    fn windows_drive_parent_uses_the_workers_canonical_spelling() {
        for path in [r"C:\Users\Owner", r"\\?\C:\Users\Owner"] {
            let input =
                parse(&ToolCall {
                    id: "create".into(),
                    name: TOOL.into(),
                    arguments_json:
                        json!({"parent_path": path, "name": "reports", "purpose": "Report"})
                            .to_string(),
                })
                .unwrap();
            assert_eq!(input.path(), r"\\?\C:\Users\Owner\reports");
        }
    }

    #[test]
    fn exact_input_preflight_uses_the_frozen_parent_on_each_host() {
        use crate::provider_preflight::ArtifactCallPreflight;
        use desk_agent_protocol::capability_provider::ProductSurface;
        let (session, _) = fixture();
        let call = ToolCall {
            id: "create".into(),
            name: TOOL.into(),
            arguments_json: serde_json::to_string(&session.work_directory.as_ref().unwrap().input)
                .unwrap(),
        };
        for surface in [
            ProductSurface::OssPersonalOwner,
            ProductSurface::ManagerPersonalOwner,
        ] {
            let prepared = ArtifactCallPreflight::from_device_session(
                &crate::ai_agent::ai_agent_provider_registry(),
                surface,
                &session,
                "device",
                &call,
                NOW,
            )
            .unwrap();
            assert_eq!(prepared.target(), &reference("parent"));
            assert!(validate_scope(&session, "device", prepared.resource_scope(), NOW).is_ok());
            assert!(validate_scope(&session, "other", prepared.resource_scope(), NOW).is_err());
        }
        for name in [
            ".", "..", "a/b", "a\\b", "CON.txt", "lpt4", "c:tmp", "nul", "name.",
        ] {
            assert!(!valid_leaf(name), "{name}");
        }
    }
}
