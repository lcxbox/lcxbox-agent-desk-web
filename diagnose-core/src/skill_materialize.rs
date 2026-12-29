//! Pure preflight, approval binding, and dispatch preparation for `materialize_skill_bundle`.

use crate::{
    capability_grant::{CapabilityGrantCall, fresh_object_resource_scope},
    chat::ToolCall,
    dynamic_run::{PermissionRequest, PermissionRequestState},
    provider_preflight::ProviderCallSubject,
    provider_registry::{CapabilityDescriptor, ProviderRegistry},
    session::PersistedAgentSession,
};
use desk_agent_protocol::{
    AgentError, AgentErrorKind, Capability,
    capability_grant::CapabilityRiskTier,
    capability_provider::{AuthorizationResourceKind, ProductSurface},
    computer_use::{
        ComputerActionKind, FilePatchAction, MAX_SKILL_BUNDLE_PREVIEW_PATHS,
        MAX_STAGED_ACTION_PAYLOAD_BYTES, ObjectKind, ObjectRef,
        SkillBundleMaterializeConfirmationDto, validate_relative_path,
    },
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillMaterializeArgs {
    pub skill_ref: String,
    #[serde(default = "default_include_assets")]
    pub include_assets: bool,
    #[serde(default)]
    pub paths: Vec<String>,
}

fn default_include_assets() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillMaterializePreflightInput {
    pub skill_ref: String,
    pub pinned_skill_id: Option<String>,
    pub pinned_version: Option<u64>,
    pub include_assets: bool,
    pub paths: Vec<String>,
    pub directory_display: String,
    pub include_personal: bool,
}

fn invalid_input(message: impl Into<String>) -> AgentError {
    AgentError {
        kind: AgentErrorKind::InvalidInput,
        message: message.into(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

fn denied(message: impl Into<String>) -> AgentError {
    AgentError {
        kind: AgentErrorKind::PermissionDenied,
        message: message.into(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

impl SkillMaterializeArgs {
    /// Parse and validate model-facing `materialize_skill_bundle` arguments after stripping
    /// `directory_request_id` (if present).
    pub fn parse_from_call(call: &ToolCall) -> Result<Self, AgentError> {
        if call.name != crate::tool_names::SKILL_MATERIALIZE_BUNDLE {
            return Err(invalid_input("expected skill_materialize_bundle call"));
        }
        let stripped = crate::provider_preflight::without_directory_selector(call)?;
        let mut parsed: Self = serde_json::from_str(&stripped.arguments_json)
            .map_err(|_| invalid_input("invalid skill_materialize_bundle arguments"))?;
        parsed.skill_ref = parsed.skill_ref.trim().to_owned();
        if parsed.skill_ref.is_empty()
            || parsed.skill_ref.len() > 200
            || parsed.skill_ref.chars().any(char::is_control)
        {
            return Err(invalid_input("invalid skill_ref"));
        }
        if parsed.paths.len() > 384 {
            return Err(invalid_input("too many requested skill bundle paths"));
        }
        for path in &parsed.paths {
            validate_relative_path(path).map_err(invalid_input)?;
        }
        let mut deduped = parsed.paths.clone();
        deduped.sort();
        deduped.dedup();
        if deduped.len() != parsed.paths.len() {
            return Err(invalid_input("duplicate path in skill bundle filter"));
        }
        Ok(parsed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillMaterializeConfirmationBinding {
    pub skill_id: String,
    pub confirmation: SkillBundleMaterializeConfirmationDto,
}

/// Validate host-resolved metadata carried on permission requests and review views.
pub fn validate_confirmation(
    binding: &SkillMaterializeConfirmationBinding,
) -> Result<(), AgentError> {
    let invalid = |msg: &'static str| invalid_input(msg);
    let conf = &binding.confirmation;
    if binding.skill_id.is_empty()
        || binding.skill_id.len() > 64
        || conf.skill_name.is_empty()
        || conf.skill_name.len() > 64
        || conf.target_directory_label.is_empty()
        || conf.target_directory_label.len() > 4096
        || conf.skill_version == 0
        || !is_sha256(&conf.bundle_sha256)
        || conf.file_count == 0
        || conf.file_count > 512
        || conf.asset_count > conf.file_count
        || conf.total_bytes == 0
        || conf.total_bytes > MAX_STAGED_ACTION_PAYLOAD_BYTES as u64
        || conf.sample_paths.len() > MAX_SKILL_BUNDLE_PREVIEW_PATHS
        || conf
            .sample_paths
            .iter()
            .any(|p| validate_relative_path(p).is_err())
    {
        return Err(invalid("invalid skill bundle materialization confirmation"));
    }
    Ok(())
}

fn directory_display_for_ref(
    session: &PersistedAgentSession,
    device_id: &str,
    directory: &ObjectRef,
) -> Option<String> {
    session
        .file_scope
        .records()
        .iter()
        .find(|record| record.device_id == device_id && record.proposal.directory == *directory)
        .map(|record| record.proposal.canonical_path.clone())
}

/// Bind host-resolved frozen skill bundle metadata onto pending `materialize_skill_bundle`
/// permission items before owner or AI approval.
pub async fn bind_permission_request(
    request: &mut PermissionRequest,
    session: &PersistedAgentSession,
    tools: &dyn crate::seam::ToolSeam,
    now_unix_ms: u64,
) -> Result<(), AgentError> {
    if !request
        .items
        .iter()
        .any(|item| item.tool_name == crate::tool_names::SKILL_MATERIALIZE_BUNDLE)
    {
        return Ok(());
    }
    let include_personal = crate::skills::personal_visible(session);
    for item in &mut request.items {
        if item.tool_name != crate::tool_names::SKILL_MATERIALIZE_BUNDLE {
            continue;
        }
        let canonical = item
            .canonical_input_json
            .as_deref()
            .ok_or_else(|| invalid_input("skill_materialize_bundle requires exact input"))?;
        let call = ToolCall {
            id: item.item_id.clone(),
            name: item.tool_name.clone(),
            arguments_json: canonical.to_owned(),
        };
        let args = SkillMaterializeArgs::parse_from_call(&call)?;
        let device_id = item
            .selected_device_target
            .as_ref()
            .map_or(session.device_id.as_str(), |target| {
                target.device_id.as_str()
            });
        let dir_ref =
            crate::file_scope::select_device_directory(session, device_id, &call, now_unix_ms)
                .map_err(|_| {
                    denied("skill_materialize_bundle requires an approved destination directory")
                })?;
        let directory_display = directory_display_for_ref(session, device_id, &dir_ref)
            .ok_or_else(|| denied("approved directory metadata is unavailable"))?;
        let pinned = session
            .skills
            .pinned_version_for(session.input_revision, &args.skill_ref);
        let preflight_input = SkillMaterializePreflightInput {
            skill_ref: args.skill_ref,
            pinned_skill_id: pinned.as_ref().map(|(id, _)| id.clone()),
            pinned_version: pinned.map(|(_, ver)| ver),
            include_assets: args.include_assets,
            paths: args.paths,
            directory_display,
            include_personal,
        };
        let conf = tools
            .resolve_skill_materialize_candidate(session, &preflight_input)
            .await?;
        validate_confirmation(&conf)?;
        crate::skills::history::check_candidate(
            session,
            &preflight_input.skill_ref,
            &conf.skill_id,
            conf.confirmation.skill_version,
        )?;
        item.resource_scope = fresh_object_resource_scope(std::slice::from_ref(&dir_ref));
        item.suggested_max_uses = 1;
        item.skill_materialize_confirmation = Some(conf);
        item.validate()
            .map_err(|_| invalid_input("invalid skill bundle permission item"))?;
    }
    Ok(())
}

/// Recover the approved confirmation metadata and exact item grant id
/// matching an authorized call.
pub fn approved_confirmation_with_grant_on_device(
    session: &PersistedAgentSession,
    device_id: &str,
    call: &ToolCall,
    expected_resource_scope: &[String],
) -> Result<(SkillMaterializeConfirmationBinding, String), AgentError> {
    if call.name != crate::tool_names::SKILL_MATERIALIZE_BUNDLE {
        return Err(denied("expected skill_materialize_bundle call"));
    }
    let canonical = crate::permission_tools::canonical_tool_permission_input_json(
        &call.name,
        serde_json::from_str(&call.arguments_json)
            .map_err(|_| invalid_input("invalid skill_materialize_bundle arguments"))?,
    )
    .map_err(|_| invalid_input("invalid skill_materialize_bundle arguments"))?;
    let digest = format!("{:x}", Sha256::digest(canonical.as_bytes()));
    for request in session.permission_requests.iter().rev() {
        if request.input_revision != session.input_revision
            || !matches!(
                request.state,
                PermissionRequestState::Approved | PermissionRequestState::PartiallyApproved
            )
        {
            continue;
        }
        for item in &request.items {
            let Some(conf) = &item.skill_materialize_confirmation else {
                continue;
            };
            if !session.permission_item_approved(request, &item.item_id)
                || item.tool_name != crate::tool_names::SKILL_MATERIALIZE_BUNDLE
                || item.validate().is_err()
                || item.canonical_input_digest_sha256.as_deref() != Some(digest.as_str())
                || item.resource_scope != expected_resource_scope
                || item
                    .selected_device_target
                    .as_ref()
                    .is_some_and(|target| target.device_id != device_id)
            {
                continue;
            }
            validate_confirmation(conf)?;
            let grant_id = crate::permission_grant::permission_item_grant_id(
                &session.conversation_id,
                request,
                &item.item_id,
            );
            return Ok((conf.clone(), grant_id));
        }
    }
    Err(denied(
        "skill_materialize_bundle requires a current approved confirmation",
    ))
}

/// Recover the approved confirmation metadata matching an exact authorized call.
pub fn approved_confirmation_on_device(
    session: &PersistedAgentSession,
    device_id: &str,
    call: &ToolCall,
    expected_resource_scope: &[String],
) -> Result<SkillMaterializeConfirmationBinding, AgentError> {
    approved_confirmation_with_grant_on_device(session, device_id, call, expected_resource_scope)
        .map(|(binding, _)| binding)
}

/// Durable preflight for `materialize_skill_bundle`, analogous to `LaunchCallPreflight`.
pub struct SkillMaterializePreflight {
    target: ObjectRef,
    action: ComputerActionKind,
    confirmation: SkillMaterializeConfirmationBinding,
    required_grant_id: String,
    capability: CapabilityDescriptor,
    provider_id: String,
    surface: ProductSurface,
    canonical_input_json: String,
    canonical_input_digest_sha256: String,
    resource_scope: Vec<String>,
    operation_scope: Vec<String>,
    risk_tier: CapabilityRiskTier,
    valid_until_unix_ms: u64,
}

impl SkillMaterializePreflight {
    pub fn from_device_session(
        registry: &ProviderRegistry,
        surface: ProductSurface,
        session: &PersistedAgentSession,
        device_id: &str,
        call: &ToolCall,
        now_unix_ms: u64,
    ) -> Result<Self, AgentError> {
        let capability = registry
            .capability_for_tool(&call.name)
            .ok_or_else(|| denied("skill materialization capability is unavailable"))?;
        let provider = registry
            .provider_for_capability(&capability.wire.capability_id)
            .ok_or_else(|| denied("skill materialization provider is unavailable"))?;
        if call.name != crate::tool_names::SKILL_MATERIALIZE_BUNDLE
            || !matches!(
                surface,
                ProductSurface::OssPersonalOwner | ProductSurface::ManagerPersonalOwner
            )
            || !capability.wire.surfaces.contains(&surface)
            || capability.wire.authorization_hint.resources
                != [AuthorizationResourceKind::FreshObjectReference]
            || call.arguments_json.len() > capability.wire.limits.max_input_bytes as usize
            || now_unix_ms == 0
        {
            return Err(denied(
                "skill materialization preflight prerequisites failed",
            ));
        }
        let target =
            crate::file_scope::select_device_directory(session, device_id, call, now_unix_ms)
                .map_err(|_| denied("approved directory selection is unavailable"))?;
        if target.object_kind != ObjectKind::Directory {
            return Err(denied("skill materialization target must be a directory"));
        }
        let args = SkillMaterializeArgs::parse_from_call(call)?;
        let resource_scope = fresh_object_resource_scope(std::slice::from_ref(&target));
        let (binding, required_grant_id) =
            approved_confirmation_with_grant_on_device(session, device_id, call, &resource_scope)?;
        let conf = &binding.confirmation;
        let mut sorted_paths = args.paths;
        sorted_paths.sort();
        let patch = FilePatchAction::MaterializeSkillBundle {
            skill_id: binding.skill_id.clone(),
            skill_name: conf.skill_name.clone(),
            version: conf.skill_version,
            include_assets: args.include_assets,
            paths: sorted_paths,
            bundle_sha256: conf.bundle_sha256.clone(),
            file_count: conf.file_count,
            asset_count: conf.asset_count,
            total_bytes: conf.total_bytes,
        };
        patch
            .validate_materialize_skill_bundle()
            .map_err(|_| denied("skill bundle materialization parameters failed validation"))?;
        let action = ComputerActionKind::File(patch);
        if action.required_capability() != capability.required_capability {
            return Err(denied("skill materialization capability mismatch"));
        }
        let canonical_input_json = crate::permission_tools::canonical_tool_permission_input_json(
            &call.name,
            serde_json::from_str(&call.arguments_json)
                .map_err(|_| invalid_input("invalid skill_materialize_bundle arguments"))?,
        )
        .map_err(|_| invalid_input("invalid skill_materialize_bundle arguments"))?;
        let canonical_input_digest_sha256 =
            format!("{:x}", Sha256::digest(canonical_input_json.as_bytes()));
        let operation_scope = crate::capability_grant::canonical_compiled_scope(
            &capability.wire.authorization_hint.resources,
            capability.wire.effect,
        )
        .ok_or_else(|| denied("skill materialization operation scope unavailable"))?
        .operations;
        let risk_tier = crate::provider_preflight::classify_provider_call(capability, call)?;
        Ok(Self {
            target,
            action,
            confirmation: binding,
            required_grant_id,
            capability: capability.clone(),
            provider_id: provider.wire.provider_id.clone(),
            surface,
            canonical_input_digest_sha256,
            canonical_input_json,
            resource_scope,
            operation_scope,
            risk_tier,
            valid_until_unix_ms: u64::MAX,
        })
    }

    pub fn target(&self) -> &ObjectRef {
        &self.target
    }

    pub fn action(&self) -> &ComputerActionKind {
        &self.action
    }

    pub fn confirmation(&self) -> &SkillMaterializeConfirmationBinding {
        &self.confirmation
    }

    /// Exact grant id derived from the approved permission item backing this
    /// confirmation, so execution cannot consume an older request's grant.
    pub fn required_grant_id(&self) -> &str {
        &self.required_grant_id
    }

    pub fn canonical_input_json(&self) -> &str {
        &self.canonical_input_json
    }

    pub fn required_capability(&self) -> Capability {
        self.capability.required_capability
    }

    pub fn valid_until_unix_ms(&self) -> u64 {
        self.valid_until_unix_ms
    }

    pub fn resource_scope(&self) -> &[String] {
        &self.resource_scope
    }

    pub fn adapter_version(&self) -> &'static str {
        crate::ai_agent::FILE_ARTIFACT_ADAPTER_VERSION
    }

    pub fn grant_call<'a>(
        &'a self,
        subject: &'a ProviderCallSubject<'_>,
    ) -> Result<CapabilityGrantCall<'a>, AgentError> {
        crate::agent_policy::require_current_policy(subject.policy_revision)?;
        if subject.readiness_revision == 0
            || subject.now_unix_ms == 0
            || subject.now_unix_ms >= self.valid_until_unix_ms
            || [subject.actor_id, subject.run_id, subject.target_device_id]
                .iter()
                .any(|id| id.trim().is_empty())
        {
            return Err(denied("skill materialization grant subject is invalid"));
        }
        Ok(CapabilityGrantCall {
            actor_id: subject.actor_id,
            run_id: subject.run_id,
            input_revision: subject.input_revision,
            surface: self.surface,
            target_device_id: subject.target_device_id,
            target_session_id: None,
            provider_id: &self.provider_id,
            capability_id: &self.capability.wire.capability_id,
            tool_name: &self.capability.wire.tool_name,
            tool_schema_version: self.capability.wire.input_schema_version,
            effect: self.capability.wire.effect,
            risk_tier: self.risk_tier,
            resource_scope: &self.resource_scope,
            operation_scope: &self.operation_scope,
            export_destinations: &[],
            envelope_ids: &[],
            canonical_input_digest_sha256: &self.canonical_input_digest_sha256,
            byte_count: self.canonical_input_json.len() as u64,
            item_count: 1,
            policy_revision: subject.policy_revision,
            readiness_revision: subject.readiness_revision,
            now_unix_ms: subject.now_unix_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent_policy::PERSONAL_AGENT_POLICY_REVISION,
        ai_agent::ai_agent_provider_registry,
        capability_availability::CapabilityAvailability,
        capability_grant::is_capability_grant_candidate,
        dynamic_run::MAX_PERMISSION_EXACT_INPUT_BYTES,
        file_scope::approve_for_test,
        permission_grant::{PermissionGrantIssuanceContext, build_permission_grants},
        permission_tools::{REQUEST_CAPABILITY_GRANTS_TOOL_NAME, build_permission_request},
        seam::ToolSeam,
        session::{AgentSessionSurface, PersistedAgentSession},
    };
    use desk_agent_protocol::{
        AgentScope,
        capability_grant::CapabilityGrantUsePolicy,
        capability_provider::ProductSurface,
        computer_use::{ObjectKind, ObjectRef},
    };
    use serde_json::json;

    const NOW: u64 = 1_800_000_000_000;

    struct FakeSkillSeam;

    #[async_trait::async_trait(?Send)]
    impl ToolSeam for FakeSkillSeam {
        async fn run_read(
            &self,
            _call: &ToolCall,
        ) -> Result<crate::seam::ToolRunOutput, AgentError> {
            unreachable!()
        }

        async fn resolve_skill_materialize_candidate(
            &self,
            _session: &PersistedAgentSession,
            request: &SkillMaterializePreflightInput,
        ) -> Result<SkillMaterializeConfirmationBinding, AgentError> {
            Ok(SkillMaterializeConfirmationBinding {
                skill_id: request
                    .pinned_skill_id
                    .clone()
                    .unwrap_or_else(|| "sk-canvas".into()),
                confirmation: SkillBundleMaterializeConfirmationDto {
                    skill_name: "canvas-design".into(),
                    skill_version: request.pinned_version.unwrap_or(4),
                    target_directory_label: request.directory_display.clone(),
                    include_assets: request.include_assets,
                    bundle_sha256: "b".repeat(64),
                    file_count: 384,
                    asset_count: if request.include_assets { 128 } else { 0 },
                    total_bytes: 14 * 1024 * 1024,
                    sample_paths: vec!["SKILL.md".into(), "assets/Inter.ttf".into()],
                },
            })
        }
    }

    #[tokio::test]
    async fn bind_grant_and_preflight_keep_canonical_input_bounded_and_one_shot_exact() {
        let mut session = PersistedAgentSession::new(
            "conv1",
            "actor1",
            "dev1",
            1,
            AgentScope {
                granted: vec![Capability::SkillMaterializeBundleConfirmed],
                expires_at: None,
                policy_name: None,
            },
            "2026-12-12T00:00:00Z",
        );
        session.adopt_client_metadata(Some("test"), AgentSessionSurface::AiAgent);
        session.input_revision = 1;
        session.policy_revision = PERSONAL_AGENT_POLICY_REVISION;
        session.begin_focus_epoch(1, Vec::new()).unwrap();
        session
            .bind_agent_request_targets(vec!["dev1".into()])
            .unwrap();
        approve_for_test(
            &mut session,
            "dev1",
            "dir1",
            ObjectRef {
                token: "dir-tok".into(),
                snapshot_id: "dir-snap".into(),
                object_kind: ObjectKind::Directory,
            },
        );
        let registry = ai_agent_provider_registry();
        let req_call = ToolCall {
            id: "req-call-1".into(),
            name: REQUEST_CAPABILITY_GRANTS_TOOL_NAME.into(),
            arguments_json: json!({
                "items": [{
                    "item_id": "mat-1",
                    "tool_name": crate::tool_names::SKILL_MATERIALIZE_BUNDLE,
                    "exact_input": {
                        "skill_ref": "platform/canvas-design",
                        "directory_request_id": "dir1"
                    },
                    "suggested_max_uses": 5,
                    "reason": "Materialize fonts and scripts into work folder"
                }]
            })
            .to_string(),
        };
        let mut request = build_permission_request(
            &req_call,
            &registry,
            "perm-1".into(),
            session.input_revision,
            "2026-12-12T00:00:00Z".into(),
        )
        .unwrap();
        // Permission build already coerces single use.
        assert_eq!(request.items[0].suggested_max_uses, 1);
        request.items[0].selected_device_target =
            Some(crate::request_devices::SelectedDeviceTarget {
                device_id: "dev1".into(),
                target_ref: "dev1".into(),
                connection_id: "host".into(),
                readiness_revision: 1,
            });

        bind_permission_request(&mut request, &session, &FakeSkillSeam, NOW)
            .await
            .unwrap();
        let item = &request.items[0];
        let canonical = item.canonical_input_json.as_deref().unwrap();
        assert!(canonical.len() <= MAX_PERMISSION_EXACT_INPUT_BYTES);
        assert!(item.skill_materialize_confirmation.is_some());

        // Reject mutating a non-matching item to carry skill_materialize_confirmation.
        let mut bad_item = item.clone();
        bad_item.suggested_max_uses = 2;
        assert!(bad_item.validate().is_err());

        // Owner approves -> OneShotExact grant issued.
        let decisions = vec![crate::dynamic_run::PermissionDecisionItem {
            item_id: item.item_id.clone(),
            decision: crate::dynamic_run::PermissionItemDecision::Approve {
                resource_scope: item.resource_scope.clone(),
                operation_scope: item.operation_scope.clone(),
                export_destinations: Vec::new(),
                max_uses: 1,
            },
        }];
        let mut approved = request.clone();
        approved.apply_user_decision(&decisions).unwrap();
        session.permission_requests.push(approved);

        let availability = CapabilityAvailability {
            provider_id: crate::ai_agent::SKILL_BUNDLE_PROVIDER_ID.into(),
            capability_id: crate::ai_agent::SKILL_BUNDLE_MATERIALIZE_CAPABILITY_ID.into(),
            tool_name: crate::tool_names::SKILL_MATERIALIZE_BUNDLE.into(),
            compiled: true,
            enabled: true,
            connected: true,
            ready: true,
            reason: None,
        };
        let grants = build_permission_grants(
            &session,
            &request,
            &decisions,
            &PermissionGrantIssuanceContext {
                surface: ProductSurface::OssPersonalOwner,
                registry: &registry,
                inventory: &[availability],
                readiness_revision: 1,
                now_unix_ms: NOW,
                implicit_fresh_object_refs: &[],
            },
            None,
        )
        .unwrap();
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].use_policy, CapabilityGrantUsePolicy::OneShotExact);

        let dispatch_call = ToolCall {
            id: "mat-call-1".into(),
            name: crate::tool_names::SKILL_MATERIALIZE_BUNDLE.into(),
            arguments_json: json!({
                "skill_ref": "platform/canvas-design",
                "directory_request_id": "dir1"
            })
            .to_string(),
        };
        let preflight = SkillMaterializePreflight::from_device_session(
            &registry,
            ProductSurface::OssPersonalOwner,
            &session,
            "dev1",
            &dispatch_call,
            NOW,
        )
        .unwrap();
        assert_eq!(
            preflight.required_capability(),
            Capability::SkillMaterializeBundleConfirmed
        );
        let FilePatchAction::MaterializeSkillBundle {
            skill_id,
            version,
            file_count,
            asset_count,
            ..
        } = (match preflight.action() {
            ComputerActionKind::File(patch) => patch,
            other => panic!("unexpected action {other:?}"),
        })
        else {
            unreachable!();
        };
        assert_eq!(skill_id, "sk-canvas");
        assert_eq!(*version, 4);
        assert_eq!(*file_count, 384);
        assert_eq!(*asset_count, 128);

        let subject = ProviderCallSubject {
            actor_id: "actor1",
            run_id: "conv1",
            input_revision: session.input_revision,
            target_device_id: "dev1",
            policy_revision: PERSONAL_AGENT_POLICY_REVISION,
            readiness_revision: 1,
            now_unix_ms: NOW,
        };
        let call = preflight.grant_call(&subject).unwrap();
        assert!(is_capability_grant_candidate(&grants[0], &call));
        assert_eq!(
            preflight.required_grant_id(),
            crate::permission_grant::permission_item_grant_id(
                &session.conversation_id,
                &request,
                &item.item_id
            )
        );
        // Selecting with a different required_grant_id must refuse the older active grant.
        assert!(matches!(
            crate::capability_grant::select_grant_with_required_id(
                &grants,
                &call,
                session.trigger_origin,
                Some("grant-other-request"),
            ),
            crate::capability_grant::GrantSelection::Required { .. }
        ));
        // PartiallyApproved without an approved decision record for this item must fail closed.
        let mut partial = session.permission_requests[0].clone();
        partial.state = PermissionRequestState::PartiallyApproved;
        session.permission_requests = vec![partial];
        session.permission_decisions.clear();
        assert!(
            approved_confirmation_with_grant_on_device(
                &session,
                "dev1",
                &dispatch_call,
                preflight.resource_scope(),
            )
            .is_err()
        );
    }
}
