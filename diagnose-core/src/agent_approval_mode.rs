//! Persisted root conversation preference. It never grants device access.

use desk_agent_protocol::ai_agent::approval_mode::{
    AgentApprovalMode, AgentApprovalModeView, UpdateAgentApprovalMode,
};
use serde::{Deserialize, Serialize};

/// Separate host and device ceilings evaluated by `AgentApprovalPreference`
/// for no-review dispatch. Command and desktop switches are independent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UnattendedCapabilityPolicy {
    pub host_allows_commands: bool,
    pub device_allows_unattended_commands: bool,
    pub host_allows_desktop_actions: bool,
    pub device_allows_unattended_desktop_actions: bool,
    pub device_allows_unattended_output_input: bool,
}

/// Closed reason enum explaining why a pending permission request could not
/// proceed under owner no-review mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnattendedDowngradeReason {
    ModeNotNoReview,
    OriginNotDirect,
    ConfirmationMissing,
    MultipleItems,
    UnsupportedTool,
    TargetDeviceMismatch,
    RequestNotPending,
    InputRevisionMismatch,
    InteractiveOrSecretCommand,
    HostCommandsDisabled,
    DeviceCommandsDisabled,
    HostDesktopActionsDisabled,
    DeviceDesktopActionsDisabled,
    DeviceOutputInputDisabled,
    MissingCanonicalInput,
}

/// Returns whether `tool_name` belongs to the exact one-shot desktop action
/// matrix eligible for owner no-review evaluation.
pub fn is_unattended_desktop_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        crate::tool_names::DESKTOP_RUN_UI_ACTIONS
            | crate::tool_names::DESKTOP_SEND_BACKGROUND_INPUT
            | crate::tool_names::DESKTOP_SEND_RAW_INPUT
            | crate::tool_names::DESKTOP_SEND_OUTPUT_INPUT
    )
}

/// Returns whether `tool_name` is a local desktop observation read tool
/// eligible for owner no-review evaluation when desktop unattended actions
/// are enabled.
pub fn is_unattended_desktop_read_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        crate::tool_names::DESKTOP_INSPECT_SESSION
            | crate::tool_names::DESKTOP_INSPECT_UI
            | crate::tool_names::DESKTOP_CAPTURE_SCREEN
            | crate::tool_names::APP_LIST
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentApprovalPreference {
    pub mode: AgentApprovalMode,
    pub revision: u64,
    pub no_review_confirmation_id: Option<String>,
}

impl Default for AgentApprovalPreference {
    fn default() -> Self {
        Self {
            mode: AgentApprovalMode::AiReview,
            revision: 1,
            no_review_confirmation_id: None,
        }
    }
}

impl AgentApprovalPreference {
    pub fn evaluate_unattended_proposal(
        &self,
        session: &crate::session::PersistedAgentSession,
        request: &crate::dynamic_run::PermissionRequest,
    ) -> Result<u64, UnattendedDowngradeReason> {
        if self.mode != AgentApprovalMode::NoReview {
            return Err(UnattendedDowngradeReason::ModeNotNoReview);
        }
        if !session.has_direct_approval_origin() {
            return Err(UnattendedDowngradeReason::OriginNotDirect);
        }
        let [item] = request.items.as_slice() else {
            return Err(UnattendedDowngradeReason::MultipleItems);
        };
        if item.tool_name == crate::tool_names::COMMAND_RUN {
            let Some(command) = request.exact_command() else {
                return Err(UnattendedDowngradeReason::MissingCanonicalInput);
            };
            if command.is_interactive() || command.uses_secrets() {
                return Err(UnattendedDowngradeReason::InteractiveOrSecretCommand);
            }
            return Ok(self.revision);
        }
        if is_unattended_desktop_tool(&item.tool_name) {
            if item.canonical_input_json.is_none() || item.canonical_input_digest_sha256.is_none() {
                return Err(UnattendedDowngradeReason::MissingCanonicalInput);
            }
            if crate::application_ui::from_canonical(
                &item.tool_name,
                item.canonical_input_json.as_deref(),
            )
            .is_some()
            {
                return Err(UnattendedDowngradeReason::UnsupportedTool);
            }
            return Ok(self.revision);
        }
        if is_unattended_desktop_read_tool(&item.tool_name) {
            return Ok(self.revision);
        }
        Err(UnattendedDowngradeReason::UnsupportedTool)
    }

    pub fn unattended_proposal_revision(
        &self,
        session: &crate::session::PersistedAgentSession,
        request: &crate::dynamic_run::PermissionRequest,
    ) -> Option<u64> {
        self.evaluate_unattended_proposal(session, request).ok()
    }

    pub fn decode(raw: Option<&str>) -> Option<Self> {
        let Some(raw) = raw else {
            return Some(Self::default());
        };
        let value: Self = serde_json::from_str(raw).ok()?;
        value.validate().then_some(value)
    }

    pub fn view(&self, ai_review_available: bool) -> AgentApprovalModeView {
        AgentApprovalModeView {
            mode: self.mode,
            revision: self.revision,
            ai_review_available,
        }
    }

    pub fn validate(&self) -> bool {
        self.revision > 0
            && self.revision <= i64::MAX as u64
            && match (&self.mode, &self.no_review_confirmation_id) {
                (AgentApprovalMode::NoReview, Some(id)) => {
                    self.revision > 1 && valid_confirmation(id)
                }
                (AgentApprovalMode::AiReview | AgentApprovalMode::Manual, None) => true,
                _ => false,
            }
    }

    /// Evaluates whether a pending request may proceed under owner no-review
    /// using the independent command and desktop capability policy matrix.
    pub fn evaluate_unattended_request(
        &self,
        session: &crate::session::PersistedAgentSession,
        request: &crate::dynamic_run::PermissionRequest,
        device_id: &str,
        policy: UnattendedCapabilityPolicy,
    ) -> Result<&str, UnattendedDowngradeReason> {
        use crate::dynamic_run::PermissionRequestState;
        if self.mode != AgentApprovalMode::NoReview {
            return Err(UnattendedDowngradeReason::ModeNotNoReview);
        }
        if !session.has_direct_approval_origin() {
            return Err(UnattendedDowngradeReason::OriginNotDirect);
        }
        if request.state != PermissionRequestState::Pending {
            return Err(UnattendedDowngradeReason::RequestNotPending);
        }
        if request.input_revision != session.input_revision {
            return Err(UnattendedDowngradeReason::InputRevisionMismatch);
        }
        let [item] = request.items.as_slice() else {
            return Err(UnattendedDowngradeReason::MultipleItems);
        };
        if item.tool_name == crate::tool_names::COMMAND_RUN {
            let Some(command) = request.exact_command() else {
                return Err(UnattendedDowngradeReason::MissingCanonicalInput);
            };
            if command.target_device_id != device_id {
                return Err(UnattendedDowngradeReason::TargetDeviceMismatch);
            }
            if command.is_interactive() || command.uses_secrets() {
                return Err(UnattendedDowngradeReason::InteractiveOrSecretCommand);
            }
            if !policy.host_allows_commands {
                return Err(UnattendedDowngradeReason::HostCommandsDisabled);
            }
            if !policy.device_allows_unattended_commands {
                return Err(UnattendedDowngradeReason::DeviceCommandsDisabled);
            }
        } else if is_unattended_desktop_tool(&item.tool_name) {
            if crate::permission_grant::permission_device_id(session, request) != device_id {
                return Err(UnattendedDowngradeReason::TargetDeviceMismatch);
            }
            if item.canonical_input_json.is_none() || item.canonical_input_digest_sha256.is_none() {
                return Err(UnattendedDowngradeReason::MissingCanonicalInput);
            }
            if crate::application_ui::from_canonical(
                &item.tool_name,
                item.canonical_input_json.as_deref(),
            )
            .is_some()
            {
                return Err(UnattendedDowngradeReason::UnsupportedTool);
            }
            if !policy.host_allows_desktop_actions {
                return Err(UnattendedDowngradeReason::HostDesktopActionsDisabled);
            }
            if !policy.device_allows_unattended_desktop_actions {
                return Err(UnattendedDowngradeReason::DeviceDesktopActionsDisabled);
            }
            if item.tool_name == crate::tool_names::DESKTOP_SEND_OUTPUT_INPUT
                && !policy.device_allows_unattended_output_input
            {
                return Err(UnattendedDowngradeReason::DeviceOutputInputDisabled);
            }
        } else if is_unattended_desktop_read_tool(&item.tool_name) {
            if crate::permission_grant::permission_device_id(session, request) != device_id {
                return Err(UnattendedDowngradeReason::TargetDeviceMismatch);
            }
            if !policy.host_allows_desktop_actions {
                return Err(UnattendedDowngradeReason::HostDesktopActionsDisabled);
            }
            if !policy.device_allows_unattended_desktop_actions {
                return Err(UnattendedDowngradeReason::DeviceDesktopActionsDisabled);
            }
        } else {
            return Err(UnattendedDowngradeReason::UnsupportedTool);
        }
        self.no_review_confirmation_id
            .as_deref()
            .ok_or(UnattendedDowngradeReason::ConfirmationMissing)
    }

    /// Evaluates the exact pending request against the independent command and
    /// desktop switches in `policy`. Callers migrating from the legacy
    /// `(host_allows_commands, device_allows_unattended)` booleans should build
    /// an [`UnattendedCapabilityPolicy`] explicitly.
    pub fn unattended_confirmation(
        &self,
        session: &crate::session::PersistedAgentSession,
        request: &crate::dynamic_run::PermissionRequest,
        device_id: &str,
        policy: UnattendedCapabilityPolicy,
    ) -> Option<&str> {
        self.evaluate_unattended_request(session, request, device_id, policy)
            .ok()
    }

    pub fn unattended_decision(
        &self,
        session: &crate::session::PersistedAgentSession,
        proposal: &crate::dynamic_run::PermissionRequestedEvent,
        device_id: &str,
        policy: UnattendedCapabilityPolicy,
        decision_event_id: String,
    ) -> Option<(
        Vec<crate::dynamic_run::PermissionDecisionItem>,
        crate::dynamic_run::PermissionDecisionSource,
    )> {
        use crate::dynamic_run::{
            PermissionDecisionItem, PermissionDecisionSource, PermissionItemDecision,
        };
        use desk_agent_protocol::capability_grant::NoReviewGrantProvenance;

        if proposal.approval_mode_revision != Some(self.revision) {
            return None;
        }
        let confirmation_id =
            self.unattended_confirmation(session, &proposal.request, device_id, policy)?;
        let [item] = proposal.request.items.as_slice() else {
            return None;
        };
        let authorization = NoReviewGrantProvenance {
            root_conversation_id: session.approval_delegation_conversation_id().into(),
            mode_revision: self.revision,
            confirmation_id: confirmation_id.into(),
            decision_event_id,
        };
        let max_uses = if is_unattended_desktop_read_tool(&item.tool_name) {
            item.suggested_max_uses
                .clamp(1, crate::permission_tools::MAX_REQUEST_USES)
        } else {
            1
        };
        Some((
            vec![PermissionDecisionItem {
                item_id: item.item_id.clone(),
                decision: PermissionItemDecision::Approve {
                    resource_scope: item.resource_scope.clone(),
                    operation_scope: item.operation_scope.clone(),
                    export_destinations: vec![],
                    max_uses,
                },
            }],
            PermissionDecisionSource::OwnerNoReview { authorization },
        ))
    }

    pub fn matches_unattended_grant(
        &self,
        session: &crate::session::PersistedAgentSession,
        decision: &crate::dynamic_run::PermissionDecidedEvent,
        grant: &desk_agent_protocol::capability_grant::CapabilityGrant,
    ) -> bool {
        use crate::dynamic_run::{PermissionDecisionSource, PermissionRequestState};
        use desk_agent_protocol::capability_grant::{
            CapabilityGrantIssuer, CapabilityGrantUsePolicy,
        };
        let CapabilityGrantIssuer::OwnerNoReview(authority) = &grant.issued_by else {
            return false;
        };
        let is_read = is_unattended_desktop_read_tool(&grant.tool_name);
        let use_policy_ok = if is_read {
            let max_uses = crate::permission_tools::MAX_REQUEST_USES;
            matches!(
                grant.use_policy,
                CapabilityGrantUsePolicy::Reusable | CapabilityGrantUsePolicy::OneShotExact
            ) && (grant.use_policy != CapabilityGrantUsePolicy::OneShotExact
                || grant.canonical_input_digest_sha256.is_some())
                && grant.remaining_uses <= max_uses
                && grant.limits.max_calls <= max_uses
        } else {
            grant.use_policy == CapabilityGrantUsePolicy::OneShotExact
                && grant.remaining_uses <= 1
                && grant.limits.max_calls == 1
        };
        let input_revision_ok = if is_read && grant.use_policy == CapabilityGrantUsePolicy::Reusable
        {
            grant.input_revision <= session.input_revision
        } else {
            session.input_revision == grant.input_revision
        };
        if self.mode != AgentApprovalMode::NoReview
            || self.revision != authority.mode_revision
            || self.no_review_confirmation_id.as_ref() != Some(&authority.confirmation_id)
            || authority.root_conversation_id != session.approval_delegation_conversation_id()
            || !session.has_direct_approval_origin()
            || session.actor_id != grant.actor_id
            || session.conversation_id != grant.run_id
            || !input_revision_ok
            || !use_policy_ok
            || !grant.export_destinations.is_empty()
            || decision.event.run_id != grant.run_id
            || decision.event.event_id != authority.decision_event_id
            || decision.request_input_revision != grant.input_revision
            || decision.validate().is_err()
            || !matches!(&decision.decision_source, PermissionDecisionSource::OwnerNoReview { authorization } if authorization == authority)
        {
            return false;
        }
        session.permission_requests.iter().any(|request| {
            let [item] = request.items.as_slice() else {
                return false;
            };
            let target_matches = if item.tool_name == crate::tool_names::COMMAND_RUN {
                request.exact_command().is_some_and(|command| {
                    !command.is_interactive()
                        && !command.uses_secrets()
                        && command.target_device_id == grant.target_device_id
                        && Some(&command.canonical_input_digest_sha256)
                            == grant.canonical_input_digest_sha256.as_ref()
                })
            } else if is_unattended_desktop_tool(&item.tool_name) {
                item.tool_name == grant.tool_name
                    && item.canonical_input_json.is_some()
                    && crate::application_ui::from_canonical(
                        &item.tool_name,
                        item.canonical_input_json.as_deref(),
                    )
                    .is_none()
                    && crate::permission_grant::permission_device_id(session, request)
                        == grant.target_device_id
                    && item.canonical_input_digest_sha256.is_some()
                    && item.canonical_input_digest_sha256 == grant.canonical_input_digest_sha256
            } else if is_unattended_desktop_read_tool(&item.tool_name) {
                item.tool_name == grant.tool_name
                    && crate::permission_grant::permission_device_id(session, request)
                        == grant.target_device_id
                    && item.canonical_input_digest_sha256 == grant.canonical_input_digest_sha256
            } else {
                false
            };
            request.request_id == decision.request_id
                && request.input_revision == grant.input_revision
                && request.state == PermissionRequestState::Approved
                && target_matches
                && decision
                    .items
                    .first()
                    .is_some_and(|approved| approved.item_id == item.item_id)
                && crate::permission_grant::permission_item_grant_id(
                    &session.conversation_id,
                    request,
                    &item.item_id,
                ) == grant.grant_id
        })
    }

    pub fn update(&mut self, change: UpdateAgentApprovalMode) -> bool {
        if self.revision != change.expected_revision || self.revision >= i64::MAX as u64 {
            return false;
        }
        let next = Self {
            mode: change.mode,
            revision: self.revision + 1,
            no_review_confirmation_id: change.no_review_confirmation_id,
        };
        if !next.validate() {
            return false;
        }
        *self = next;
        true
    }
}

pub fn preference_for_root(
    snapshot: &str,
    conversation: &str,
    actor: &str,
    device: &str,
    raw_preference: Option<&str>,
) -> Option<AgentApprovalPreference> {
    use crate::session::{AgentSessionSurface, PersistedAgentSession};
    let session = PersistedAgentSession::decode_boxed_json(snapshot).ok()?;
    if session.surface != AgentSessionSurface::AiAgent
        || session.conversation_id != conversation
        || session.check_subject(actor, device).is_err()
        || !session.agent_role.is_main()
        || session.agent_role.workbench_request_id().is_some()
    {
        return None;
    }
    AgentApprovalPreference::decode(raw_preference)
}

fn valid_confirmation(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_current_owner_confirmation_is_required_to_save_no_review() {
        let mut preference = AgentApprovalPreference::default();
        let update =
            |expected_revision, mode, confirmation: Option<&str>| UpdateAgentApprovalMode {
                session: "root".into(),
                expected_revision,
                mode,
                no_review_confirmation_id: confirmation.map(str::to_owned),
            };
        assert_eq!(preference.mode, AgentApprovalMode::AiReview);
        assert!(!preference.update(update(1, AgentApprovalMode::NoReview, None)));
        assert!(!preference.update(update(1, AgentApprovalMode::NoReview, Some(" \n"))));
        assert!(preference.update(update(1, AgentApprovalMode::NoReview, Some("confirmed-1"))));
        assert_eq!(preference.revision, 2);
        assert!(!preference.update(update(1, AgentApprovalMode::Manual, None)));
        assert!(preference.update(update(2, AgentApprovalMode::Manual, None)));
        assert_eq!(preference.mode, AgentApprovalMode::Manual);
        assert_eq!(preference.no_review_confirmation_id, None);
    }
    #[test]
    fn unattended_command_requires_original_owner_source_and_both_current_ceilings() {
        use crate::dynamic_run::{
            AGENT_RUN_EVENT_SCHEMA_VERSION, AgentRunEvent, AgentRunEventKind,
            PermissionDecisionSource, PermissionRequestedEvent,
        };
        use crate::session::{AgentSessionSurface, PersistedAgentSession, TriggerOrigin};
        use desk_agent_protocol::AgentScope;
        let time = "2026-11-05T00:00:00Z";
        let mut session = PersistedAgentSession::new(
            "run",
            "1",
            "",
            1,
            AgentScope {
                granted: Vec::new(),
                expires_at: None,
                policy_name: None,
            },
            time,
        );
        session.surface = AgentSessionSurface::AiAgent;
        session.input_revision = 1;
        session.adopt_trigger(TriggerOrigin::User, "direct");
        let registry = crate::ai_agent::ai_agent_provider_registry()
            .with_command_policy(crate::command_confirmation::test_policy());
        let request = crate::permission_tools::build_permission_request(
            &crate::chat::ToolCall {
                id: "call".into(),
                name: crate::permission_tools::REQUEST_CAPABILITY_GRANTS_TOOL_NAME.into(),
                arguments_json: serde_json::json!({"items":[{"item_id":"command","tool_name":"command_run",
                    "exact_input":{"schema_version":2,"shell":"bash","command":"df -h","timeout_ms":1000},
                    "reason":"Check available disk space"}]}).to_string(),
            },
            &registry, "request".into(), 1, time.into(),
        ).unwrap();
        let mut preference = AgentApprovalPreference::default();
        assert!(preference.update(UpdateAgentApprovalMode {
            session: "run".into(),
            expected_revision: 1,
            mode: AgentApprovalMode::NoReview,
            no_review_confirmation_id: Some("owner-confirmed".into()),
        }));
        let policy = |host: bool, edge: bool| UnattendedCapabilityPolicy {
            host_allows_commands: host,
            device_allows_unattended_commands: edge,
            host_allows_desktop_actions: false,
            device_allows_unattended_desktop_actions: false,
            device_allows_unattended_output_input: false,
        };
        let evaluate = |session: &PersistedAgentSession, device: &str, host: bool, edge: bool| {
            preference.unattended_confirmation(session, &request, device, policy(host, edge))
        };
        assert_eq!(
            evaluate(&session, "device-1", true, true),
            Some("owner-confirmed")
        );
        assert_eq!(evaluate(&session, "device-2", true, true), None);
        assert_eq!(
            preference.evaluate_unattended_request(
                &session,
                &request,
                "device-1",
                policy(false, true)
            ),
            Err(UnattendedDowngradeReason::HostCommandsDisabled)
        );
        assert_eq!(
            preference.evaluate_unattended_request(
                &session,
                &request,
                "device-1",
                policy(true, false)
            ),
            Err(UnattendedDowngradeReason::DeviceCommandsDisabled)
        );
        let mut proposal = PermissionRequestedEvent {
            event: AgentRunEvent {
                schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
                event_id: "proposal".into(),
                run_id: session.conversation_id.clone(),
                event_seq: 1,
                input_revision: session.input_revision,
                kind: AgentRunEventKind::PermissionRequested,
                correlation_id: Some(request.request_id.clone()),
                source_envelope_ids: vec![],
                result_envelope_ids: vec![],
                created_at: time.into(),
            },
            request: request.clone(),
            approval_mode_revision: None,
        };
        let decide = |session: &PersistedAgentSession, proposal: &PermissionRequestedEvent| {
            preference.unattended_decision(
                session,
                proposal,
                "device-1",
                policy(true, true),
                "decision".into(),
            )
        };
        assert!(decide(&session, &proposal).is_none());
        proposal.approval_mode_revision =
            preference.unattended_proposal_revision(&session, &request);
        let (items, source) = decide(&session, &proposal).unwrap();
        assert_eq!(items.len(), 1);
        assert!(
            matches!(source, PermissionDecisionSource::OwnerNoReview { authorization }
            if authorization.mode_revision == 2 && authorization.confirmation_id == "owner-confirmed")
        );
        // A command that carries a secret placeholder is never unattended:
        // it takes the AI review path instead.
        let secret_request = crate::permission_tools::build_permission_request(
            &crate::chat::ToolCall {
                id: "secret-call".into(),
                name: crate::permission_tools::REQUEST_CAPABILITY_GRANTS_TOOL_NAME.into(),
                arguments_json: serde_json::json!({"items":[{"item_id":"command","tool_name":"command_run",
                    "exact_input":{"schema_version":2,"shell":"bash","command":"curl -H \"Authorization: Bearer <secret:abcdefghijklmnop>\" https://api.example.com","timeout_ms":1000},
                    "reason":"Call the API with the owner's key"}]}).to_string(),
            },
            &registry, "secret-request".into(), 1, time.into(),
        ).unwrap();
        assert!(secret_request.exact_command().unwrap().uses_secrets());
        assert!(!request.exact_command().unwrap().uses_secrets());
        assert_eq!(
            preference.unattended_proposal_revision(&session, &secret_request),
            None
        );
        assert_eq!(
            preference.unattended_confirmation(
                &session,
                &secret_request,
                "device-1",
                policy(true, true)
            ),
            None
        );
        let mut secret_proposal = proposal.clone();
        secret_proposal.request = secret_request;
        assert!(decide(&session, &secret_proposal).is_none());
        session.adopt_trigger(TriggerOrigin::PermissionDecision, "resume");
        assert_eq!(
            evaluate(&session, "device-1", true, true),
            Some("owner-confirmed")
        );
        // Eligibility belongs to the conversation: one created without the
        // owner never qualifies, whatever its turn origin.
        session.forbid_no_review();
        session.adopt_trigger(TriggerOrigin::User, "next");
        assert!(decide(&session, &proposal).is_none());
        assert_eq!(evaluate(&session, "device-1", true, true), None);
    }

    #[test]
    fn desktop_no_review_switches_are_independent_from_command_switches() {
        use crate::dynamic_run::{GrantRequestItem, PermissionRequest, PermissionRequestState};
        use crate::session::{AgentSessionSurface, PersistedAgentSession, TriggerOrigin};
        use desk_agent_protocol::AgentScope;
        let time = "2026-11-05T00:00:00Z";
        let mut session = PersistedAgentSession::new(
            "run",
            "1",
            "device-1",
            1,
            AgentScope {
                granted: Vec::new(),
                expires_at: None,
                policy_name: None,
            },
            time,
        );
        session.surface = AgentSessionSurface::AiAgent;
        session.input_revision = 1;
        session.adopt_trigger(TriggerOrigin::User, "direct");
        let mut preference = AgentApprovalPreference::default();
        assert!(preference.update(UpdateAgentApprovalMode {
            session: "run".into(),
            expected_revision: 1,
            mode: AgentApprovalMode::NoReview,
            no_review_confirmation_id: Some("owner-confirmed".into()),
        }));
        let digest = "b".repeat(64);
        let desktop_request = |tool: &str| {
            PermissionRequest {
            schema_version: crate::dynamic_run::PERMISSION_REQUEST_SCHEMA_VERSION,
            request_id: "req-desk".into(),
            input_revision: 1,
            state: PermissionRequestState::Pending,
            created_at: time.into(),
            input_source: None,
            group: None,
            items: vec![GrantRequestItem {
                item_id: "desk".into(),
                provider_id: "desktop.ui_action".into(),
                tool_name: tool.into(),
                expected_effect:
                    desk_agent_protocol::capability_provider::CapabilityEffect::MutateApplication,
                reason: "Click target".into(),
                suggested_max_uses: 1,
                resource_scope: vec![format!("selected:sha256:{digest}")],
                operation_scope: vec![tool.into()],
                export_destinations: vec![],
                canonical_input_json: Some("{\"target\":{\"token\":\"t\",\"snapshot_id\":\"s\",\"object_kind\":\"ui_element\"}}".into()),
                canonical_input_digest_sha256: Some(digest.clone()),
                command_confirmation: None,
                selected_device_target: None,
                launch_confirmation: None,
                skill_materialize_confirmation: None,
            }],
        }
        };

        let commands_only = UnattendedCapabilityPolicy {
            host_allows_commands: true,
            device_allows_unattended_commands: true,
            host_allows_desktop_actions: false,
            device_allows_unattended_desktop_actions: false,
            device_allows_unattended_output_input: false,
        };
        let ui_req = desktop_request(crate::tool_names::DESKTOP_RUN_UI_ACTIONS);
        assert_eq!(
            preference.evaluate_unattended_request(&session, &ui_req, "device-1", commands_only),
            Err(UnattendedDowngradeReason::HostDesktopActionsDisabled)
        );

        let desktop_no_output = UnattendedCapabilityPolicy {
            host_allows_commands: false,
            device_allows_unattended_commands: false,
            host_allows_desktop_actions: true,
            device_allows_unattended_desktop_actions: true,
            device_allows_unattended_output_input: false,
        };
        assert_eq!(
            preference.unattended_confirmation(&session, &ui_req, "device-1", desktop_no_output),
            Some("owner-confirmed")
        );
        let output_req = desktop_request(crate::tool_names::DESKTOP_SEND_OUTPUT_INPUT);
        assert_eq!(
            preference.evaluate_unattended_request(
                &session,
                &output_req,
                "device-1",
                desktop_no_output
            ),
            Err(UnattendedDowngradeReason::DeviceOutputInputDisabled)
        );
        let desktop_with_output = UnattendedCapabilityPolicy {
            device_allows_unattended_output_input: true,
            ..desktop_no_output
        };
        assert_eq!(
            preference.unattended_confirmation(
                &session,
                &output_req,
                "device-1",
                desktop_with_output
            ),
            Some("owner-confirmed")
        );
        let screen_req = desktop_request(crate::tool_names::DESKTOP_CAPTURE_SCREEN);
        assert_eq!(
            preference.evaluate_unattended_request(
                &session,
                &screen_req,
                "device-1",
                commands_only
            ),
            Err(UnattendedDowngradeReason::HostDesktopActionsDisabled)
        );
        assert_eq!(
            preference.unattended_confirmation(
                &session,
                &screen_req,
                "device-1",
                desktop_no_output
            ),
            Some("owner-confirmed")
        );
        assert_eq!(
            preference.unattended_proposal_revision(&session, &screen_req),
            Some(preference.revision)
        );
        let inspect_ui_req = desktop_request(crate::tool_names::DESKTOP_INSPECT_UI);
        assert_eq!(
            preference.unattended_confirmation(
                &session,
                &inspect_ui_req,
                "device-1",
                desktop_no_output
            ),
            Some("owner-confirmed")
        );
        let inspect_session_req = desktop_request(crate::tool_names::DESKTOP_INSPECT_SESSION);
        assert_eq!(
            preference.unattended_confirmation(
                &session,
                &inspect_session_req,
                "device-1",
                desktop_no_output
            ),
            Some("owner-confirmed")
        );
        let app_list_req = desktop_request("app_list");
        assert_eq!(
            preference.unattended_confirmation(
                &session,
                &app_list_req,
                "device-1",
                desktop_no_output
            ),
            Some("owner-confirmed")
        );
        let unsupported_req = desktop_request("app_launch");
        assert_eq!(
            preference.evaluate_unattended_request(
                &session,
                &unsupported_req,
                "device-1",
                desktop_with_output
            ),
            Err(UnattendedDowngradeReason::UnsupportedTool)
        );
    }

    #[test]
    fn no_review_exact_desktop_ui_action_round_trips_to_one_shot_grant_and_keeps_model_boundary() {
        use crate::capability_grant::match_no_review_command_grant;
        use crate::chat::ToolCall;
        use crate::dynamic_run::{
            AGENT_RUN_EVENT_SCHEMA_VERSION, AgentRunEvent, AgentRunEventKind,
            PermissionDecidedEvent, PermissionRequestedEvent,
        };
        use crate::permission_grant::{
            PermissionGrantIssuanceContext, build_no_review_permission_grants,
        };
        use crate::permission_tools::{
            build_permission_request, build_permission_request_with_exact_desktop,
            include_desktop_action_reads, synthesize_request_call,
            synthesize_request_call_for_mode,
        };
        use crate::provider_preflight::{ProviderCallSubject, UiCallPreflight};
        use crate::session::{AgentSessionSurface, PersistedAgentSession, TriggerOrigin};
        use desk_agent_protocol::AgentScope;
        use desk_agent_protocol::capability_grant::{
            CapabilityGrantIssuer, CapabilityGrantUsePolicy,
        };
        use desk_agent_protocol::capability_provider::ProductSurface;
        use serde_json::json;

        let time = "2026-12-30T00:00:00Z";
        let now_ms = 1_800_000_000_000u64;
        let registry = crate::ai_agent::ai_agent_provider_registry();
        let mut session = PersistedAgentSession::new(
            "collab-run",
            "1",
            "device-1",
            crate::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
            AgentScope {
                granted: vec![desk_agent_protocol::Capability::DesktopRunUiActionsConfirmed],
                expires_at: None,
                policy_name: None,
            },
            time,
        );
        session.surface = AgentSessionSurface::AiAgent;
        session.input_revision = 1;
        session.adopt_trigger(TriggerOrigin::User, "direct");
        session
            .bind_agent_request_targets(vec!["device-1".into()])
            .unwrap();

        let pref = AgentApprovalPreference {
            mode: AgentApprovalMode::NoReview,
            revision: 2,
            no_review_confirmation_id: Some("owner-confirmed".into()),
        };
        let app = json!({"token":"app-1","snapshot_id":"snap-1","object_kind":"application"});
        let el = json!({"token":"el-1","snapshot_id":"snap-2","object_kind":"ui_element"});
        let direct = ToolCall {
            id: "call-ui-1".into(),
            name: crate::tool_names::DESKTOP_RUN_UI_ACTIONS.into(),
            arguments_json: json!({
                "application": app,
                "target": el,
                "action": { "kind": "invoke" }
            })
            .to_string(),
        };

        // NoReview synthesis produces exact_input with max_uses=1 and rejects model-authored exact_input.
        let exact_proposal =
            synthesize_request_call_for_mode(&direct, &registry, &[], 8, true).unwrap();
        assert!(
            build_permission_request(&exact_proposal, &registry, "req-ui".into(), 1, time.into(),)
                .is_err()
        );
        let mut request = build_permission_request_with_exact_desktop(
            &exact_proposal,
            &registry,
            "req-ui".into(),
            1,
            time.into(),
            true,
        )
        .unwrap();
        request.items[0].selected_device_target =
            Some(crate::request_devices::SelectedDeviceTarget {
                device_id: "device-1".into(),
                target_ref: "device-1".into(),
                connection_id: "conn-1".into(),
                readiness_revision: 7,
            });
        assert_eq!(request.items.len(), 1);
        assert_eq!(request.items[0].suggested_max_uses, 1);
        assert!(
            crate::application_ui::from_canonical(
                &request.items[0].tool_name,
                request.items[0].canonical_input_json.as_deref()
            )
            .is_none()
        );
        assert_eq!(
            pref.unattended_proposal_revision(&session, &request),
            Some(2)
        );
        let mut req_event = PermissionRequestedEvent {
            approval_mode_revision: Some(2),
            event: AgentRunEvent {
                schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
                event_id: "evt-req".into(),
                run_id: session.conversation_id.clone(),
                event_seq: 1,
                input_revision: 1,
                kind: AgentRunEventKind::PermissionRequested,
                correlation_id: Some("req-ui".into()),
                source_envelope_ids: vec![],
                result_envelope_ids: vec![],
                created_at: time.into(),
            },
            request: request.clone(),
        };
        req_event.validate().unwrap();
        let policy = UnattendedCapabilityPolicy {
            host_allows_commands: false,
            device_allows_unattended_commands: false,
            host_allows_desktop_actions: true,
            device_allows_unattended_desktop_actions: true,
            device_allows_unattended_output_input: false,
        };
        let (decisions, source) = pref
            .unattended_decision(&session, &req_event, "device-1", policy, "evt-dec".into())
            .unwrap();
        let requested = req_event.request.clone();
        req_event.request.state = crate::dynamic_run::PermissionRequestState::Approved;
        session.permission_requests.push(req_event.request.clone());
        let decided = PermissionDecidedEvent {
            event: AgentRunEvent {
                schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
                event_id: "evt-dec".into(),
                run_id: session.conversation_id.clone(),
                event_seq: 2,
                input_revision: 1,
                kind: AgentRunEventKind::PermissionDecided,
                correlation_id: Some("req-ui".into()),
                source_envelope_ids: vec![],
                result_envelope_ids: vec![],
                created_at: time.into(),
            },
            request_id: "req-ui".into(),
            request_input_revision: 1,
            resulting_state: crate::dynamic_run::PermissionRequestState::Approved,
            items: decisions.clone(),
            decision_source: source,
        };
        decided.validate().unwrap();
        let inventory: Vec<_> = request
            .items
            .iter()
            .map(
                |item| crate::capability_availability::CapabilityAvailability {
                    provider_id: item.provider_id.clone(),
                    capability_id: registry
                        .capability_for_tool(&item.tool_name)
                        .unwrap()
                        .wire
                        .capability_id
                        .clone(),
                    tool_name: item.tool_name.clone(),
                    compiled: true,
                    enabled: true,
                    connected: true,
                    ready: true,
                    reason: None,
                },
            )
            .collect();
        let ctx = PermissionGrantIssuanceContext {
            surface: ProductSurface::OssPersonalOwner,
            registry: &registry,
            inventory: &inventory,
            readiness_revision: 7,
            now_unix_ms: now_ms,
            implicit_fresh_object_refs: &[],
        };
        let grants = build_no_review_permission_grants(
            &session, &requested, &decisions, &ctx, None, &pref, &decided,
        )
        .unwrap();
        assert_eq!(grants.len(), 1);
        let grant = &grants[0];
        grant.validate().unwrap();
        assert_eq!(grant.use_policy, CapabilityGrantUsePolicy::OneShotExact);
        assert_eq!(grant.remaining_uses, 1);
        let CapabilityGrantIssuer::OwnerNoReview(provenance) = &grant.issued_by else {
            panic!("expected OwnerNoReview issuer");
        };
        let preflight =
            UiCallPreflight::build(&registry, ProductSurface::OssPersonalOwner, &direct, now_ms)
                .unwrap();
        let subject = ProviderCallSubject {
            actor_id: "1",
            run_id: "collab-run",
            input_revision: 1,
            target_device_id: "device-1",
            policy_revision: crate::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
            readiness_revision: 7,
            now_unix_ms: now_ms,
        };
        let grant_call = preflight.grant_call(&subject).unwrap();
        match_no_review_command_grant(grant, &grant_call, provenance, false).unwrap();
        assert!(pref.matches_unattended_grant(&session, &decided, grant));
        let mut later_session = session.clone();
        later_session.input_revision = 2;
        assert!(!pref.matches_unattended_grant(&later_session, &decided, grant));

        // Standard (AiReview/Manual) synthesis still produces application_scope + 2 bundled reads.
        let standard_proposal = synthesize_request_call(&direct, &registry, &[], 8).unwrap();
        let mut standard_request = build_permission_request(
            &standard_proposal,
            &registry,
            "req-std".into(),
            1,
            time.into(),
        )
        .unwrap();
        include_desktop_action_reads(&mut standard_request, &registry).unwrap();
        assert_eq!(standard_request.items.len(), 3);
        assert!(
            crate::application_ui::from_canonical(
                &standard_request.items[0].tool_name,
                standard_request.items[0].canonical_input_json.as_deref()
            )
            .is_some()
        );
    }

    #[test]
    fn no_review_desktop_read_tool_validates_event_decision_and_reusable_grant() {
        use crate::dynamic_run::{
            AGENT_RUN_EVENT_SCHEMA_VERSION, AgentRunEvent, AgentRunEventKind, GrantRequestItem,
            PERMISSION_REQUEST_SCHEMA_VERSION, PermissionDecidedEvent, PermissionRequest,
            PermissionRequestState, PermissionRequestedEvent,
        };
        use crate::permission_grant::{
            PermissionGrantIssuanceContext, build_no_review_permission_grants,
        };
        use crate::session::{AgentSessionSurface, PersistedAgentSession, TriggerOrigin};
        use desk_agent_protocol::AgentScope;
        use desk_agent_protocol::capability_grant::CapabilityGrantUsePolicy;
        use desk_agent_protocol::capability_provider::{CapabilityEffect, ProductSurface};

        let time = "2026-12-30T00:00:00Z";
        let now_ms = 1_800_000_000_000u64;
        let registry = crate::ai_agent::ai_agent_provider_registry();
        let mut session = PersistedAgentSession::new(
            "collab-read-run",
            "1",
            "device-1",
            crate::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
            AgentScope {
                granted: vec![desk_agent_protocol::Capability::DesktopInspectSession],
                expires_at: None,
                policy_name: None,
            },
            time,
        );
        session.surface = AgentSessionSurface::AiAgent;
        session.input_revision = 1;
        session.adopt_trigger(TriggerOrigin::User, "direct");
        session
            .bind_agent_request_targets(vec!["device-1".into()])
            .unwrap();

        let pref = AgentApprovalPreference {
            mode: AgentApprovalMode::NoReview,
            revision: 2,
            no_review_confirmation_id: Some("owner-confirmed".into()),
        };
        let request = PermissionRequest {
            schema_version: PERMISSION_REQUEST_SCHEMA_VERSION,
            request_id: "req-read".into(),
            input_revision: 1,
            state: PermissionRequestState::Pending,
            created_at: time.into(),
            input_source: None,
            group: None,
            items: vec![GrantRequestItem {
                item_id: "item-read".into(),
                provider_id: "desktop.session".into(),
                tool_name: crate::tool_names::DESKTOP_INSPECT_SESSION.into(),
                expected_effect: CapabilityEffect::ReadDevice,
                resource_scope: vec!["target:current_device".into()],
                operation_scope: vec!["observe".into()],
                export_destinations: vec![],
                canonical_input_json: None,
                canonical_input_digest_sha256: None,
                command_confirmation: None,
                selected_device_target: Some(crate::request_devices::SelectedDeviceTarget {
                    device_id: "device-1".into(),
                    target_ref: "device-1".into(),
                    connection_id: "conn-1".into(),
                    readiness_revision: 7,
                }),
                launch_confirmation: None,
                skill_materialize_confirmation: None,
                suggested_max_uses: 16,
                reason: "Inspect current desktop session".into(),
            }],
        };
        assert_eq!(
            pref.unattended_proposal_revision(&session, &request),
            Some(2)
        );
        let req_event = PermissionRequestedEvent {
            approval_mode_revision: Some(2),
            event: AgentRunEvent {
                schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
                event_id: "evt-req-read".into(),
                run_id: session.conversation_id.clone(),
                event_seq: 1,
                input_revision: 1,
                kind: AgentRunEventKind::PermissionRequested,
                correlation_id: Some("req-read".into()),
                source_envelope_ids: vec![],
                result_envelope_ids: vec![],
                created_at: time.into(),
            },
            request: request.clone(),
        };
        req_event.validate().unwrap();
        let policy = UnattendedCapabilityPolicy {
            host_allows_commands: false,
            device_allows_unattended_commands: false,
            host_allows_desktop_actions: true,
            device_allows_unattended_desktop_actions: true,
            device_allows_unattended_output_input: false,
        };
        let (decisions, source) = pref
            .unattended_decision(
                &session,
                &req_event,
                "device-1",
                policy,
                "evt-dec-read".into(),
            )
            .unwrap();
        assert!(matches!(
            decisions[0].decision,
            crate::dynamic_run::PermissionItemDecision::Approve { max_uses: 16, .. }
        ));
        let mut approved = request.clone();
        approved.state = PermissionRequestState::Approved;
        session.permission_requests.push(approved);
        let decided = PermissionDecidedEvent {
            event: AgentRunEvent {
                schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
                event_id: "evt-dec-read".into(),
                run_id: session.conversation_id.clone(),
                event_seq: 2,
                input_revision: 1,
                kind: AgentRunEventKind::PermissionDecided,
                correlation_id: Some("req-read".into()),
                source_envelope_ids: vec![],
                result_envelope_ids: vec![],
                created_at: time.into(),
            },
            request_id: "req-read".into(),
            request_input_revision: 1,
            resulting_state: PermissionRequestState::Approved,
            items: decisions.clone(),
            decision_source: source,
        };
        decided.validate().unwrap();
        let inventory = vec![crate::capability_availability::CapabilityAvailability {
            provider_id: "desktop.session".into(),
            capability_id: registry
                .capability_for_tool(crate::tool_names::DESKTOP_INSPECT_SESSION)
                .unwrap()
                .wire
                .capability_id
                .clone(),
            tool_name: crate::tool_names::DESKTOP_INSPECT_SESSION.into(),
            compiled: true,
            enabled: true,
            connected: true,
            ready: true,
            reason: None,
        }];
        let ctx = PermissionGrantIssuanceContext {
            surface: ProductSurface::OssPersonalOwner,
            registry: &registry,
            inventory: &inventory,
            readiness_revision: 7,
            now_unix_ms: now_ms,
            implicit_fresh_object_refs: &[],
        };
        let grants = build_no_review_permission_grants(
            &session, &request, &decisions, &ctx, None, &pref, &decided,
        )
        .unwrap();
        assert_eq!(grants.len(), 1);
        let grant = &grants[0];
        grant.validate().unwrap();
        assert_eq!(grant.use_policy, CapabilityGrantUsePolicy::Reusable);
        assert_eq!(grant.remaining_uses, 16);
        assert!(pref.matches_unattended_grant(&session, &decided, grant));
        session.input_revision = 2;
        assert!(pref.matches_unattended_grant(&session, &decided, grant));
    }
}
