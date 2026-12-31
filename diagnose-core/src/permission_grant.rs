//! Pure permission-to-grant compilation shared by OSS signal and Manager.
//!
//! This code has no database or dispatch effects. Callers must authorize the
//! owner and atomically persist the decision, grants, audit and durable resume
//! trigger under the current session/input fence before exposing success.

use crate::input_read_context::{
    ReadContextSelection,
    object_read::{ObjectReadBinding, requires_objects},
};
use crate::{
    capability_availability::CapabilityAvailability,
    capability_risk::{CapabilityRiskSignals, classify_capability_risk},
    dynamic_run::PermissionRequest,
    provider_registry::ProviderRegistry,
    session::PersistedAgentSession,
};
use desk_agent_protocol::{AgentError, AgentErrorKind};
use desk_agent_protocol::{
    capability_grant::{
        AiApprovalGrantProvenance, CAPABILITY_GRANT_SCHEMA_VERSION, CapabilityGrant,
        CapabilityGrantIssuer, CapabilityGrantLimits, CapabilityGrantUsePolicy,
    },
    capability_provider::{AuthorizationResourceKind, CapabilityDataCategory, ProductSurface},
    computer_use::{ObjectKind, ObjectRef},
    data_lineage::DestinationIdentity,
};
use sha2::{Digest, Sha256};

/// A completed model verdict cannot authorize an obsolete command plan. Persist
/// that definite platform refusal instead of retrying the approved verdict forever.
pub fn apply_automatic_grant_failure(
    decisions: &mut [crate::dynamic_run::PermissionDecisionItem],
    source: &mut crate::dynamic_run::PermissionDecisionSource,
    error: &AgentError,
) -> bool {
    use crate::dynamic_run::{PermissionDecisionSource, PermissionItemDecision};
    if !matches!(source, PermissionDecisionSource::AutomaticReview { .. })
        || error.kind != AgentErrorKind::PermissionDenied
        || error.retryable
    {
        return false;
    }
    for item in decisions {
        item.decision = PermissionItemDecision::Deny;
    }
    let (reason_code, reason) = crate::approval_review::system_review_reason(
        crate::approval_observation::ReviewReason::SourceChanged,
    );
    *source = PermissionDecisionSource::SystemDecision {
        reason_code: reason_code.into(),
        reason: reason.into(),
    };
    true
}

/// Why a pending request's frozen device target no longer matches the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleApprovalTarget {
    /// The device went offline or reconnected, or its interactive session
    /// restarted.
    Reconnected,
    /// The device is the same but its readiness changed, for example after a
    /// window opened or a local ceiling changed.
    StateChanged,
}

impl StaleApprovalTarget {
    pub const RECONNECTED_CODE: &'static str = "approval_target_reconnected";
    pub const STATE_CHANGED_CODE: &'static str = "approval_target_state_changed";

    fn reason(self) -> (&'static str, &'static str) {
        match self {
            Self::Reconnected => (
                Self::RECONNECTED_CODE,
                "The device reconnected after this request, so its approval no longer applies. Nothing ran. Request it again with the same parameters if it is still needed.",
            ),
            Self::StateChanged => (
                Self::STATE_CHANGED_CODE,
                "The device state changed after this request, so its approval no longer applies. Nothing ran. Request it again with the same parameters if it is still needed.",
            ),
        }
    }
}

/// The device's current state as the deciding host sees it.
#[derive(Debug, Clone, Copy)]
pub struct CurrentApprovalTarget<'a> {
    pub connection_id: &'a str,
    /// Readiness revision and interactive session incarnation, when the host
    /// holds a fresh readiness record. Without one nothing beyond the
    /// connection is compared.
    pub readiness: Option<(u64, &'a str)>,
}

/// Compare a pending device request with the device's current connection
/// (`None` when it is offline). Requests without a frozen device target are
/// never stale.
pub fn stale_approval_target(
    request: &crate::dynamic_run::PermissionRequest,
    current: Option<CurrentApprovalTarget<'_>>,
) -> Option<StaleApprovalTarget> {
    let command = request.exact_command();
    let read = request.selected_device_target();
    let frozen = command
        .map(|command| command.target_connection_id())
        .or_else(|| read.map(|target| target.connection_id.as_str()))?;
    let Some(current) = current else {
        return Some(StaleApprovalTarget::Reconnected);
    };
    if current.connection_id != frozen {
        return Some(StaleApprovalTarget::Reconnected);
    }
    let (revision, incarnation) = current.readiness?;
    if command.is_some_and(|command| {
        command.target_session_id != format!("{}:{incarnation}", current.connection_id)
    }) {
        return Some(StaleApprovalTarget::Reconnected);
    }
    read.is_some_and(|target| target.readiness_revision != revision)
        .then_some(StaleApprovalTarget::StateChanged)
}

/// An owner's approval of a stale request becomes a system refusal the model
/// sees, so the turn resumes and the model can request again; nothing is
/// granted. An owner's refusal stays theirs. Returns whether the owner had
/// approved, for the host's audit record.
pub fn record_stale_target_decision(
    decisions: &mut [crate::dynamic_run::PermissionDecisionItem],
    source: &mut crate::dynamic_run::PermissionDecisionSource,
    stale: StaleApprovalTarget,
) -> bool {
    use crate::dynamic_run::{PermissionDecisionSource, PermissionItemDecision};
    if !decisions
        .iter()
        .any(|item| matches!(item.decision, PermissionItemDecision::Approve { .. }))
    {
        return false;
    }
    for item in decisions {
        item.decision = PermissionItemDecision::Deny;
    }
    let (reason_code, reason) = stale.reason();
    *source = PermissionDecisionSource::SystemDecision {
        reason_code: reason_code.into(),
        reason: reason.into(),
    };
    true
}

/// An owner's approval whose request no longer passes the current policy (the
/// command plan, its target or the device's policy changed since the request
/// was made) cannot be granted. Like a stale target it becomes a system refusal
/// the model sees, so the turn resumes and the model can request again instead
/// of the card staying pending. Only a non-retryable `PermissionDenied` from
/// revalidation qualifies; any other failure is still the caller's error.
pub fn record_outdated_owner_approval(
    decisions: &mut [crate::dynamic_run::PermissionDecisionItem],
    source: &mut crate::dynamic_run::PermissionDecisionSource,
    error: &AgentError,
) -> bool {
    error.kind == AgentErrorKind::PermissionDenied
        && !error.retryable
        && record_stale_target_decision(decisions, source, StaleApprovalTarget::StateChanged)
}

/// Bind grants compiled from a complete AI-reviewed permission decision to the
/// current owner delegation. The caller must commit the decision, review rows,
/// grants and resume in one fenced transaction. The generic grant matcher will
/// reject these grants until that transaction's dispatch path rechecks the
/// current delegation and review provenance.
#[allow(clippy::too_many_arguments)]
pub fn bind_ai_permission_grants(
    session: &PersistedAgentSession,
    request: &crate::dynamic_run::PermissionRequest,
    decided: &crate::dynamic_run::PermissionDecidedEvent,
    delegation: &crate::approval_delegation::ApprovalDelegation,
    current_goal: Option<(&str, u64)>,
    now_unix_ms: u64,
    grants: &mut Vec<CapabilityGrant>,
) -> Result<(), AgentError> {
    use crate::dynamic_run::{PermissionDecisionSource, PermissionItemDecision};
    if session.surface != crate::session::AgentSessionSurface::AiAgent {
        return Err(internal("AI permission grant requires an AI Agent session"));
    }
    decided
        .validate()
        .map_err(|_| internal("invalid AI permission decision"))?;
    request
        .validate()
        .map_err(|_| internal("invalid AI permission request"))?;
    delegation
        .require_current_for_session(session)
        .map_err(|_| internal("AI approval delegation is no longer current"))?;
    if decided.event.run_id != session.conversation_id
        || decided.request_id != request.request_id
        || decided.request_input_revision != session.input_revision
        || decided.request_input_revision != request.input_revision
        || decided.items.len() != request.items.len()
    {
        return Err(internal(
            "AI permission decision no longer matches its request",
        ));
    }
    let PermissionDecisionSource::AutomaticReview {
        delegation_id,
        delegation_revision,
        reviews,
        ..
    } = &decided.decision_source
    else {
        return Err(internal("permission decision is not an AI review"));
    };
    if delegation_id != &delegation.delegation_id || *delegation_revision != delegation.revision {
        return Err(internal("AI permission decision uses another delegation"));
    }
    let mut replay = request.clone();
    let state = replay
        .apply_user_decision(&decided.items)
        .map_err(|_| internal("AI permission decision widens the request"))?;
    if state != decided.resulting_state {
        return Err(internal("AI permission decision state is inconsistent"));
    }
    let approved_count = decided
        .items
        .iter()
        .filter(|item| matches!(item.decision, PermissionItemDecision::Approve { .. }))
        .count();
    if grants.len() != approved_count {
        return Err(internal("AI permission grant count is inconsistent"));
    }
    let mut staged = grants.clone();
    let mut seen_items = std::collections::BTreeSet::new();
    for grant in &mut staged {
        let mut matches = request.items.iter().filter(|item| {
            permission_item_grant_id(&session.conversation_id, request, &item.item_id)
                == grant.grant_id
        });
        let item = matches
            .next()
            .ok_or_else(|| internal("AI grant has no reviewed item"))?;
        if matches.next().is_some()
            || !seen_items.insert(item.item_id.as_str())
            || !decided.items.iter().any(|decision| {
                decision.item_id == item.item_id
                    && matches!(decision.decision, PermissionItemDecision::Approve { .. })
            })
            || !matches!(grant.issued_by, CapabilityGrantIssuer::UserDecision)
            || grant.actor_id != session.actor_id
            || grant.run_id != session.conversation_id
            || grant.target_device_id != permission_device_id(session, request)
            || grant.input_revision != request.input_revision
            || grant.policy_revision != session.policy_revision
            || grant.provider_id != item.provider_id
            || grant.tool_name != item.tool_name
            || grant.effect != item.expected_effect
        {
            return Err(internal("AI grant is not bound to this reviewed item"));
        }
        let review = reviews
            .iter()
            .find(|review| review.item_id == item.item_id)
            .ok_or_else(|| internal("AI grant has no review evidence"))?;
        if review.candidate_expires_at_unix_ms <= now_unix_ms {
            return Err(internal("AI review candidate has expired"));
        }
        grant.issued_by = CapabilityGrantIssuer::AiApproval(AiApprovalGrantProvenance {
            delegation_id: delegation.delegation_id.clone(),
            delegation_revision: delegation.revision,
            model_config_revision: review.model_config_revision,
            candidate_id: review.candidate_id.clone(),
            decision_event_id: decided.event.event_id.clone(),
            goal_id: current_goal.map(|(id, _)| id.to_owned()),
            goal_revision: current_goal.map(|(_, revision)| revision),
        });
        grant
            .validate()
            .map_err(|_| internal("invalid AI-issued grant"))?;
    }
    *grants = staged;
    Ok(())
}

pub fn requires_original_read_context(
    request: &crate::dynamic_run::PermissionRequest,
    decisions: &[crate::dynamic_run::PermissionDecisionItem],
) -> bool {
    request.items.iter().any(|item| {
        requires_objects(&item.tool_name)
            && decisions.iter().any(|decision| {
                decision.item_id == item.item_id
                    && matches!(
                        decision.decision,
                        crate::dynamic_run::PermissionItemDecision::Approve { .. }
                    )
            })
    })
}

pub fn bind_no_review_grant(
    session: &PersistedAgentSession,
    preference: &crate::agent_approval_mode::AgentApprovalPreference,
    decided: &crate::dynamic_run::PermissionDecidedEvent,
    grants: &mut [CapabilityGrant],
) -> Result<(), AgentError> {
    let crate::dynamic_run::PermissionDecisionSource::OwnerNoReview { authorization } =
        &decided.decision_source
    else {
        return Ok(());
    };
    let [grant] = grants else {
        return Err(internal("unattended action requires one exact grant"));
    };
    grant.issued_by = CapabilityGrantIssuer::OwnerNoReview(authorization.clone());
    if grant.validate().is_err() || !preference.matches_unattended_grant(session, decided, grant) {
        return Err(internal("unattended grant no longer matches its proposal"));
    }
    Ok(())
}

pub fn bind_no_review_command_grant(
    session: &PersistedAgentSession,
    preference: &crate::agent_approval_mode::AgentApprovalPreference,
    decided: &crate::dynamic_run::PermissionDecidedEvent,
    grants: &mut [CapabilityGrant],
) -> Result<(), AgentError> {
    bind_no_review_grant(session, preference, decided, grants)
}

/// Compile and bind a single `OneShotExact` grant issued under `OwnerNoReview`,
/// permitting exact single-call UI action / background input / raw input /
/// output input grants without expanding into multi-use application scope.
pub fn build_no_review_permission_grants(
    session: &PersistedAgentSession,
    request: &crate::dynamic_run::PermissionRequest,
    decisions: &[crate::dynamic_run::PermissionDecisionItem],
    context: &PermissionGrantIssuanceContext<'_>,
    original_reads: Option<&ReadContextSelection>,
    preference: &crate::agent_approval_mode::AgentApprovalPreference,
    decided: &crate::dynamic_run::PermissionDecidedEvent,
) -> Result<Vec<CapabilityGrant>, AgentError> {
    let mut grants =
        compile_permission_grants(session, request, decisions, context, original_reads, true)?;
    bind_no_review_grant(session, preference, decided, &mut grants)?;
    Ok(grants)
}

pub struct PermissionGrantIssuanceContext<'a> {
    pub surface: ProductSurface,
    pub registry: &'a ProviderRegistry,
    pub inventory: &'a [CapabilityAvailability],
    pub readiness_revision: u64,
    pub now_unix_ms: u64,
    /// Current server-issued, readiness-bound object references selected by
    /// capability rather than by a persisted user attachment. These resolve a
    /// non-exact request's `selected:server_resolved` placeholder. A persisted
    /// original live-read target or exact semantic-action target stays bound to
    /// its own live reference; the edge re-resolves and revalidates that
    /// reference immediately before observing or mutating the application.
    pub implicit_fresh_object_refs: &'a [ObjectRef],
}

/// Compile a complete, non-expanding owner decision against current server facts.
pub fn build_permission_grants(
    session: &PersistedAgentSession,
    request: &crate::dynamic_run::PermissionRequest,
    decisions: &[crate::dynamic_run::PermissionDecisionItem],
    context: &PermissionGrantIssuanceContext<'_>,
    original_reads: Option<&ReadContextSelection>,
) -> Result<Vec<CapabilityGrant>, AgentError> {
    compile_permission_grants(session, request, decisions, context, original_reads, false)
}

fn compile_permission_grants(
    session: &PersistedAgentSession,
    request: &crate::dynamic_run::PermissionRequest,
    decisions: &[crate::dynamic_run::PermissionDecisionItem],
    context: &PermissionGrantIssuanceContext<'_>,
    original_reads: Option<&ReadContextSelection>,
    allow_exact_desktop_action: bool,
) -> Result<Vec<CapabilityGrant>, AgentError> {
    crate::agent_policy::require_current_policy(session.policy_revision)?;
    request
        .validate()
        .map_err(|error| internal(format!("invalid permission request: {error}")))?;
    if request.input_revision != session.input_revision {
        return Err(internal("permission request needs revalidation"));
    }
    if !crate::agent_policy::permits_permission_request(session, request) {
        return Err(internal(
            "permission request is outside the conversation authority",
        ));
    }
    let device_id = permission_device_id(session, request);
    request
        .clone()
        .apply_user_decision(decisions)
        .map_err(|error| internal(format!("invalid permission decision: {error}")))?;
    if context.readiness_revision == 0 || context.now_unix_ms == 0 {
        return Err(internal("invalid grant issuance readiness or clock"));
    }
    if request
        .selected_device_target()
        .is_some_and(|target| target.readiness_revision != context.readiness_revision)
    {
        // The device's readiness moved on since the request froze its target,
        // for example its session worker restarted: the approval no longer
        // applies, and an owner's approval becomes a system refusal.
        return Err(AgentError {
            kind: AgentErrorKind::PermissionDenied,
            message: "the device state changed since this request; request permission again".into(),
            retryable: false,
            safe_for_model: true,
            error_code: None,
        });
    }
    let decisions = decisions
        .iter()
        .map(|item| (item.item_id.as_str(), &item.decision))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut grants = Vec::new();
    for requested in &request.items {
        let Some(crate::dynamic_run::PermissionItemDecision::Approve {
            resource_scope,
            operation_scope,
            export_destinations,
            max_uses,
        }) = decisions.get(requested.item_id.as_str()).copied()
        else {
            continue;
        };
        if requested.operation_scope == [crate::permission_tools::UI_WAIT_OPERATION]
            && (operation_scope != &requested.operation_scope || *max_uses != 1)
        {
            return Err(internal("UI wait requires the single approved observation"));
        }
        if device_id.is_empty()
            && !original_reads.is_some_and(|selection| {
                selection.is_selectable_input()
                    && selection.tool_names.contains(&requested.tool_name)
            })
        {
            return Err(internal(
                "approved web tool was not selected on the original input",
            ));
        }
        let provider = context
            .registry
            .provider(&requested.provider_id)
            .ok_or_else(|| internal("approved permission Provider is no longer registered"))?;
        if requested.tool_name == "app_launch" {
            let binding = requested.launch_confirmation.as_ref().ok_or_else(|| {
                internal("application identity is missing; request permission again")
            })?;
            // The binding was frozen for this session's actor, device, policy and
            // input when the request was made; what can change since is whether
            // its launch target was resolved, the device's readiness, and the
            // scope the owner decided.
            if binding.target().is_none()
                || binding.subject().readiness_revision != context.readiness_revision
                || binding.resource_scope() != *resource_scope
            {
                return Err(internal(
                    "application identity no longer matches this owner decision",
                ));
            }
        }
        if requested.tool_name == crate::command_confirmation::COMMAND_TOOL {
            let confirmation = requested.command_confirmation.as_ref().ok_or_else(|| {
                internal("command confirmation is missing; request permission again")
            })?;
            // The confirmation was frozen for this session's actor, device and
            // policy when the request was made. The owner's decided scope must
            // match it, and revalidation below re-derives it from the device's
            // current facts.
            if confirmation.resource_scope()? != *resource_scope {
                return Err(internal(
                    "command confirmation does not match this owner decision",
                ));
            }
            context
                .registry
                .command_policy()
                .ok_or_else(|| internal("command policy is unavailable"))?
                .revalidate(
                    confirmation,
                    requested
                        .canonical_input_json
                        .as_deref()
                        .ok_or_else(|| internal("command input is missing"))?,
                    session.input_revision,
                )?;
        }
        if requested.tool_name == crate::tool_names::SKILL_MATERIALIZE_BUNDLE {
            let confirmation = requested
                .skill_materialize_confirmation
                .as_ref()
                .ok_or_else(|| {
                    internal("skill bundle metadata is missing; request permission again")
                })?;
            crate::skill_materialize::validate_confirmation(confirmation).map_err(|_| {
                internal("skill bundle metadata is invalid; request permission again")
            })?;
            if *max_uses != 1 {
                return Err(internal(
                    "skill_materialize_bundle requires a single-use exact approval",
                ));
            }
            let call = crate::chat::ToolCall {
                id: requested.item_id.clone(),
                name: requested.tool_name.clone(),
                arguments_json: requested
                    .canonical_input_json
                    .clone()
                    .ok_or_else(|| internal("skill_materialize_bundle requires exact input"))?,
            };
            let dir = crate::file_scope::select_device_directory(
                session,
                device_id,
                &call,
                context.now_unix_ms,
            )
            .map_err(|_| {
                internal("approved artifact source or directory is unavailable; request permission again")
            })?;
            if crate::capability_grant::fresh_object_resource_scope(std::slice::from_ref(&dir))
                != *resource_scope
            {
                return Err(internal(
                    "approved artifact source or directory changed; prepare a current exact permission before execution",
                ));
            }
        }
        let capability = provider
            .capabilities
            .iter()
            .find(|capability| capability.tool_spec.name == requested.tool_name)
            .ok_or_else(|| internal("approved permission tool is no longer registered"))?;
        if capability.wire.effect != requested.expected_effect
            || !capability.wire.surfaces.contains(&context.surface)
        {
            return Err(internal(
                "approved permission no longer matches the compiled capability contract",
            ));
        }
        let availability = context
            .inventory
            .iter()
            .find(|item| {
                item.provider_id == requested.provider_id
                    && item.capability_id == capability.wire.capability_id
                    && item.tool_name == requested.tool_name
            })
            .ok_or_else(|| internal("approved permission has no current readiness fact"))?;
        if !availability.callable() {
            return Err(internal(
                "approved permission capability is no longer ready; refresh and decide again",
            ));
        }
        let result_read_call = crate::chat::ToolCall {
            id: requested.item_id.clone(),
            name: requested.tool_name.clone(),
            arguments_json: requested
                .canonical_input_json
                .clone()
                .unwrap_or_else(|| "{}".into()),
        };
        let artifact =
            if crate::provider_preflight::ArtifactCallPreflight::supports(&requested.tool_name) {
                Some(
                    crate::provider_preflight::ArtifactCallPreflight::from_device_session(
                        context.registry,
                        context.surface,
                        session,
                        device_id,
                        &result_read_call,
                        context.now_unix_ms,
                    )?,
                )
            } else {
                None
            };
        if artifact
            .as_ref()
            .is_some_and(|plan| plan.resource_scope() != requested.resource_scope.as_slice())
        {
            return Err(internal(
                "approved artifact source or directory changed; prepare a current exact permission before execution",
            ));
        }
        let result_read =
            crate::provider_preflight::text_file::uses_session_file_read(&result_read_call)?;
        if crate::file_model_input::is_read(&requested.tool_name) && !result_read {
            return Err(internal(
                "file read approval requires a current file source",
            ));
        }
        let original_read = if result_read {
            let message = session
                .authorization_requirement()
                .ok_or_else(|| internal("original file read input missing"))?;
            let destination = message
                .data_envelope
                .as_ref()
                .and_then(|e| e.allowed_destinations.first())
                .ok_or_else(|| internal("original file read destination missing"))?;
            let read = crate::provider_preflight::text_file::ResultFileRead::build_for_device(
                session,
                device_id,
                &result_read_call,
                destination,
                context.now_unix_ms,
            )?;
            Some((read.files(), read.valid_until_unix_ms))
        } else if crate::input_read_context::live_read::target_kind(&requested.tool_name).is_some()
        {
            let original = original_reads
                .ok_or_else(|| internal("original live read selection is missing"))?;
            original.validate()?;
            let message = session
                .authorization_requirement()
                .ok_or_else(|| internal("original live input is missing"))?;
            let destination = message
                .data_envelope
                .as_ref()
                .and_then(|envelope| envelope.allowed_destinations.first())
                .ok_or_else(|| internal("original live destination is missing"))?;
            crate::input_read_context::live_read::validate_input_on(
                original,
                message,
                destination,
                context.now_unix_ms,
                Some(device_id),
            )?;
            let target = crate::input_read_context::live_read::target(
                original,
                device_id,
                &requested.tool_name,
                context.now_unix_ms,
            )?;
            Some((
                vec![target.object_ref.clone()],
                crate::input_read_context::live_read::expiry(original, target)?,
            ))
        } else if requires_objects(&requested.tool_name) {
            let original = original_reads
                .ok_or_else(|| internal("original object read selection is missing"))?;
            original.validate()?;
            let destination = original
                .terminal_outputs
                .first()
                .or_else(|| original.object_attachments.first())
                .and_then(|object| object.envelope.allowed_destinations.first())
                .ok_or_else(|| internal("original object destination is missing"))?;
            if requested.tool_name == "terminal_read_output" {
                original.validate_terminal(session, destination, context.now_unix_ms)?;
            }
            crate::input_read_context::validate_current_device_objects(
                session,
                &original.object_attachments,
                destination,
                context.now_unix_ms,
                device_id,
            )?;
            let binding = ObjectReadBinding {
                original,
                device_id,
                destination,
                now_unix_ms: context.now_unix_ms,
            };
            let call = crate::chat::ToolCall {
                id: requested.item_id.clone(),
                name: requested.tool_name.clone(),
                arguments_json: "{}".into(),
            };
            let expiry = binding.expiry(&call)?;
            let references = binding
                .selected(&call)?
                .into_iter()
                .map(|object| {
                    serde_json::from_str::<ObjectRef>(&object.object_ref.opaque_token)
                        .map_err(|_| internal("invalid original object reference"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            Some((references, expiry))
        } else {
            None
        };
        let sensitive_content = capability.wire.data_policy.reads.iter().any(|category| {
            !matches!(
                category,
                CapabilityDataCategory::UserRequest | CapabilityDataCategory::FileMetadata
            )
        });
        let exact_external_query = capability.wire.authorization_hint.resources
            == [AuthorizationResourceKind::ExternalQuery];
        let application_scope = crate::application_ui::from_canonical(
            &requested.tool_name,
            requested.canonical_input_json.as_deref(),
        );
        let exact_desktop_action = allow_exact_desktop_action
            && matches!(
                capability.required_capability,
                desk_agent_protocol::Capability::DesktopRunUiActionsConfirmed
                    | desk_agent_protocol::Capability::DesktopSendBackgroundInputConfirmed
            )
            && application_scope.is_none()
            && *max_uses == 1
            && requested.canonical_input_json.is_some()
            && requested.canonical_input_digest_sha256.is_some()
            && export_destinations.is_empty();
        if matches!(
            capability.required_capability,
            desk_agent_protocol::Capability::DesktopRunUiActionsConfirmed
                | desk_agent_protocol::Capability::DesktopSendBackgroundInputConfirmed
        ) && application_scope.is_none()
            && !exact_desktop_action
        {
            return Err(internal(
                "native UI approval requires application_scope; exact target/action approvals are not supported",
            ));
        }
        let exact_output_input = capability.required_capability
            == desk_agent_protocol::Capability::DesktopSendOutputInputConfirmed;
        let exact_raw_input = capability.required_capability
            == desk_agent_protocol::Capability::DesktopSendRawInputConfirmed;
        let text_mutation = crate::provider_preflight::text_file::TextMutationPreflight::supports(
            &requested.tool_name,
        );
        let restore_changes = requested.tool_name == crate::tool_names::FILE_RESTORE_CHANGES;
        let external_web_host = capability.wire.authorization_hint.resources
            == [AuthorizationResourceKind::ExternalWebHost];
        let resource_scope = if external_web_host {
            let call = crate::chat::ToolCall {
                id: requested.item_id.clone(),
                name: requested.tool_name.clone(),
                arguments_json: requested
                    .canonical_input_json
                    .clone()
                    .ok_or_else(|| internal("approved web host has no URL input"))?,
            };
            let expected = crate::web_research::validate_fetch_arguments(&call)?.resource_scope();
            if requested.resource_scope != expected || *resource_scope != expected {
                return Err(internal(
                    "approved web host does not match its validated URL",
                ));
            }
            expected
        } else if let Some(scope) = &application_scope {
            let expected = crate::application_ui::resource(&scope.application);
            if expected != *resource_scope
                || operation_scope.is_empty()
                || operation_scope.iter().any(|operation| {
                    !scope
                        .actions
                        .iter()
                        .copied()
                        .map(|action| {
                            crate::application_ui::operation_for_tool(&requested.tool_name, action)
                        })
                        .any(|allowed| allowed == *operation)
                })
            {
                return Err(internal("application UI approval scope is invalid"));
            }
            expected
        } else if exact_desktop_action {
            let canonical = requested
                .canonical_input_json
                .as_deref()
                .ok_or_else(|| internal("exact desktop action has no canonical input"))?;
            let native = crate::chat::ToolCall {
                id: requested.item_id.clone(),
                name: requested.tool_name.clone(),
                arguments_json: canonical.to_string(),
            };
            let application = match capability.required_capability {
                desk_agent_protocol::Capability::DesktopRunUiActionsConfirmed => {
                    crate::provider_preflight::ui_action_from_call(&native)
                        .map_err(|_| internal("exact desktop action input is invalid"))?;
                    crate::provider_preflight::ui_application_from_call(&native)
                        .map_err(|_| internal("exact desktop action application is invalid"))?
                }
                desk_agent_protocol::Capability::DesktopSendBackgroundInputConfirmed => {
                    crate::provider_preflight::background_input_from_call(&native)
                        .map_err(|_| internal("exact desktop action input is invalid"))?;
                    crate::provider_preflight::background_application_from_call(&native)
                        .map_err(|_| internal("exact desktop action application is invalid"))?
                }
                _ => unreachable!(),
            };
            let steps = crate::application_batch::actions(&native)
                .map_err(|_| internal("exact desktop action steps are invalid"))?;
            let expected_resources = crate::application_ui::resource(&application);
            let expected_ops = crate::application_batch::operation_scope(&steps);
            if expected_resources != *resource_scope
                || operation_scope.is_empty()
                || operation_scope
                    .iter()
                    .any(|operation| !expected_ops.contains(operation))
            {
                return Err(internal("exact desktop action scope is invalid"));
            }
            expected_resources
        } else if exact_output_input {
            let call = crate::chat::ToolCall {
                id: requested.item_id.clone(),
                name: requested.tool_name.clone(),
                arguments_json: requested
                    .canonical_input_json
                    .clone()
                    .ok_or_else(|| internal("output input requires exact arguments"))?,
            };
            let preflight = crate::provider_preflight::WaylandOutputInputPreflight::from_history(
                context.registry,
                context.surface,
                &call,
                &session.conversation,
                context.now_unix_ms,
            )?;
            if preflight.resource_scope() != resource_scope.as_slice()
                || operation_scope.as_slice() != ["wayland_output_input:exact_step"]
            {
                return Err(internal(
                    "whole-output input requires the exact independently approved scope",
                ));
            }
            preflight.resource_scope().to_vec()
        } else if text_mutation || restore_changes {
            use crate::provider_preflight::text_file::TextMutationPreflight;
            let call = crate::chat::ToolCall {
                id: requested.item_id.clone(),
                name: requested.tool_name.clone(),
                arguments_json: requested
                    .canonical_input_json
                    .clone()
                    .ok_or_else(|| internal("text mutation requires exact input"))?,
            };
            let preflight = if restore_changes {
                TextMutationPreflight::restore_dispatch(
                    session,
                    device_id,
                    context.surface,
                    &call,
                    TextMutationPreflight::restore_commands_enabled(context.registry, device_id),
                    context.now_unix_ms,
                )?
            } else {
                TextMutationPreflight::from_device_session(
                    session,
                    device_id,
                    context.surface,
                    &call,
                    context.now_unix_ms,
                )?
            };
            preflight
                .resource_scope()
                .iter()
                .filter(|scope| {
                    resource_scope.contains(scope)
                        || resource_scope
                            .iter()
                            .any(|s| s == "selected:server_resolved")
                })
                .cloned()
                .collect()
        } else if exact_raw_input {
            #[derive(serde::Deserialize)]
            struct DesktopActionTarget {
                target: ObjectRef,
            }
            let canonical = requested
                .canonical_input_json
                .as_deref()
                .ok_or_else(|| internal("approved raw input action has no exact input"))?;
            let input: DesktopActionTarget = serde_json::from_str(canonical)
                .map_err(|_| internal("approved desktop action input is invalid"))?;
            let expected_kind = match capability.required_capability {
                desk_agent_protocol::Capability::DesktopSendRawInputConfirmed => {
                    ObjectKind::Application
                }
                _ => unreachable!(),
            };
            if input.target.object_kind != expected_kind {
                return Err(internal("approved desktop action target kind is invalid"));
            }
            if capability.required_capability
                == desk_agent_protocol::Capability::DesktopSendRawInputConfirmed
            {
                #[derive(serde::Deserialize)]
                struct RawInputOnly {
                    action: desk_agent_protocol::computer_use::RawInputAction,
                }
                let action: RawInputOnly = serde_json::from_str(canonical)
                    .map_err(|_| internal("approved raw input action is invalid"))?;
                action.action.validate().map_err(|_| {
                    internal("approved raw input action is outside the bounded allowlist")
                })?;
            }
            crate::capability_grant::fresh_object_resource_scope(&[input.target])
                .into_iter()
                .filter(|scope| resource_scope.contains(scope))
                .collect()
        } else if capability.wire.authorization_hint.resources
            == [AuthorizationResourceKind::FreshObjectReference]
        {
            let exact_requested_scope = artifact
                .as_ref()
                .map(|plan| plan.resource_scope().to_vec())
                .or_else(|| {
                    requested
                        .canonical_input_json
                        .as_ref()
                        .filter(|_| {
                            !requested.resource_scope.is_empty()
                                && requested
                                    .resource_scope
                                    .iter()
                                    .all(|scope| scope.starts_with("selected:sha256:"))
                        })
                        .map(|_| requested.resource_scope.clone())
                });
            let object_refs = if exact_requested_scope.is_some() {
                Vec::new()
            } else if let Some((references, _)) = &original_read {
                references.clone()
            } else {
                context
                    .implicit_fresh_object_refs
                    .iter()
                    .filter(|object_ref| {
                        object_ref_matches_fresh_object_capability(
                            capability.required_capability,
                            object_ref,
                        )
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            };
            let exact = exact_requested_scope.unwrap_or_else(|| {
                crate::capability_grant::fresh_object_resource_scope(&object_refs)
            });
            if exact.is_empty() {
                return Err(internal(
                    "approved permission has no exact active selected object",
                ));
            }
            // The placeholder selects current server-held objects as a group.
            // Exact references may be narrowed individually. Neither form can
            // restore a resource the owner removed from their decision.
            if resource_scope
                .iter()
                .any(|scope| scope == "selected:server_resolved")
            {
                exact
            } else {
                exact
                    .into_iter()
                    .filter(|scope| resource_scope.contains(scope))
                    .collect()
            }
        } else if exact_external_query {
            // Query authority is derived from the immutable request input.
            requested
                .resource_scope
                .iter()
                .filter(|scope| resource_scope.contains(scope))
                .cloned()
                .collect()
        } else {
            resource_scope.clone()
        };
        let risk_tier = if requested.selected_device_target.is_some()
            && requested.canonical_input_json.is_some()
        {
            crate::provider_preflight::classify_provider_call(
                capability,
                &crate::chat::ToolCall {
                    id: requested.item_id.clone(),
                    name: requested.tool_name.clone(),
                    arguments_json: requested
                        .canonical_input_json
                        .clone()
                        .ok_or_else(|| internal("missing selected read input"))?,
                },
            )?
        } else {
            classify_capability_risk(
                capability.wire.effect,
                CapabilityRiskSignals {
                    sensitive_content,
                    external_egress: capability.wire.data_policy.may_export_data,
                    destructive_or_overwrite: text_mutation || restore_changes,
                    unpredictable_input: false,
                },
            )
        };
        let (use_policy, canonical_input_digest_sha256) = if external_web_host {
            (CapabilityGrantUsePolicy::UntilRevoked, None)
        } else if application_scope.is_some() {
            (CapabilityGrantUsePolicy::Reusable, None)
        } else if risk_tier == desk_agent_protocol::capability_grant::CapabilityRiskTier::R3
            || exact_desktop_action
            || exact_raw_input
            || requested.operation_scope == [crate::permission_tools::UI_WAIT_OPERATION]
            || requested.tool_name == crate::tool_names::DIRECTORY_CREATE
            || requested.tool_name == crate::tool_names::SKILL_MATERIALIZE_BUNDLE
        {
            if *max_uses != 1 || requested.canonical_input_json.is_none() {
                return Err(internal(
                    "exact permission requires one use and an exact canonical input contract",
                ));
            }
            (
                CapabilityGrantUsePolicy::OneShotExact,
                requested.canonical_input_digest_sha256.clone(),
            )
        } else {
            (
                CapabilityGrantUsePolicy::Reusable,
                requested.canonical_input_digest_sha256.clone(),
            )
        };
        let _ = (&original_read, &artifact);
        let grant_id =
            permission_item_grant_id(&session.conversation_id, request, &requested.item_id);
        let export_destinations = if exact_external_query {
            requested.export_destinations.iter()
            .filter(|destination| matches!(destination, DestinationIdentity::WebResearch { connector_id } if crate::web_research::search_connector_metadata(connector_id).is_some()))
            .filter(|destination| export_destinations.contains(destination))
            .cloned()
            .collect()
        } else if exact_raw_input || exact_desktop_action {
            requested
                .export_destinations
                .iter()
                .filter(|destination| export_destinations.contains(destination))
                .cloned()
                .collect()
        } else {
            export_destinations.clone()
        };
        crate::file_scope::validate_device_artifact_scope(
            session,
            requested
                .selected_device_target
                .as_ref()
                .map_or(session.device_id.as_str(), |target| {
                    target.device_id.as_str()
                }),
            &requested.tool_name,
            &resource_scope,
            context.now_unix_ms,
        )
        .map_err(|_| {
            internal("file operation requires a current approved conversation directory")
        })?;
        grants.push(CapabilityGrant {
            schema_version: CAPABILITY_GRANT_SCHEMA_VERSION,
            grant_id,
            actor_id: session.actor_id.clone(),
            run_id: session.conversation_id.clone(),
            input_revision: request.input_revision,
            surface: context.surface,
            target_device_id: device_id.into(),
            target_session_id: None,
            provider_id: requested.provider_id.clone(),
            capability_id: capability.wire.capability_id.clone(),
            tool_name: requested.tool_name.clone(),
            tool_schema_version: capability.wire.input_schema_version,
            effect: capability.wire.effect,
            risk_tier,
            resource_scope,
            operation_scope: operation_scope.clone(),
            export_destinations,
            allowed_envelope_ids: Vec::new(),
            use_policy,
            canonical_input_digest_sha256,
            issued_by: CapabilityGrantIssuer::UserDecision,
            issued_at_unix_ms: context.now_unix_ms,
            remaining_uses: if external_web_host { 1 } else { *max_uses },
            limits: CapabilityGrantLimits {
                max_bytes_per_call: capability.wire.limits.max_output_bytes,
                max_items_per_call: capability.wire.limits.max_objects,
                max_calls: if external_web_host { 1 } else { *max_uses },
            },
            policy_revision: session.policy_revision,
            readiness_revision: context.readiness_revision,
            revoked_at_unix_ms: None,
            revoked_reason: None,
        });
    }
    for grant in &grants {
        grant
            .validate()
            .map_err(|error| internal(format!("invalid compiled grant: {error}")))?;
    }
    Ok(grants)
}

fn object_ref_matches_fresh_object_capability(
    capability: desk_agent_protocol::Capability,
    object_ref: &ObjectRef,
) -> bool {
    (matches!(
        capability,
        desk_agent_protocol::Capability::BrowserObserve
            | desk_agent_protocol::Capability::BrowserNavigateConfirmed
            | desk_agent_protocol::Capability::BrowserInputConfirmed
    ) && object_ref.object_kind == ObjectKind::BrowserSurface)
        || (capability == desk_agent_protocol::Capability::DraftPrepareEmailConfirmed
            && object_ref.object_kind == ObjectKind::Application)
        || (matches!(
            capability,
            desk_agent_protocol::Capability::SpreadsheetInspectLive
                | desk_agent_protocol::Capability::SpreadsheetUpdateLiveConfirmed
        ) && object_ref.object_kind == ObjectKind::Range)
        || (matches!(
            capability,
            desk_agent_protocol::Capability::DocumentInspectLive
                | desk_agent_protocol::Capability::DocumentReplaceLiveBodyConfirmed
        ) && object_ref.object_kind == ObjectKind::Document)
        || (matches!(
            capability,
            desk_agent_protocol::Capability::PresentationInspectLive
                | desk_agent_protocol::Capability::PresentationUpdateLiveConfirmed
        ) && object_ref.object_kind == ObjectKind::Slide)
}

fn internal(message: impl Into<String>) -> AgentError {
    AgentError {
        kind: AgentErrorKind::Internal,
        message: message.into(),
        retryable: false,
        safe_for_model: false,
        error_code: None,
    }
}

#[cfg(test)]
mod tests;

/// Display only. A mixed batch has no single approver. Match exactly the
/// grant's input, request and item before looking at an individual decision.
pub fn tool_authorization(
    session: &crate::session::PersistedAgentSession,
    grant: &desk_agent_protocol::capability_grant::CapabilityGrant,
    concrete_call_reviewed: bool,
) -> Option<desk_agent_protocol::agent_event::ToolAuthorization> {
    use crate::dynamic_run::PermissionDecisionActor as Actor;
    use desk_agent_protocol::agent_event::{ToolAuthority as Source, ToolAuthorization};
    use desk_agent_protocol::capability_grant::CapabilityGrantIssuer as Issuer;
    let authority = match &grant.issued_by {
        Issuer::PolicyAuto => Source::PolicyAuto,
        Issuer::ScheduledRun { .. } | Issuer::ScheduledRunException(_) => Source::ScheduledRun,
        Issuer::ApprovalExemption(_) => Source::CommandTemplate,
        Issuer::AiApproval(_) => Source::AiApproval,
        Issuer::OwnerNoReview(_) => Source::OwnerNoReview,
        Issuer::UserDecision => {
            let decision = session
                .permission_requests
                .iter()
                .filter(|request| request.input_revision == grant.input_revision)
                .find_map(|request| {
                    let item = request.items.iter().find(|item| {
                        item.tool_name == grant.tool_name
                            && permission_item_grant_id(&grant.run_id, request, &item.item_id)
                                == grant.grant_id
                    })?;
                    session
                        .permission_decisions
                        .iter()
                        .find(|d| {
                            d.request_id == request.request_id
                                && d.input_revision == grant.input_revision
                        })?
                        .items
                        .iter()
                        .find(|d| d.item_id == item.item_id)
                });
            match decision {
                None => Source::OwnerApproval,
                Some(item) if !item.approved => return None,
                Some(item) => match item.actor {
                    Actor::Owner => Source::OwnerApproval,
                    Actor::AiApproval => Source::AiApproval,
                    Actor::OwnerNoReview => Source::OwnerNoReview,
                    Actor::System | Actor::Mixed => return None,
                },
            }
        }
    };
    Some(ToolAuthorization {
        authority,
        concrete_call_reviewed,
    })
}

/// Presentation-only lookup through the immutable grant issued for an exact request item.
pub fn permission_reason_for_grant<'a>(
    run_id: &str,
    requests: &'a [crate::dynamic_run::PermissionRequest],
    grant_id: &str,
) -> Option<&'a str> {
    requests.iter().find_map(|request| {
        request.items.iter().find_map(|item| {
            (permission_item_grant_id(run_id, request, &item.item_id) == grant_id)
                .then_some(item.reason.as_str())
        })
    })
}

pub fn permission_item_grant_id(
    run_id: &str,
    request: &crate::dynamic_run::PermissionRequest,
    item_id: &str,
) -> String {
    format!(
        "grant-{:x}",
        Sha256::digest(
            format!(
                "{}:{}:{}:{}",
                run_id, request.request_id, item_id, request.input_revision
            )
            .as_bytes()
        )
    )
}

/// Personal device proposals bind a grant target independently of the session subject.
pub fn permission_device_id<'a>(
    session: &'a PersistedAgentSession,
    request: &'a PermissionRequest,
) -> &'a str {
    if session.device_id.is_empty()
        && let Some(device_id) = request.selected_device_id()
    {
        return device_id;
    }
    &session.device_id
}

/// How a decision on a grouped request issues grants. A grouped request's
/// grants are issued only by the decision that settles its whole group, and
/// that decision issues them for every approved member at once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupIssuance<'a> {
    /// The request has no group: its own decision issues its grants.
    Lone,
    /// The group is not decided in full (another request is still pending,
    /// or ended without a decision): this decision issues nothing; its grants
    /// are built only to validate the decision.
    Deferred,
    /// This decision settles the group: issue the grants of these members
    /// (approved or partially approved, the deciding request included).
    Settles(Vec<&'a crate::dynamic_run::PermissionRequest>),
}

/// How the decision just applied to `request_id` issues grants. `session`
/// already carries that decision.
pub fn group_issuance<'a>(
    session: &'a PersistedAgentSession,
    request_id: &str,
) -> GroupIssuance<'a> {
    let Some(group) = session
        .permission_requests
        .iter()
        .find(|request| request.request_id == request_id)
        .and_then(|request| request.group.as_ref())
    else {
        return GroupIssuance::Lone;
    };
    // A group issues only once every request is decided; a group that also
    // ended by withdrawal, revalidation or replacement issues nothing.
    if !session.permission_group_issued(&group.group_id) {
        return GroupIssuance::Deferred;
    }
    GroupIssuance::Settles(
        session
            .permission_requests
            .iter()
            .filter(|request| {
                request
                    .group
                    .as_ref()
                    .is_some_and(|member| member.group_id == group.group_id)
                    && matches!(
                        request.state,
                        crate::dynamic_run::PermissionRequestState::Approved
                            | crate::dynamic_run::PermissionRequestState::PartiallyApproved
                    )
            })
            .collect(),
    )
}

/// Renewal is a new owner decision, never restoration of previous authority.
pub fn permission_request_can_renew(
    session: &PersistedAgentSession,
    request: &crate::dynamic_run::PermissionRequest,
    grants: &[desk_agent_protocol::capability_grant::CapabilityGrant],
    _now: u64,
) -> bool {
    // A settled group whose approval issued no grant (a member's issuance
    // failed at settlement) is asked for again, never answered as approved.
    if request
        .group
        .as_ref()
        .is_some_and(|group| session.permission_group_settled(&group.group_id))
        && matches!(
            request.state,
            crate::dynamic_run::PermissionRequestState::Approved
                | crate::dynamic_run::PermissionRequestState::PartiallyApproved
        )
        && request.input_revision == session.input_revision
        && crate::agent_policy::permits_permission_request(session, request)
        && session
            .permission_decisions
            .iter()
            .filter(|decision| decision.request_id == request.request_id)
            .flat_map(|decision| decision.items.iter())
            .filter(|item| item.approved)
            .any(|item| {
                let id = permission_item_grant_id(&session.conversation_id, request, &item.item_id);
                !grants.iter().any(|grant| grant.grant_id == id)
            })
    {
        return true;
    }
    request.state == crate::dynamic_run::PermissionRequestState::Approved
        && request.input_revision == session.input_revision
        && crate::agent_policy::permits_permission_request(session, request)
        && !request.items.is_empty()
        && request.items.iter().all(|item| {
            let id = permission_item_grant_id(&session.conversation_id, request, &item.item_id);
            grants.iter().any(|grant| {
                grant.grant_id == id
                    && grant.run_id == session.conversation_id
                    && grant.actor_id == session.actor_id
                    && grant.target_device_id == permission_device_id(session, request)

                    && grant.revoked_at_unix_ms.is_none()
                    && (grant.remaining_uses == 0
                        // Included observation can outlive a consumed one-shot action.
                        // A renewed action still requires a new owner decision.
                        || (item.item_id == format!("included-{}", item.tool_name)
                            && matches!(item.tool_name.as_str(), crate::tool_names::DESKTOP_INSPECT_SESSION | crate::tool_names::DESKTOP_INSPECT_UI)
                            && request.items.iter().any(|item| matches!(item.tool_name.as_str(), "desktop_run_ui_actions" | "desktop_send_raw_input" | "desktop_send_background_input"))))
            })
        })
}
