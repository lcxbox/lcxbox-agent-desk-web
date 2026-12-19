//! Pure CapabilityGrant matcher.
//!
//! Matching has no reserve or dispatch capability. The SQLite/Manager stores use
//! this decision inside their own transaction before consuming a grant use.

use desk_agent_protocol::{
    capability_grant::{
        AiApprovalGrantProvenance, CapabilityGrant, CapabilityGrantIssuer,
        CapabilityGrantUsePolicy, CapabilityRiskTier, DirectoryScopeGrantProvenance,
        NoReviewGrantProvenance, TaskGrantProvenance,
    },
    capability_provider::{AuthorizationResourceKind, CapabilityEffect, ProductSurface},
    data_lineage::DestinationIdentity,
};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalGrantScope {
    pub resources: Vec<String>,
    pub operations: Vec<String>,
}

/// Resolve scopes that are completely determined by the compiled descriptor.
/// Model-supplied prose is never authority. Resource kinds that require a
/// selected object/root/account must be resolved by their server-side adapter
/// and intentionally return `None` here.
pub fn canonical_compiled_scope(
    authorization_resources: &[AuthorizationResourceKind],
    effect: CapabilityEffect,
) -> Option<CanonicalGrantScope> {
    if authorization_resources == [AuthorizationResourceKind::TargetDevice]
        && matches!(
            effect,
            CapabilityEffect::ReadDevice | CapabilityEffect::CaptureScreen
        )
    {
        return Some(CanonicalGrantScope {
            resources: vec!["target:current_device".into()],
            operations: vec!["observe".into()],
        });
    }
    if authorization_resources == [AuthorizationResourceKind::FreshObjectReference] {
        return Some(CanonicalGrantScope {
            // This placeholder is safe for display/planning only. Grant issuance
            // and dispatch replace it with hashes of the exact server-held refs.
            resources: vec!["selected:server_resolved".into()],
            operations: vec![
                match effect {
                    CapabilityEffect::WriteArtifact => "create_new_artifact",
                    CapabilityEffect::ReadFile => "inspect_selected_object",
                    _ => "use_selected_object",
                }
                .into(),
            ],
        });
    }
    if authorization_resources == [AuthorizationResourceKind::ExternalWebHost]
        && effect == CapabilityEffect::ReadExternal
    {
        return Some(CanonicalGrantScope {
            // The server replaces this placeholder with the normalized host
            // derived from a validated public HTTP/HTTPS URL.
            resources: vec!["external_web_host:validated_url_required".into()],
            operations: vec!["fetch_public_web".into()],
        });
    }
    if authorization_resources == [AuthorizationResourceKind::ExternalQuery]
        && effect == CapabilityEffect::ExportData
    {
        return Some(CanonicalGrantScope {
            resources: vec!["external_query:exact_input_required".into()],
            operations: vec![crate::web_research::WEB_SEARCH_TOOL_NAME.into()],
        });
    }
    if authorization_resources == [AuthorizationResourceKind::ExactCommand]
        && effect == CapabilityEffect::ExecuteCommand
    {
        return Some(CanonicalGrantScope {
            resources: vec!["command:exact_input_required".into()],
            operations: vec![crate::exec_tools::EXEC_TOOL_NAME.into()],
        });
    }
    if authorization_resources == [AuthorizationResourceKind::ExactApplication]
        && effect == CapabilityEffect::LaunchApplication
    {
        return Some(CanonicalGrantScope {
            resources: vec!["application:exact_input_required".into()],
            operations: vec!["launch_application".into()],
        });
    }
    None
}

/// Stable authority label for an exact query sent to a server-owned Web
/// Search connector. The raw query remains in the bounded pending request and
/// never becomes a grant/audit resource label.
pub fn exact_external_query_resource_scope(canonical_input_digest_sha256: &str) -> Vec<String> {
    vec![format!(
        "external_query_input:sha256:{canonical_input_digest_sha256}"
    )]
}

/// Stable authority label for one server-classified command. The raw command
/// and argv remain in the sealed execution record, not in grant/audit labels.
pub fn exact_command_resource_scope(canonical_input_digest_sha256: &str) -> Vec<String> {
    vec![format!(
        "command_input:sha256:{canonical_input_digest_sha256}"
    )]
}

/// Stable, non-reversible authority labels for edge-issued object references.
/// Raw tokens never enter a grant, permission UI, model prompt, or audit row.
pub fn fresh_object_resource_scope(
    object_refs: &[desk_agent_protocol::computer_use::ObjectRef],
) -> Vec<String> {
    let mut scope = object_refs
        .iter()
        .filter_map(|object_ref| {
            if object_ref.object_kind
                == desk_agent_protocol::computer_use::ObjectKind::BrowserSurface
            {
                #[derive(serde::Serialize)]
                struct BrowserSurfaceAuthority<'a> {
                    schema: &'static str,
                    token: &'a str,
                    snapshot_id: &'a str,
                    object_kind: &'a desk_agent_protocol::computer_use::ObjectKind,
                }

                serde_json::to_vec(&BrowserSurfaceAuthority {
                    schema: "browser-surface-authority/v1",
                    token: &object_ref.token,
                    snapshot_id: &object_ref.snapshot_id,
                    object_kind: &object_ref.object_kind,
                })
                .ok()
            } else {
                serde_json::to_vec(object_ref).ok()
            }
        })
        .map(|encoded| format!("selected:sha256:{:x}", Sha256::digest(encoded)))
        .collect::<Vec<_>>();
    scope.sort();
    scope.dedup();
    scope
}

#[derive(Debug, Clone)]
pub struct CapabilityGrantCall<'a> {
    pub actor_id: &'a str,
    pub run_id: &'a str,
    pub input_revision: u64,
    pub surface: ProductSurface,
    pub target_device_id: &'a str,
    pub target_session_id: Option<&'a str>,
    pub provider_id: &'a str,
    pub capability_id: &'a str,
    pub tool_name: &'a str,
    pub tool_schema_version: u16,
    pub effect: CapabilityEffect,
    pub risk_tier: CapabilityRiskTier,
    pub resource_scope: &'a [String],
    pub operation_scope: &'a [String],
    pub export_destinations: &'a [DestinationIdentity],
    pub envelope_ids: &'a [String],
    pub canonical_input_digest_sha256: &'a str,
    pub byte_count: u64,
    pub item_count: u32,
    pub policy_revision: i64,
    pub readiness_revision: u64,
    pub now_unix_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantMismatch {
    InvalidGrant,
    TaskAuthorization,
    ApprovalDelegation,
    NoReviewAuthorization,
    /// An approval-exemption grant used outside its own call's exact match,
    /// or another grant presented as one.
    ApprovalExemption,
    /// A directory-scope grant used without current live directory verification,
    /// or another grant presented as one.
    DirectoryScope,
    Revoked,
    NotYetValid,
    Exhausted,
    Subject,
    InputRevision,
    Surface,
    Target,
    ProviderTool,
    Schema,
    EffectOrRisk,
    ResourceScope,
    OperationScope,
    Destination,
    DataEnvelope,
    CanonicalInput,
    Limits,
    PolicyRevision,
    ReadinessRevision,
}

pub fn match_capability_grant(
    grant: &CapabilityGrant,
    call: &CapabilityGrantCall<'_>,
) -> Result<(), GrantMismatch> {
    match_capability_grant_inner(grant, call, true, None, None, None, false, None)
}

/// An active exact grant exists for this tool, but with different arguments.
pub const APPROVED_INPUT_MISMATCH_MESSAGE: &str = "approved_input_mismatch: an active approval covers this tool with different arguments; no operation was performed. To use it, repeat that approved call's arguments exactly; otherwise calling again with these arguments requests a new approval where approval at call time is available.";

/// Whether an active exact grant would admit this call if only its approved
/// input matched. Used to explain a miss without exposing that input.
pub fn differs_only_in_input(grants: &[CapabilityGrant], call: &CapabilityGrantCall<'_>) -> bool {
    grants.iter().any(|grant| {
        let Some(approved) = grant.canonical_input_digest_sha256.as_deref() else {
            return false;
        };
        if approved == call.canonical_input_digest_sha256 {
            return false;
        }
        let mut approved_call = call.clone();
        approved_call.canonical_input_digest_sha256 = approved;
        is_capability_grant_candidate(grant, &approved_call)
    })
}

/// Explain a rejected selection without granting authority or exposing inputs.
pub fn unavailable_grant_message(
    grants: &[CapabilityGrant],
    call: &CapabilityGrantCall<'_>,
) -> &'static str {
    if differs_only_in_input(grants, call) {
        APPROVED_INPUT_MISMATCH_MESSAGE
    } else {
        "authorization_unavailable: no active capability grant matches this call's scope, limits and current authority. A denied request is an explicit decision, not an approval propagation failure; do not repeat the same rejected action or widen its target. A materially narrower action requires a new, independently reviewed request."
    }
}

/// A host's choice among stored grants for one exact call.
pub enum GrantSelection<'a> {
    Selected(&'a CapabilityGrant),
    /// No grant matches and the session approves at call time: nothing is
    /// reserved, and the loop turns the call into a permission proposal.
    Required {
        input_mismatch: bool,
    },
    /// No grant matches and the session cannot propose one.
    Unavailable,
}

/// What a host does once it has established that no grant admits a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoGrant {
    /// Propose the call for approval; nothing was reserved or dispatched.
    Required { input_mismatch: bool },
    /// Fail the call with the host's own unavailable message.
    Unavailable,
}

/// The single rule for a call without a matching grant: sessions that approve
/// at call time propose it, published tasks and other sources fail it. Hosts
/// keep their own replay, task and policy branches before this point.
pub fn on_no_grant(origin: crate::session::TriggerOrigin, input_mismatch: bool) -> NoGrant {
    if origin.uses_call_time_approval() {
        NoGrant::Required { input_mismatch }
    } else {
        NoGrant::Unavailable
    }
}

/// Select the first stored grant that admits this exact call. This is the same
/// candidate filter the reservation path relies on; it grants nothing itself.
pub fn select_grant<'a>(
    grants: &'a [CapabilityGrant],
    call: &CapabilityGrantCall<'_>,
    origin: crate::session::TriggerOrigin,
) -> GrantSelection<'a> {
    match grants
        .iter()
        .find(|grant| is_capability_grant_candidate(grant, call))
    {
        Some(grant) => GrantSelection::Selected(grant),
        None => match on_no_grant(origin, differs_only_in_input(grants, call)) {
            NoGrant::Required { input_mismatch } => GrantSelection::Required { input_mismatch },
            NoGrant::Unavailable => GrantSelection::Unavailable,
        },
    }
}

/// Whether calls of this tool with an equal canonical input share one grant
/// use. Hosts look up earlier reservations only for these tools.
pub fn shares_use_per_input(tool_name: &str) -> bool {
    tool_name == crate::tool_names::READ_TEXT_FILE
}

/// Whether reserving a call takes one of the grant's uses. A text read binds
/// its file source, not its window, so paging and searching one source version
/// under one grant count once: a host passes the canonical input digests of
/// this grant's earlier unreleased reservations and skips both the decrement
/// and the exhaustion check when this returns false. Releasing a reservation
/// restores a use only when this holds against the grant's other unreleased
/// reservations, so a source keeps costing one use while any of its
/// reservations remains.
pub fn reservation_consumes_use<'a>(
    grant: &CapabilityGrant,
    canonical_input_digest_sha256: &str,
    mut reserved_digests: impl Iterator<Item = &'a str>,
) -> bool {
    grant.use_policy.consumes_uses()
        && !(shares_use_per_input(&grant.tool_name)
            && reserved_digests.any(|digest| digest == canonical_input_digest_sha256))
}

/// Filter a stored candidate before the runtime opens its admission transaction.
/// This checks scope only: a task or AI review provenance copied from the grant
/// is not current authority here.
/// Every selected candidate still requires current parent/session validation at
/// reservation, intent and send claim; this result must never permit device I/O.
pub fn is_capability_grant_candidate(
    grant: &CapabilityGrant,
    call: &CapabilityGrantCall<'_>,
) -> bool {
    is_capability_grant_candidate_for_use(grant, call, true)
}

/// [`is_capability_grant_candidate`] for a call whose reservation may take no
/// use ([`reservation_consumes_use`] returned false): such a call repeats an
/// earlier use of the grant, so an exhausted grant still admits it.
pub fn is_capability_grant_candidate_for_use(
    grant: &CapabilityGrant,
    call: &CapabilityGrantCall<'_>,
    consumes_use: bool,
) -> bool {
    let (task, approval, no_review) = match &grant.issued_by {
        CapabilityGrantIssuer::ScheduledRun { task, .. } => (Some(task), None, None),
        CapabilityGrantIssuer::AiApproval(parent) => (None, Some(parent), None),
        CapabilityGrantIssuer::OwnerNoReview(parent) => (None, None, Some(parent)),
        CapabilityGrantIssuer::PolicyAuto | CapabilityGrantIssuer::UserDecision => {
            (None, None, None)
        }
        // Usable only by the call it was issued for, through its own id.
        CapabilityGrantIssuer::ApprovalExemption(_)
        | CapabilityGrantIssuer::DirectoryScope(_)
        | CapabilityGrantIssuer::ScheduledRunException(_) => {
            return false;
        }
    };
    match_capability_grant_inner(
        grant,
        call,
        consumes_use,
        task,
        approval,
        no_review,
        false,
        None,
    )
    .is_ok()
}

/// Revalidate a call that already owns a durable reservation. The reservation
/// consumed the available use during Prepare, so zero unreserved uses is not an
/// error here; every other current policy/readiness/scope check is identical.
pub fn match_reserved_capability_grant(
    grant: &CapabilityGrant,
    call: &CapabilityGrantCall<'_>,
) -> Result<(), GrantMismatch> {
    match_capability_grant_inner(grant, call, false, None, None, None, false, None)
}

/// The expected binding must come from current authoritative task/authorization rows
/// under the caller's transaction fence, never from the grant or a wire request.
/// This is equality/scope matching only, not policy approval or budget reservation.
pub fn match_task_capability_grant(
    grant: &CapabilityGrant,
    call: &CapabilityGrantCall<'_>,
    current: &TaskGrantProvenance,
) -> Result<(), GrantMismatch> {
    match_capability_grant_inner(grant, call, true, Some(current), None, None, false, None)
}

pub fn match_reserved_task_capability_grant(
    grant: &CapabilityGrant,
    call: &CapabilityGrantCall<'_>,
    current: &TaskGrantProvenance,
) -> Result<(), GrantMismatch> {
    match_capability_grant_inner(grant, call, false, Some(current), None, None, false, None)
}

/// The caller must derive this binding from the current delegation and review
/// rows under its transaction fence. A grant's own provenance is insufficient.
pub fn match_ai_capability_grant(
    grant: &CapabilityGrant,
    call: &CapabilityGrantCall<'_>,
    current: &AiApprovalGrantProvenance,
) -> Result<(), GrantMismatch> {
    match_capability_grant_inner(grant, call, true, None, Some(current), None, false, None)
}

pub fn match_reserved_ai_capability_grant(
    grant: &CapabilityGrant,
    call: &CapabilityGrantCall<'_>,
    current: &AiApprovalGrantProvenance,
) -> Result<(), GrantMismatch> {
    match_capability_grant_inner(grant, call, false, None, Some(current), None, false, None)
}

/// Match the approval-exemption grant the dispatch transaction issued for this
/// exact call. The caller selects the grant by the call's deterministic id; a
/// generic candidate scan never offers it.
pub fn match_exemption_command_grant(
    grant: &CapabilityGrant,
    call: &CapabilityGrantCall<'_>,
    reserved: bool,
) -> Result<(), GrantMismatch> {
    match_capability_grant_inner(grant, call, !reserved, None, None, None, true, None)
}

pub fn match_no_review_command_grant(
    grant: &CapabilityGrant,
    call: &CapabilityGrantCall<'_>,
    current: &NoReviewGrantProvenance,
    reserved: bool,
) -> Result<(), GrantMismatch> {
    match_capability_grant_inner(
        grant,
        call,
        !reserved,
        None,
        None,
        Some(current),
        false,
        None,
    )
}

pub fn match_directory_scope_grant(
    grant: &CapabilityGrant,
    call: &CapabilityGrantCall<'_>,
    current: &DirectoryScopeGrantProvenance,
    reserved: bool,
) -> Result<(), GrantMismatch> {
    match_capability_grant_inner(
        grant,
        call,
        !reserved,
        None,
        None,
        None,
        false,
        Some(current),
    )
}

#[allow(clippy::too_many_arguments)]
fn match_capability_grant_inner(
    grant: &CapabilityGrant,
    call: &CapabilityGrantCall<'_>,
    require_available_use: bool,
    current_task: Option<&TaskGrantProvenance>,
    current_approval: Option<&AiApprovalGrantProvenance>,
    current_no_review: Option<&NoReviewGrantProvenance>,
    exemption: bool,
    current_directory_scope: Option<&DirectoryScopeGrantProvenance>,
) -> Result<(), GrantMismatch> {
    grant.validate().map_err(|_| GrantMismatch::InvalidGrant)?;
    if matches!(grant.issued_by, CapabilityGrantIssuer::ApprovalExemption(_)) != exemption {
        return Err(GrantMismatch::ApprovalExemption);
    }
    if let CapabilityGrantIssuer::DirectoryScope(parent) = &grant.issued_by {
        let Some(current) = current_directory_scope else {
            return Err(GrantMismatch::DirectoryScope);
        };
        if current.directory_request_id != parent.directory_request_id
            || current.consent_source != parent.consent_source
            || current.file_scope_revision < parent.file_scope_revision
            || current_task.is_some()
            || current_approval.is_some()
            || current_no_review.is_some()
        {
            return Err(GrantMismatch::DirectoryScope);
        }
    } else if current_directory_scope.is_some() {
        return Err(GrantMismatch::DirectoryScope);
    }
    if let CapabilityGrantIssuer::OwnerNoReview(parent) = &grant.issued_by {
        if current_no_review != Some(parent) || current_task.is_some() || current_approval.is_some()
        {
            return Err(GrantMismatch::NoReviewAuthorization);
        }
    } else if current_no_review.is_some() {
        return Err(GrantMismatch::NoReviewAuthorization);
    }
    match &grant.issued_by {
        CapabilityGrantIssuer::OwnerNoReview(_) | CapabilityGrantIssuer::DirectoryScope(_) => {}
        CapabilityGrantIssuer::ApprovalExemption(_) => {
            if current_task.is_some() || current_approval.is_some() {
                return Err(GrantMismatch::ApprovalExemption);
            }
        }
        CapabilityGrantIssuer::ScheduledRun { task, .. } => {
            if current_task != Some(task) || current_approval.is_some() {
                return Err(GrantMismatch::TaskAuthorization);
            }
        }
        CapabilityGrantIssuer::ScheduledRunException(exception) => {
            if current_task.is_some() {
                return Err(GrantMismatch::TaskAuthorization);
            }
            match &exception.decided_by {
                desk_agent_protocol::capability_grant::DecidedGrantIssuer::UserDecision => {
                    if current_approval.is_some() {
                        return Err(GrantMismatch::ApprovalDelegation);
                    }
                }
                desk_agent_protocol::capability_grant::DecidedGrantIssuer::AiApproval(parent) => {
                    if current_approval != Some(parent) {
                        return Err(GrantMismatch::ApprovalDelegation);
                    }
                }
            }
            if call.now_unix_ms >= exception.valid_until_unix_ms {
                return Err(GrantMismatch::TaskAuthorization);
            }
        }
        CapabilityGrantIssuer::AiApproval(parent) => {
            if current_approval != Some(parent) || current_task.is_some() {
                return Err(GrantMismatch::ApprovalDelegation);
            }
        }
        CapabilityGrantIssuer::PolicyAuto | CapabilityGrantIssuer::UserDecision => {
            if current_task.is_some() {
                return Err(GrantMismatch::TaskAuthorization);
            }
            if current_approval.is_some() {
                return Err(GrantMismatch::ApprovalDelegation);
            }
        }
    }
    if grant.revoked_at_unix_ms.is_some() {
        return Err(GrantMismatch::Revoked);
    }
    if call.now_unix_ms < grant.issued_at_unix_ms {
        return Err(GrantMismatch::NotYetValid);
    }
    if require_available_use && grant.remaining_uses == 0 {
        return Err(GrantMismatch::Exhausted);
    }
    if grant.actor_id != call.actor_id || grant.run_id != call.run_id {
        return Err(GrantMismatch::Subject);
    }
    if grant.surface != call.surface {
        return Err(GrantMismatch::Surface);
    }
    if grant.target_device_id != call.target_device_id
        || grant.target_session_id.as_deref() != call.target_session_id
    {
        return Err(GrantMismatch::Target);
    }
    if grant.provider_id != call.provider_id
        || grant.capability_id != call.capability_id
        || grant.tool_name != call.tool_name
    {
        return Err(GrantMismatch::ProviderTool);
    }
    if grant.tool_schema_version != call.tool_schema_version {
        return Err(GrantMismatch::Schema);
    }
    if grant.effect != call.effect || grant.risk_tier != call.risk_tier {
        return Err(GrantMismatch::EffectOrRisk);
    }
    if !is_subset(call.resource_scope, &grant.resource_scope) {
        return Err(GrantMismatch::ResourceScope);
    }
    if call.operation_scope == [crate::permission_tools::UI_WAIT_OPERATION]
        && grant.use_policy != CapabilityGrantUsePolicy::OneShotExact
    {
        return Err(GrantMismatch::OperationScope);
    }
    if !is_subset(call.operation_scope, &grant.operation_scope) {
        return Err(GrantMismatch::OperationScope);
    }
    if !is_subset(call.export_destinations, &grant.export_destinations) {
        return Err(GrantMismatch::Destination);
    }
    if !is_subset(call.envelope_ids, &grant.allowed_envelope_ids) {
        return Err(GrantMismatch::DataEnvelope);
    }
    if grant
        .canonical_input_digest_sha256
        .as_deref()
        .is_some_and(|digest| digest != call.canonical_input_digest_sha256)
        || matches!(grant.use_policy, CapabilityGrantUsePolicy::OneShotExact)
            && grant.canonical_input_digest_sha256.as_deref()
                != Some(call.canonical_input_digest_sha256)
    {
        return Err(GrantMismatch::CanonicalInput);
    }
    if call.byte_count > grant.limits.max_bytes_per_call
        || call.item_count > grant.limits.max_items_per_call
    {
        return Err(GrantMismatch::Limits);
    }
    if grant.policy_revision != call.policy_revision {
        return Err(GrantMismatch::PolicyRevision);
    }
    if grant.readiness_revision != call.readiness_revision {
        return Err(GrantMismatch::ReadinessRevision);
    }
    Ok(())
}

fn is_subset<T: PartialEq>(values: &[T], allowed: &[T]) -> bool {
    values.iter().all(|value| allowed.contains(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::capability_grant::{
        CAPABILITY_GRANT_SCHEMA_VERSION, CapabilityGrantIssuer, CapabilityGrantLimits,
    };

    fn digest(byte: char) -> String {
        std::iter::repeat_n(byte, 64).collect()
    }

    #[test]
    fn paging_one_text_read_source_counts_one_use() {
        let mut read = grant();
        read.tool_name = crate::tool_names::READ_TEXT_FILE.into();
        read.use_policy = CapabilityGrantUsePolicy::Reusable;
        let source = digest('b');
        assert!(reservation_consumes_use(&read, &source, std::iter::empty()));
        assert!(!reservation_consumes_use(
            &read,
            &source,
            [digest('c').as_str(), source.as_str()].into_iter()
        ));
        assert!(reservation_consumes_use(
            &read,
            &source,
            [digest('c').as_str()].into_iter()
        ));
        // Other tools keep one use per reservation.
        let other = grant();
        assert!(reservation_consumes_use(
            &other,
            &digest('a'),
            [digest('a').as_str()].into_iter()
        ));
    }

    #[test]
    fn exhausted_grant_admits_only_a_call_that_takes_no_use() {
        let resources = vec!["root:selected".into()];
        let operations = vec!["create_new".into()];
        let envelopes = vec!["envelope-1".into()];
        let canonical = digest('a');
        let current = call(&resources, &operations, &envelopes, &canonical);
        let mut spent = grant();
        spent.remaining_uses = 0;
        assert!(!is_capability_grant_candidate(&spent, &current));
        assert!(!is_capability_grant_candidate_for_use(
            &spent, &current, true
        ));
        assert!(is_capability_grant_candidate_for_use(
            &spent, &current, false
        ));
        // Every other check still applies to a repeated use.
        spent.revoked_at_unix_ms = Some(120);
        spent.revoked_reason = Some("owner revoked".into());
        assert!(!is_capability_grant_candidate_for_use(
            &spent, &current, false
        ));
    }

    #[test]
    fn an_exemption_grant_matches_only_through_its_own_call() {
        let resources = vec!["root:selected".into()];
        let operations = vec!["create_new".into()];
        let envelopes = vec!["envelope-1".into()];
        let canonical = digest('a');
        let current = call(&resources, &operations, &envelopes, &canonical);
        let command = |mut grant: CapabilityGrant| {
            grant.tool_name = "exec_command".into();
            grant.effect = CapabilityEffect::ExecuteCommand;
            grant
        };
        let mut current = current;
        current.tool_name = "exec_command";
        current.effect = CapabilityEffect::ExecuteCommand;
        let mut exempt = command(grant());
        exempt.issued_by = CapabilityGrantIssuer::ApprovalExemption(
            desk_agent_protocol::exec::ApprovalExemption::CommandTemplate,
        );
        // A generic scan never offers it, even to an identical call.
        assert!(!is_capability_grant_candidate(&exempt, &current));
        assert!(!is_capability_grant_candidate_for_use(
            &exempt, &current, false
        ));
        assert!(matches!(
            select_grant(
                std::slice::from_ref(&exempt),
                &current,
                crate::session::TriggerOrigin::User
            ),
            GrantSelection::Required { .. }
        ));
        assert_eq!(
            match_capability_grant(&exempt, &current),
            Err(GrantMismatch::ApprovalExemption)
        );
        assert_eq!(
            match_reserved_capability_grant(&exempt, &current),
            Err(GrantMismatch::ApprovalExemption)
        );
        // Its own call matches it exactly, reserved or not.
        assert_eq!(
            match_exemption_command_grant(&exempt, &current, false),
            Ok(())
        );
        assert_eq!(
            match_exemption_command_grant(&exempt, &current, true),
            Ok(())
        );
        let other = digest('b');
        let mut different = current.clone();
        different.canonical_input_digest_sha256 = &other;
        assert_eq!(
            match_exemption_command_grant(&exempt, &different, false),
            Err(GrantMismatch::CanonicalInput)
        );
        // An approval-backed grant is never matched as an exemption.
        assert_eq!(
            match_exemption_command_grant(&command(grant()), &current, false),
            Err(GrantMismatch::ApprovalExemption)
        );
    }

    fn grant() -> CapabilityGrant {
        CapabilityGrant {
            schema_version: CAPABILITY_GRANT_SCHEMA_VERSION,
            grant_id: "grant-1".into(),
            actor_id: "actor-1".into(),
            run_id: "run-1".into(),
            input_revision: 3,
            surface: ProductSurface::OssPersonalOwner,
            target_device_id: "device-1".into(),
            target_session_id: Some("session-1".into()),
            provider_id: "file.workspace".into(),
            capability_id: "file.artifact.create".into(),
            tool_name: "create_artifact".into(),
            tool_schema_version: 1,
            effect: CapabilityEffect::WriteArtifact,
            risk_tier: CapabilityRiskTier::R3,
            resource_scope: vec!["root:selected".into()],
            operation_scope: vec!["create_new".into()],
            export_destinations: Vec::new(),
            allowed_envelope_ids: vec!["envelope-1".into()],
            use_policy: CapabilityGrantUsePolicy::OneShotExact,
            canonical_input_digest_sha256: Some(digest('a')),
            issued_by: CapabilityGrantIssuer::UserDecision,
            issued_at_unix_ms: 100,
            remaining_uses: 1,
            limits: CapabilityGrantLimits {
                max_bytes_per_call: 1024,
                max_items_per_call: 1,
                max_calls: 1,
            },
            policy_revision: 7,
            readiness_revision: 9,
            revoked_at_unix_ms: None,
            revoked_reason: None,
        }
    }

    #[test]
    fn compiled_target_device_reads_have_one_server_owned_scope() {
        let scope = canonical_compiled_scope(
            &[AuthorizationResourceKind::TargetDevice],
            CapabilityEffect::ReadDevice,
        )
        .unwrap();
        assert_eq!(scope.resources, vec!["target:current_device"]);
        assert_eq!(scope.operations, vec!["observe"]);
        let selected = canonical_compiled_scope(
            &[AuthorizationResourceKind::FreshObjectReference],
            CapabilityEffect::ReadFile,
        )
        .unwrap();
        assert_eq!(selected.resources, vec!["selected:server_resolved"]);
        assert_eq!(selected.operations, vec!["inspect_selected_object"]);
        assert!(
            canonical_compiled_scope(
                &[AuthorizationResourceKind::TargetDevice],
                CapabilityEffect::MutateApplication,
            )
            .is_none()
        );
        let command = canonical_compiled_scope(
            &[AuthorizationResourceKind::ExactCommand],
            CapabilityEffect::ExecuteCommand,
        )
        .unwrap();
        assert_eq!(command.resources, vec!["command:exact_input_required"]);
        assert_eq!(command.operations, vec!["exec_command"]);
        assert_eq!(
            exact_command_resource_scope(&digest('a')),
            vec![format!("command_input:sha256:{}", digest('a'))]
        );
    }

    #[test]
    fn browser_surface_authority_ignores_only_the_renewable_lease() {
        use desk_agent_protocol::computer_use::{ObjectKind, ObjectRef};

        let first = ObjectRef {
            token: "browser-token".into(),
            snapshot_id: "browser-connection-7".into(),
            object_kind: ObjectKind::BrowserSurface,
            expires_at: "2026-09-02T14:00:00Z".into(),
        };
        let mut renewed = first.clone();
        renewed.expires_at = "2026-09-02T14:30:00Z".into();
        assert_eq!(
            fresh_object_resource_scope(std::slice::from_ref(&first)),
            fresh_object_resource_scope(std::slice::from_ref(&renewed))
        );

        renewed.snapshot_id = "browser-connection-8".into();
        assert_ne!(
            fresh_object_resource_scope(std::slice::from_ref(&first)),
            fresh_object_resource_scope(std::slice::from_ref(&renewed))
        );
        renewed = first.clone();
        renewed.token = "replacement-browser-token".into();
        assert_ne!(
            fresh_object_resource_scope(std::slice::from_ref(&first)),
            fresh_object_resource_scope(std::slice::from_ref(&renewed))
        );

        let mut file = first;
        file.object_kind = ObjectKind::File;
        let mut extended_file = file.clone();
        extended_file.expires_at = "2026-09-02T14:30:00Z".into();
        assert_ne!(
            fresh_object_resource_scope(std::slice::from_ref(&file)),
            fresh_object_resource_scope(std::slice::from_ref(&extended_file))
        );
    }

    fn call<'a>(
        resources: &'a [String],
        operations: &'a [String],
        envelopes: &'a [String],
        canonical: &'a str,
    ) -> CapabilityGrantCall<'a> {
        CapabilityGrantCall {
            actor_id: "actor-1",
            run_id: "run-1",
            input_revision: 3,
            surface: ProductSurface::OssPersonalOwner,
            target_device_id: "device-1",
            target_session_id: Some("session-1"),
            provider_id: "file.workspace",
            capability_id: "file.artifact.create",
            tool_name: "create_artifact",
            tool_schema_version: 1,
            effect: CapabilityEffect::WriteArtifact,
            risk_tier: CapabilityRiskTier::R3,
            resource_scope: resources,
            operation_scope: operations,
            export_destinations: &[],
            envelope_ids: envelopes,
            canonical_input_digest_sha256: canonical,
            byte_count: 512,
            item_count: 1,
            policy_revision: 7,
            readiness_revision: 9,
            now_unix_ms: 150,
        }
    }

    #[test]
    fn input_mismatch_guidance_requires_otherwise_live_authority() {
        let resources = vec!["root:selected".into()];
        let operations = vec!["create_new".into()];
        let envelopes = vec!["envelope-1".into()];
        let canonical = digest('c');
        let current = call(&resources, &operations, &envelopes, &canonical);
        let mut approved = grant();
        assert!(
            unavailable_grant_message(std::slice::from_ref(&approved), &current)
                .starts_with("approved_input_mismatch:")
        );
        assert_eq!(
            match_capability_grant(&approved, &current),
            Err(GrantMismatch::CanonicalInput)
        );
        approved.remaining_uses = 0;
        assert!(
            unavailable_grant_message(&[approved], &current)
                .starts_with("authorization_unavailable:")
        );
        let mut revoked = grant();
        revoked.revoked_at_unix_ms = Some(current.now_unix_ms);
        revoked.revoked_reason = Some("owner".into());
        assert!(
            unavailable_grant_message(&[revoked], &current)
                .starts_with("authorization_unavailable:")
        );
        let mut other = grant();
        other.resource_scope = vec!["root:other".into()];
        assert!(
            unavailable_grant_message(&[other], &current).starts_with("authorization_unavailable:")
        );
    }

    #[test]
    fn exact_grant_matches_only_the_frozen_subject_scope_data_and_input() {
        let resources = vec!["root:selected".into()];
        let operations = vec!["create_new".into()];
        let envelopes = vec!["envelope-1".into()];
        assert_eq!(
            match_capability_grant(
                &grant(),
                &call(&resources, &operations, &envelopes, &digest('a')),
            ),
            Ok(())
        );
    }

    #[test]
    fn grant_survives_new_input_in_same_conversation() {
        let resources = vec!["root:selected".into()];
        let operations = vec!["create_new".into()];
        let envelopes = vec!["envelope-1".into()];
        let canonical = digest('a');
        let mut current = call(&resources, &operations, &envelopes, &canonical);
        current.input_revision = 4;
        assert_eq!(match_capability_grant(&grant(), &current), Ok(()));
    }

    #[test]
    fn exact_grant_rejects_one_byte_input_change_and_scope_widening() {
        let resources = vec!["root:selected".into()];
        let operations = vec!["create_new".into()];
        let envelopes = vec!["envelope-1".into()];
        assert_eq!(
            match_capability_grant(
                &grant(),
                &call(&resources, &operations, &envelopes, &digest('c')),
            ),
            Err(GrantMismatch::CanonicalInput)
        );
        let widened = vec!["root:other".into()];
        assert_eq!(
            match_capability_grant(
                &grant(),
                &call(&widened, &operations, &envelopes, &digest('a')),
            ),
            Err(GrantMismatch::ResourceScope)
        );
    }

    #[test]
    fn current_policy_readiness_and_revocation_fail_closed() {
        let resources = vec!["root:selected".into()];
        let operations = vec!["create_new".into()];
        let envelopes = vec!["envelope-1".into()];
        let canonical = digest('a');
        let mut current = call(&resources, &operations, &envelopes, &canonical);
        current.policy_revision = 8;
        assert_eq!(
            match_capability_grant(&grant(), &current),
            Err(GrantMismatch::PolicyRevision)
        );
        current.policy_revision = 7;
        current.readiness_revision = 10;
        assert_eq!(
            match_capability_grant(&grant(), &current),
            Err(GrantMismatch::ReadinessRevision)
        );
        current.readiness_revision = 9;
        let mut revoked = grant();
        revoked.revoked_at_unix_ms = Some(160);
        revoked.revoked_reason = Some("owner revoked".into());
        assert_eq!(
            match_capability_grant(&revoked, &current),
            Err(GrantMismatch::Revoked)
        );
    }
    fn task_parent() -> TaskGrantProvenance {
        TaskGrantProvenance {
            schedule_id: "schedule-1".into(),
            scheduled_run_id: "scheduled-run-1".into(),
            task_revision: 1,
            policy_revision: 3,
            recovery_epoch: 4,
        }
    }

    #[test]
    fn task_grants_require_current_parent_and_keep_all_exact_call_checks() {
        use desk_agent_protocol::capability_grant::CAPABILITY_GRANT_SCHEMA_VERSION;
        let resources = vec!["root:selected".into()];
        let operations = vec!["create_new".into()];
        let envelopes = vec!["envelope-1".into()];
        let canonical = digest('a');
        let current_call = call(&resources, &operations, &envelopes, &canonical);
        let parent = task_parent();
        let mut granted = grant();
        granted.schema_version = CAPABILITY_GRANT_SCHEMA_VERSION;
        granted.issued_by = CapabilityGrantIssuer::ScheduledRun {
            task: parent.clone(),
            exception: None,
        };
        assert_eq!(
            match_capability_grant(&granted, &current_call),
            Err(GrantMismatch::TaskAuthorization)
        );
        assert_eq!(
            match_reserved_capability_grant(&granted, &current_call),
            Err(GrantMismatch::TaskAuthorization)
        );
        assert_eq!(
            match_task_capability_grant(&granted, &current_call, &parent),
            Ok(())
        );
        let mut stale = parent.clone();
        stale.policy_revision += 1;
        assert_eq!(
            match_task_capability_grant(&granted, &current_call, &stale),
            Err(GrantMismatch::TaskAuthorization)
        );
        stale = parent.clone();
        stale.recovery_epoch += 1;
        assert_eq!(
            match_task_capability_grant(&granted, &current_call, &stale),
            Err(GrantMismatch::TaskAuthorization)
        );
        stale = parent.clone();
        stale.task_revision += 1;
        assert_eq!(
            match_task_capability_grant(&granted, &current_call, &stale),
            Err(GrantMismatch::TaskAuthorization)
        );
        stale = parent.clone();
        stale.scheduled_run_id = "other-run".into();
        assert_eq!(
            match_task_capability_grant(&granted, &current_call, &stale),
            Err(GrantMismatch::TaskAuthorization)
        );
        let mut changed_call = current_call.clone();
        changed_call.canonical_input_digest_sha256 = &canonical[1..];
        assert_eq!(
            match_task_capability_grant(&granted, &changed_call, &parent),
            Err(GrantMismatch::CanonicalInput)
        );
        granted.remaining_uses = 0;
        assert_eq!(
            match_task_capability_grant(&granted, &current_call, &parent),
            Err(GrantMismatch::Exhausted)
        );
        assert_eq!(
            match_reserved_task_capability_grant(&granted, &current_call, &parent),
            Ok(())
        );
        granted.revoked_at_unix_ms = Some(120);
        granted.revoked_reason = Some("revoked".into());
        assert_eq!(
            match_reserved_task_capability_grant(&granted, &current_call, &parent),
            Err(GrantMismatch::Revoked)
        );
        assert_eq!(
            match_task_capability_grant(&grant(), &current_call, &parent),
            Err(GrantMismatch::TaskAuthorization)
        );
    }

    #[test]
    fn ai_grants_require_current_review_binding_before_use() {
        let resources = vec!["root:selected".into()];
        let operations = vec!["create_new".into()];
        let envelopes = vec!["envelope-1".into()];
        let canonical = digest('a');
        let current_call = call(&resources, &operations, &envelopes, &canonical);
        let parent = AiApprovalGrantProvenance {
            delegation_id: "delegation-1".into(),
            delegation_revision: 1,
            model_config_revision: 2,
            candidate_id: "candidate-1".into(),
            decision_event_id: "decision-1".into(),
            goal_id: None,
            goal_revision: None,
        };
        let mut granted = grant();
        granted.issued_by = CapabilityGrantIssuer::AiApproval(parent.clone());
        assert_eq!(
            match_capability_grant(&granted, &current_call),
            Err(GrantMismatch::ApprovalDelegation)
        );
        assert_eq!(
            match_reserved_capability_grant(&granted, &current_call),
            Err(GrantMismatch::ApprovalDelegation)
        );
        assert_eq!(
            match_ai_capability_grant(&granted, &current_call, &parent),
            Ok(())
        );
        let mut changed = parent.clone();
        changed.delegation_revision += 1;
        assert_eq!(
            match_ai_capability_grant(&granted, &current_call, &changed),
            Err(GrantMismatch::ApprovalDelegation)
        );
        granted.remaining_uses = 0;
        assert_eq!(
            match_reserved_ai_capability_grant(&granted, &current_call, &parent),
            Ok(())
        );
    }

    #[test]
    fn all_grant_sources_require_the_current_schema() {
        for issuer in [
            CapabilityGrantIssuer::PolicyAuto,
            CapabilityGrantIssuer::UserDecision,
            CapabilityGrantIssuer::ScheduledRun {
                task: task_parent(),
                exception: None,
            },
            CapabilityGrantIssuer::AiApproval(AiApprovalGrantProvenance {
                delegation_id: "delegation-1".into(),
                delegation_revision: 1,
                model_config_revision: 1,
                candidate_id: "candidate-1".into(),
                decision_event_id: "decision-1".into(),
                goal_id: None,
                goal_revision: None,
            }),
        ] {
            let mut candidate = grant();
            candidate.issued_by = issuer;
            assert!(candidate.validate().is_ok());
            for obsolete in [0, 1, 2, 99] {
                candidate.schema_version = obsolete;
                assert!(candidate.validate().is_err());
            }
        }
    }

    #[test]
    fn only_call_time_approval_sessions_propose_a_call_without_a_grant() {
        use crate::session::TriggerOrigin;
        assert_eq!(
            on_no_grant(TriggerOrigin::User, true),
            NoGrant::Required {
                input_mismatch: true
            }
        );
        assert_eq!(
            on_no_grant(TriggerOrigin::PermissionDecision, false),
            NoGrant::Required {
                input_mismatch: false
            }
        );
        assert_eq!(
            on_no_grant(TriggerOrigin::ScheduledTask, false),
            NoGrant::Unavailable
        );
    }

    #[test]
    fn directory_scope_grant_matches_live_provenance_and_blocks_non_directory_calls() {
        use desk_agent_protocol::capability_grant::DirectoryConsentAuthority;

        let provenance = DirectoryScopeGrantProvenance {
            directory_request_id: "dir-req-1".into(),
            file_scope_revision: 3,
            consent_source: DirectoryConsentAuthority::UserDecision,
        };
        let resources = vec!["root:selected".into()];
        let operations = vec!["read_content".into()];
        let envelopes = vec!["envelope-1".into()];
        let canonical = digest('d');
        let mut current = call(&resources, &operations, &envelopes, &canonical);
        current.target_session_id = None;
        current.tool_name = crate::tool_names::SEARCH_TEXT_FILES;
        current.capability_id = crate::ai_agent::FILE_SEARCH_CAPABILITY_ID;
        current.effect = desk_agent_protocol::capability_provider::CapabilityEffect::ReadFile;
        current.risk_tier = CapabilityRiskTier::R1;

        let mut g = grant();
        g.grant_id = "grant-dir-1".into();
        g.target_session_id = None;
        g.use_policy = CapabilityGrantUsePolicy::Reusable;
        g.tool_name = crate::tool_names::SEARCH_TEXT_FILES.into();
        g.capability_id = crate::ai_agent::FILE_SEARCH_CAPABILITY_ID.into();
        g.effect = desk_agent_protocol::capability_provider::CapabilityEffect::ReadFile;
        g.risk_tier = CapabilityRiskTier::R1;
        g.operation_scope = operations.clone();
        g.canonical_input_digest_sha256 = Some(canonical.clone());
        g.issued_by = CapabilityGrantIssuer::DirectoryScope(provenance.clone());
        g.validate().unwrap();

        assert_eq!(
            match_directory_scope_grant(&g, &current, &provenance, true),
            Ok(())
        );
        assert!(
            !is_capability_grant_candidate_for_use(&g, &current, false),
            "ordinary candidate matching must never accept DirectoryScope grants"
        );
        let monotonic = DirectoryScopeGrantProvenance {
            file_scope_revision: 4,
            ..provenance.clone()
        };
        assert_eq!(
            match_directory_scope_grant(&g, &current, &monotonic, true),
            Ok(())
        );
        let stale = DirectoryScopeGrantProvenance {
            file_scope_revision: 2,
            ..provenance.clone()
        };
        assert_eq!(
            match_directory_scope_grant(&g, &current, &stale, true),
            Err(GrantMismatch::DirectoryScope)
        );
        let wrong_dir = DirectoryScopeGrantProvenance {
            directory_request_id: "dir-req-other".into(),
            ..provenance
        };
        assert_eq!(
            match_directory_scope_grant(&g, &current, &wrong_dir, true),
            Err(GrantMismatch::DirectoryScope)
        );
    }

    #[test]
    fn scheduled_run_matches_run_level_task_across_distinct_exceptions() {
        use desk_agent_protocol::capability_grant::{
            ScheduledRunExceptionBinding, TaskGrantProvenance,
        };
        let task = TaskGrantProvenance {
            schedule_id: "sched-1".into(),
            scheduled_run_id: "run-occ-1".into(),
            task_revision: 2,
            policy_revision: 3,
            recovery_epoch: 4,
        };
        let mut g1 = grant();
        g1.issued_by = CapabilityGrantIssuer::ScheduledRun {
            task: task.clone(),
            exception: Some(ScheduledRunExceptionBinding {
                exception_grant_id: "exc-a".into(),
                valid_until_unix_ms: 9_000,
            }),
        };
        let mut g2 = g1.clone();
        g2.issued_by = CapabilityGrantIssuer::ScheduledRun {
            task: task.clone(),
            exception: Some(ScheduledRunExceptionBinding {
                exception_grant_id: "exc-b".into(),
                valid_until_unix_ms: 12_000,
            }),
        };
        let binding = digest('a');
        let c = call(
            &g1.resource_scope,
            &g1.operation_scope,
            &g1.allowed_envelope_ids,
            &binding,
        );
        assert_eq!(match_task_capability_grant(&g1, &c, &task), Ok(()));
        assert_eq!(match_task_capability_grant(&g2, &c, &task), Ok(()));

        for changed in [
            TaskGrantProvenance {
                task_revision: 3,
                ..task.clone()
            },
            TaskGrantProvenance {
                policy_revision: 4,
                ..task.clone()
            },
            TaskGrantProvenance {
                recovery_epoch: 5,
                ..task
            },
        ] {
            assert!(match_task_capability_grant(&g1, &c, &changed).is_err());
        }
    }
}
