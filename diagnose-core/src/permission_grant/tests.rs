use super::*;
use crate::dynamic_run::{
    GrantRequestItem, PERMISSION_REQUEST_SCHEMA_VERSION, PermissionDecisionItem,
    PermissionItemDecision, PermissionRequest, PermissionRequestState,
};
use crate::session::AgentSessionSurface;
use desk_agent_protocol::AgentScope;
use desk_agent_protocol::capability_grant::CapabilityRiskTier;
use desk_agent_protocol::capability_provider::CapabilityEffect;
use desk_agent_protocol::data_lineage::{
    ContentRef, DATA_ENVELOPE_SCHEMA_VERSION, DataEnvelope, DataProvenance, RetentionBoundary,
    Sensitivity,
};

fn decision_fixture() -> (
    PersistedAgentSession,
    PermissionRequest,
    Vec<PermissionDecisionItem>,
) {
    let mut session = PersistedAgentSession::new(
        "run-1",
        "owner-1",
        "device-1",
        1,
        AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-08-30T00:00:00Z",
    );
    session.surface = AgentSessionSurface::AiAgent;
    session.input_revision = 1;
    session.begin_focus_epoch(1, Vec::new()).unwrap();
    session
        .bind_agent_request_targets(vec![session.device_id.clone()])
        .unwrap();
    let request = PermissionRequest {
        input_source: None,
        schema_version: PERMISSION_REQUEST_SCHEMA_VERSION,
        request_id: "permission-1".into(),
        input_revision: 1,
        state: PermissionRequestState::Pending,
        items: vec![GrantRequestItem {
            command_confirmation: None,
            selected_device_target: Some(crate::request_devices::SelectedDeviceTarget {
                device_id: "device-1".into(),
                target_ref: "device-1".into(),
                connection_id: "host".into(),
                readiness_revision: 7,
            }),
            launch_confirmation: None,
            skill_materialize_confirmation: None,
            item_id: "inspect".into(),
            provider_id: "desktop.session".into(),
            tool_name: "inspect_desktop_session".into(),
            expected_effect: CapabilityEffect::ReadDevice,
            resource_scope: vec!["target:current_device".into()],
            operation_scope: vec!["observe".into()],
            export_destinations: vec![],
            canonical_input_json: None,
            canonical_input_digest_sha256: None,
            suggested_ttl_seconds: 120,
            suggested_max_uses: 2,
            reason: "Inspect the current device".into(),
        }],
        created_at: "2026-08-30T00:00:00Z".into(),
        group: None,
    };
    let decisions = vec![PermissionDecisionItem {
        item_id: "inspect".into(),
        decision: PermissionItemDecision::Approve {
            resource_scope: request.items[0].resource_scope.clone(),
            operation_scope: request.items[0].operation_scope.clone(),
            export_destinations: vec![],
            ttl_seconds: 60,
            max_uses: 1,
        },
    }];
    (session, request, decisions)
}

fn fixture_session(device: &str) -> PersistedAgentSession {
    let mut session = PersistedAgentSession::new(
        "run-1",
        "owner-1",
        device,
        1,
        AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-08-30T00:00:00Z",
    );
    session.surface = AgentSessionSurface::AiAgent;
    session.input_revision = 1;
    session.begin_focus_epoch(1, Vec::new()).unwrap();
    session
}

fn fixture_request(
    call: &crate::chat::ToolCall,
    registry: &ProviderRegistry,
    id: String,
    revision: u64,
    now: String,
) -> Result<PermissionRequest, AgentError> {
    let mut request =
        crate::permission_tools::build_permission_request(call, registry, id, revision, now)?;
    bind_fixture_device(&mut request, 7);
    Ok(request)
}

fn bind_fixture_device(request: &mut PermissionRequest, readiness_revision: u64) {
    for item in &mut request.items {
        if !crate::web_research::is_web_tool(&item.tool_name) && item.command_confirmation.is_none()
        {
            item.selected_device_target = Some(crate::request_devices::SelectedDeviceTarget {
                device_id: "device-1".into(),
                target_ref: "device-1".into(),
                connection_id: "host".into(),
                readiness_revision,
            });
        }
    }
}

#[test]
fn web_host_grants_reuse_urls_until_expiry_on_both_surfaces() {
    let (session, _, _) = decision_fixture();
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let request = fixture_request(
        &crate::chat::ToolCall {
            id: "permission".into(), name: crate::permission_tools::REQUEST_CAPABILITY_GRANTS_TOOL_NAME.into(),
            arguments_json: serde_json::json!({"items":[{"item_id":"web", "tool_name":"fetch_public_web_page", "exact_input":{"url":"https://EXAMPLE.com./docs"}, "reason":"Read official documentation", "suggested_ttl_seconds":300}]}).to_string(),
        }, &registry, "permission-web".into(), 1, "2026-10-11T00:00:00Z".into(),
    ).unwrap();
    let item = &request.items[0];
    let decisions = vec![PermissionDecisionItem {
        item_id: item.item_id.clone(),
        decision: PermissionItemDecision::Approve {
            resource_scope: item.resource_scope.clone(),
            operation_scope: item.operation_scope.clone(),
            export_destinations: vec![],
            ttl_seconds: 60,
            max_uses: 1,
        },
    }];
    let capability = registry.capability_for_tool(&item.tool_name).unwrap();
    let inventory = vec![CapabilityAvailability {
        provider_id: item.provider_id.clone(),
        capability_id: capability.wire.capability_id.clone(),
        tool_name: item.tool_name.clone(),
        compiled: true,
        enabled: true,
        connected: true,
        ready: true,
        reason: None,
    }];
    let original = ReadContextSelection {
        external_issues: Vec::new(),
        external_issue_sources: Vec::new(),
        tool_names: vec![item.tool_name.clone()],
        expires_at: None,
        terminal_outputs: Vec::new(),
        object_attachments: vec![],
        live_targets: vec![],
    };
    let destination = DestinationIdentity::Model {
        connection_id: "model".into(),
        connection_revision: 1,
        model_id: "model".into(),
        profile_revision: 1,
    };
    let binding = ObjectReadBinding {
        device_id: &session.device_id,
        original: &original,
        destination: &destination,
        now_unix_ms: 1_000,
    };
    for surface in [
        ProductSurface::OssPersonalOwner,
        ProductSurface::ManagerPersonalOwner,
    ] {
        let context = PermissionGrantIssuanceContext {
            surface,
            registry: &registry,
            inventory: &inventory,
            readiness_revision: 7,
            now_unix_ms: 1_000,
            implicit_fresh_object_refs: &[],
        };
        let grant = build_permission_grants(&session, &request, &decisions, &context, None)
            .unwrap()
            .remove(0);
        assert_eq!(grant.use_policy, CapabilityGrantUsePolicy::UntilExpiry);
        assert!(!grant.use_policy.consumes_uses());
        assert_eq!(grant.canonical_input_digest_sha256, None);
        assert_eq!(grant.resource_scope, ["external_web_host:example.com"]);

        let mut targetless = fixture_session("");
        targetless.surface = AgentSessionSurface::AiAgent;
        targetless.begin_focus_epoch(2, Vec::new()).unwrap();
        targetless.bind_agent_input_targets(&[]).unwrap();
        let targetless_grant =
            build_permission_grants(&targetless, &request, &decisions, &context, Some(&original))
                .unwrap()
                .remove(0);
        assert!(targetless_grant.target_device_id.is_empty());
        assert_eq!(
            targetless_grant.issued_by,
            CapabilityGrantIssuer::UserDecision
        );
        // AI review may issue the same device-less web grant as the owner.
        let delegation = crate::approval_delegation::ApprovalDelegation::new(
            "delegation-1".into(),
            targetless.conversation_id.clone(),
            targetless.actor_id.clone(),
            String::new(),
            "owner-open".into(),
            500,
        )
        .unwrap();
        let reviewed = crate::dynamic_run::PermissionDecidedEvent {
            event: crate::dynamic_run::AgentRunEvent {
                schema_version: crate::dynamic_run::AGENT_RUN_EVENT_SCHEMA_VERSION,
                event_id: "decision-web".into(),
                run_id: targetless.conversation_id.clone(),
                event_seq: 1,
                input_revision: request.input_revision,
                kind: crate::dynamic_run::AgentRunEventKind::PermissionDecided,
                correlation_id: Some(request.request_id.clone()),
                source_envelope_ids: vec![],
                result_envelope_ids: vec![],
                created_at: "2026-10-11T00:00:01Z".into(),
            },
            request_id: request.request_id.clone(),
            request_input_revision: request.input_revision,
            resulting_state: PermissionRequestState::Approved,
            items: decisions.clone(),
            decision_source: crate::dynamic_run::PermissionDecisionSource::AutomaticReview {
                failures: vec![],
                delegation_id: delegation.delegation_id.clone(),
                delegation_revision: delegation.revision,
                reviews: vec![crate::dynamic_run::AiPermissionDecisionEvidence {
                    item_id: item.item_id.clone(),
                    candidate_id: "candidate-web".into(),
                    candidate_expires_at_unix_ms: 50_000,
                    model_config_revision: 1,
                    reason_code: "within_scope".into(),
                    reason: "The owner asked for this page".into(),
                    provenance: None,
                }],
                goal_binding: None,
            },
        };
        let mut ai_grants = vec![targetless_grant.clone()];
        bind_ai_permission_grants(
            &targetless,
            &request,
            &reviewed,
            &delegation,
            None,
            1_000,
            &mut ai_grants,
        )
        .unwrap();
        assert!(ai_grants[0].target_device_id.is_empty());
        assert!(matches!(
            ai_grants[0].issued_by,
            CapabilityGrantIssuer::AiApproval(_)
        ));
        let mut policy_grant = targetless_grant.clone();
        policy_grant.issued_by = CapabilityGrantIssuer::PolicyAuto;
        assert!(policy_grant.validate().is_err());
        let mut bound_to_device_session = targetless_grant;
        bound_to_device_session.target_session_id = Some("device-session".into());
        assert!(bound_to_device_session.validate().is_err());
        let mut other_selection = original.clone();
        other_selection.tool_names = vec![crate::web_research::WEB_SEARCH_TOOL_NAME.into()];
        for selection in [None, Some(&other_selection)] {
            assert!(
                build_permission_grants(&targetless, &request, &decisions, &context, selection)
                    .is_err()
            );
        }
        let (_, device_request, device_decisions) = decision_fixture();
        assert!(!crate::agent_policy::permits_permission_request(
            &targetless,
            &device_request
        ));
        assert!(
            build_permission_grants(
                &targetless,
                &device_request,
                &device_decisions,
                &context,
                Some(&original)
            )
            .is_err()
        );

        for change in 0..4 {
            let mut invalid = grant.clone();
            match change {
                0 => invalid.canonical_input_digest_sha256 = Some("a".repeat(64)),
                1 => invalid.tool_name = "search_public_web".into(),
                2 => invalid.resource_scope = vec!["external_url_input:digest".into()],
                _ => invalid.remaining_uses = 0,
            }
            assert!(invalid.validate().is_err());
        }
        for (url, allowed) in [
            ("http://example.com:8080/news?q=1", true),
            ("https://example.com:8443/other", true),
            ("https://sub.example.com/", false),
            ("https://example.com.attacker.example/", false),
        ] {
            let call = crate::chat::ToolCall {
                id: "fetch".into(),
                name: item.tool_name.clone(),
                arguments_json: serde_json::json!({"url":url}).to_string(),
            };
            let preflight = crate::provider_preflight::read::ReadCallPreflight::build_central_web(
                &registry,
                surface,
                &call,
                &binding,
                "Read official documentation",
            )
            .unwrap();
            let subject = crate::provider_preflight::ProviderCallSubject {
                actor_id: &session.actor_id,
                run_id: &session.conversation_id,
                input_revision: 1,
                target_device_id: &session.device_id,
                policy_revision: session.policy_revision,
                readiness_revision: 7,
                now_unix_ms: 2_000,
            };
            let mut authority = preflight.grant_call(&subject).unwrap();
            let mut ai_grant = grant.clone();
            let parent = desk_agent_protocol::capability_grant::AiApprovalGrantProvenance {
                delegation_id: "delegation".into(),
                delegation_revision: 1,
                model_config_revision: 1,
                candidate_id: "candidate".into(),
                decision_event_id: "decision".into(),
                goal_id: None,
                goal_revision: None,
            };
            ai_grant.issued_by =
                desk_agent_protocol::capability_grant::CapabilityGrantIssuer::AiApproval(
                    parent.clone(),
                );
            assert_eq!(
                crate::capability_grant::is_capability_grant_candidate(&ai_grant, &authority),
                allowed
            );
            assert_eq!(
                crate::capability_grant::match_ai_capability_grant(&ai_grant, &authority, &parent)
                    .is_ok(),
                allowed
            );
            assert_eq!(
                crate::capability_grant::match_capability_grant(&grant, &authority).is_ok(),
                allowed
            );
            if allowed {
                let mut revoked = grant.clone();
                revoked.revoked_at_unix_ms = Some(2_000);
                revoked.revoked_reason = Some("owner revoked".into());
                assert!(
                    crate::capability_grant::match_capability_grant(&revoked, &authority).is_err()
                );
                authority.now_unix_ms = grant.expires_at_unix_ms;
                assert!(
                    crate::capability_grant::match_capability_grant(&grant, &authority).is_err()
                );
            }
        }
    }
}

#[test]
fn ai_permission_grant_is_bound_to_review_expiry_without_switch_deadline() {
    check_ai_permission_grant(false);
}

#[test]
fn child_ai_permission_grant_uses_the_root_delegation_and_child_identity() {
    check_ai_permission_grant(true);
}

fn check_ai_permission_grant(child: bool) {
    let (mut session, request, decisions) = decision_fixture();
    session.surface = AgentSessionSurface::AiAgent;
    let root_conversation_id = session.conversation_id.clone();
    if child {
        session.conversation_id = "child".into();
        session.agent_role = crate::subagent::AgentRole::subagent_for_test(&root_conversation_id);
    }

    let registry = crate::ai_agent::ai_agent_provider_registry();
    let capability = registry
        .capability_for_tool(&request.items[0].tool_name)
        .unwrap();
    let inventory = vec![CapabilityAvailability {
        provider_id: request.items[0].provider_id.clone(),
        capability_id: capability.wire.capability_id.clone(),
        tool_name: request.items[0].tool_name.clone(),
        compiled: true,
        enabled: true,
        connected: true,
        ready: true,
        reason: None,
    }];
    let context = PermissionGrantIssuanceContext {
        surface: ProductSurface::OssPersonalOwner,
        registry: &registry,
        inventory: &inventory,
        readiness_revision: 7,
        now_unix_ms: 2_000,
        implicit_fresh_object_refs: &[],
    };
    let mut grants =
        build_permission_grants(&session, &request, &decisions, &context, None).unwrap();
    let original_expiry = grants[0].expires_at_unix_ms;
    let delegation = crate::approval_delegation::ApprovalDelegation::new(
        "delegation-1".into(),
        root_conversation_id,
        session.actor_id.clone(),
        session.device_id.clone(),
        "owner-open".into(),
        1_000,
    )
    .unwrap();
    let event = crate::dynamic_run::PermissionDecidedEvent {
        event: crate::dynamic_run::AgentRunEvent {
            schema_version: crate::dynamic_run::AGENT_RUN_EVENT_SCHEMA_VERSION,
            event_id: "decision-1".into(),
            run_id: session.conversation_id.clone(),
            event_seq: 1,
            input_revision: request.input_revision,
            kind: crate::dynamic_run::AgentRunEventKind::PermissionDecided,
            correlation_id: Some(request.request_id.clone()),
            source_envelope_ids: vec![],
            result_envelope_ids: vec![],
            created_at: "2026-09-23T00:00:01Z".into(),
        },
        request_id: request.request_id.clone(),
        request_input_revision: request.input_revision,
        resulting_state: PermissionRequestState::Approved,
        items: decisions,
        decision_source: crate::dynamic_run::PermissionDecisionSource::AutomaticReview {
            failures: vec![],
            delegation_id: delegation.delegation_id.clone(),
            delegation_revision: delegation.revision,
            reviews: vec![crate::dynamic_run::AiPermissionDecisionEvidence {
                item_id: request.items[0].item_id.clone(),
                candidate_id: "candidate-1".into(),
                candidate_expires_at_unix_ms: 6_000,
                model_config_revision: 1,
                reason_code: "within_scope".into(),
                reason: "Only current device is read".into(),
                provenance: None,
            }],
            goal_binding: None,
        },
    };
    bind_ai_permission_grants(
        &session,
        &request,
        &event,
        &delegation,
        None,
        2_000,
        &mut grants,
    )
    .unwrap();
    assert_eq!(grants[0].run_id, session.conversation_id);
    if child {
        assert_ne!(grants[0].run_id, delegation.conversation_id);
    }
    assert_eq!(grants[0].expires_at_unix_ms, original_expiry.min(6_000));
    assert!(matches!(
        grants[0].issued_by,
        CapabilityGrantIssuer::AiApproval(_)
    ));
    assert!(
        bind_ai_permission_grants(
            &session,
            &request,
            &event,
            &delegation,
            None,
            2_000,
            &mut grants,
        )
        .is_err()
    );
}

#[test]
fn desktop_action_bundle_issues_only_owner_selected_bounded_reads_on_both_surfaces() {
    let (session, _, _) = decision_fixture();
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let call = crate::chat::ToolCall { id: "click-request".into(),
        name: crate::permission_tools::REQUEST_CAPABILITY_GRANTS_TOOL_NAME.into(),
        arguments_json: serde_json::json!({"items":[{
            "item_id":"click", "provider_id":"desktop.ui.action", "tool_name":"execute_ui_actions",
            "expected_effect":"mutate_application", "suggested_ttl_seconds":300, "suggested_max_uses":1,
            "reason":"Click in the selected application", "application_scope":{
                "application":{"token":"app-token","snapshot_id":"snapshot","object_kind":"application","expires_at":"2026-09-10T00:00:00Z"},
                "actions":["invoke"]
            }
        }]}).to_string() };
    let mut request = fixture_request(
        &call,
        &registry,
        "click-permission".into(),
        session.input_revision,
        "2026-09-09T00:00:00Z".into(),
    )
    .unwrap();
    crate::permission_tools::include_desktop_action_reads(&mut request, &registry).unwrap();
    bind_fixture_device(&mut request, 7);
    let inventory = request
        .items
        .iter()
        .map(|item| CapabilityAvailability {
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
        })
        .collect::<Vec<_>>();
    let mut decisions = request
        .items
        .iter()
        .map(|item| PermissionDecisionItem {
            item_id: item.item_id.clone(),
            decision: PermissionItemDecision::Approve {
                resource_scope: item.resource_scope.clone(),
                operation_scope: item.operation_scope.clone(),
                export_destinations: item.export_destinations.clone(),
                ttl_seconds: 120,
                max_uses: item.suggested_max_uses,
            },
        })
        .collect::<Vec<_>>();
    for surface in [
        ProductSurface::OssPersonalOwner,
        ProductSurface::ManagerPersonalOwner,
    ] {
        let context = PermissionGrantIssuanceContext {
            surface,
            registry: &registry,
            inventory: &inventory,
            readiness_revision: 7,
            now_unix_ms: 1000,
            implicit_fresh_object_refs: &[],
        };
        let grants =
            build_permission_grants(&session, &request, &decisions, &context, None).unwrap();
        assert_eq!(grants.len(), 3);
        assert_eq!(grants[0].remaining_uses, 1);
        for grant in &grants[1..] {
            assert_eq!(grant.remaining_uses, 16);
            assert_eq!(grant.expires_at_unix_ms, 121000);
            assert_eq!(grant.target_device_id, session.device_id);
            assert_eq!(grant.run_id, session.conversation_id);
            assert_eq!(grant.input_revision, session.input_revision);
            assert_eq!(grant.resource_scope, vec!["target:current_device"]);
            assert_eq!(grant.effect, CapabilityEffect::ReadDevice);
        }
        let mut approved = request.clone();
        approved.state = PermissionRequestState::Approved;
        assert!(!permission_request_can_renew(
            &session, &approved, &grants, 2000
        ));
        let mut consumed = grants.clone();
        consumed[0].remaining_uses = 0;
        assert!(permission_request_can_renew(
            &session, &approved, &consumed, 2000
        ));
        consumed[0].revoked_at_unix_ms = Some(1500);
        assert!(!permission_request_can_renew(
            &session, &approved, &consumed, 2000
        ));
        let saved = decisions[2].clone();
        decisions[2].decision = PermissionItemDecision::Deny;
        let narrowed =
            build_permission_grants(&session, &request, &decisions, &context, None).unwrap();
        assert_eq!(narrowed.len(), 2);
        assert!(
            !narrowed
                .iter()
                .any(|grant| grant.tool_name == "inspect_desktop_ui")
        );
        decisions[2] = saved;
        let mut unavailable = inventory.clone();
        unavailable[2].ready = false;
        let unavailable_context = PermissionGrantIssuanceContext {
            inventory: &unavailable,
            ..context
        };
        assert!(
            build_permission_grants(&session, &request, &decisions, &unavailable_context, None)
                .is_err()
        );
    }
}

#[test]
fn owner_freeform_approval_is_exact_one_shot_and_rechecks_the_frozen_policy() {
    let (mut session, mut request, mut decisions) = decision_fixture();
    session.actor_id = "1".into();
    let policy = crate::command_confirmation::test_policy();
    let canonical = serde_json::json!({"schema_version":2,"shell":"bash",
        "command":"du -d 1 \"a directory\" | sort -n\ndf -h", "timeout_ms":20000})
    .to_string();
    let snapshot = policy.prepare(&canonical, 1).unwrap();
    let registry =
        crate::ai_agent::ai_agent_provider_registry().with_command_policy(policy.clone());
    let capability = registry
        .capability_for_tool(crate::command_confirmation::COMMAND_TOOL)
        .unwrap();
    let provider = registry
        .provider_for_capability(&capability.wire.capability_id)
        .unwrap();
    let item = &mut request.items[0];
    item.provider_id = provider.wire.provider_id.clone();
    item.tool_name = capability.wire.tool_name.clone();
    item.expected_effect = capability.wire.effect;
    item.resource_scope = snapshot.resource_scope().unwrap();
    item.operation_scope = vec![crate::command_confirmation::COMMAND_TOOL.into()];
    item.canonical_input_json = Some(canonical);
    item.canonical_input_digest_sha256 = Some(snapshot.canonical_input_digest_sha256.clone());
    item.command_confirmation = Some(snapshot);
    item.selected_device_target = None;
    item.suggested_max_uses = 1;
    decisions[0].decision = PermissionItemDecision::Approve {
        resource_scope: item.resource_scope.clone(),
        operation_scope: item.operation_scope.clone(),
        export_destinations: vec![],
        ttl_seconds: 60,
        max_uses: 1,
    };
    let inventory = vec![CapabilityAvailability {
        provider_id: provider.wire.provider_id.clone(),
        capability_id: capability.wire.capability_id.clone(),
        tool_name: capability.wire.tool_name.clone(),
        compiled: true,
        enabled: true,
        connected: true,
        ready: true,
        reason: None,
    }];
    for surface in [
        ProductSurface::OssPersonalOwner,
        ProductSurface::ManagerPersonalOwner,
    ] {
        let build_for = |session: &PersistedAgentSession,
                         registry: &ProviderRegistry,
                         request: &PermissionRequest| {
            build_permission_grants(
                session,
                request,
                &decisions,
                &PermissionGrantIssuanceContext {
                    surface,
                    registry,
                    inventory: &inventory,
                    readiness_revision: 7,
                    now_unix_ms: 1000,
                    implicit_fresh_object_refs: &[],
                },
                None,
            )
        };
        let build = |registry: &ProviderRegistry, request: &PermissionRequest| {
            build_for(&session, registry, request)
        };
        let grants = build(&registry, &request).unwrap();
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].remaining_uses, 1);
        assert_eq!(grants[0].risk_tier, CapabilityRiskTier::R3);
        assert_eq!(grants[0].resource_scope, request.items[0].resource_scope);
        let mut personal = fixture_session("");
        personal.actor_id = session.actor_id.clone();
        personal.surface = AgentSessionSurface::AiAgent;
        personal.begin_focus_epoch(2, Vec::new()).unwrap();
        personal
            .bind_agent_request_targets(vec![policy.target_device_id.clone(), "other".into()])
            .unwrap();
        let selected = build_for(&personal, &registry, &request).unwrap();
        assert_eq!(selected, grants);
        let mut other = policy.clone();
        other.target_device_id = "other".into();
        assert!(
            build_for(
                &personal,
                &registry.clone().with_command_policy(other),
                &request
            )
            .is_err()
        );
        personal.input_revision += 1;
        personal.begin_focus_epoch(2, Vec::new()).unwrap();
        personal
            .bind_agent_request_targets(vec!["other".into()])
            .unwrap();
        assert!(build_for(&personal, &registry, &request).is_err());
        let mut changed = policy.clone();
        changed.target_session_id.push_str("-new");
        let changed_registry = registry.clone().with_command_policy(changed);
        let error = build(&changed_registry, &request).unwrap_err();
        let mut automatic = crate::dynamic_run::PermissionDecisionSource::AutomaticReview {
            delegation_id: "review".into(),
            delegation_revision: 1,
            reviews: vec![],
            failures: vec![],
            goal_binding: None,
        };
        let mut denied = decisions.clone();
        assert!(apply_automatic_grant_failure(
            &mut denied,
            &mut automatic,
            &error
        ));
        let mut projected = request.clone();
        assert_eq!(
            projected.apply_user_decision(&denied).unwrap(),
            PermissionRequestState::Denied
        );
        assert_eq!(
            automatic,
            crate::dynamic_run::PermissionDecisionSource::SystemDecision {
                reason_code: "approval_source_changed".into(),
                reason: "The request authority changed during review.".into(),
            }
        );
        assert!(
            build_permission_grants(
                &session,
                &request,
                &denied,
                &PermissionGrantIssuanceContext {
                    surface,
                    registry: &changed_registry,
                    inventory: &inventory,
                    readiness_revision: 7,
                    now_unix_ms: 1000,
                    implicit_fresh_object_refs: &[],
                },
                None
            )
            .unwrap()
            .is_empty()
        );
        let mut owner = crate::dynamic_run::PermissionDecisionSource::UserDecision;
        let mut unchanged = decisions.clone();
        assert!(!apply_automatic_grant_failure(
            &mut unchanged,
            &mut owner,
            &error
        ));
        assert_eq!(unchanged, decisions);

        let mut missing = request.clone();
        missing.items[0].command_confirmation = None;
        assert!(build(&registry, &missing).is_err());
        let mut changed = policy.clone();
        changed.admission_policy = desk_agent_protocol::authz::ExecAdmissionPolicy::TemplateOnly;
        assert!(build(&registry.clone().with_command_policy(changed), &request).is_err());
    }
}

fn compile(
    surface: ProductSurface,
    session: &PersistedAgentSession,
    request: &PermissionRequest,
    decisions: &[PermissionDecisionItem],
    ready: bool,
) -> Result<Vec<CapabilityGrant>, AgentError> {
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let inventory = vec![CapabilityAvailability {
        provider_id: "desktop.session".into(),
        capability_id: "desktop.session.inspect".into(),
        tool_name: "inspect_desktop_session".into(),
        compiled: true,
        enabled: true,
        connected: true,
        ready,
        reason: None,
    }];
    build_permission_grants(
        session,
        request,
        decisions,
        &PermissionGrantIssuanceContext {
            surface,
            registry: &registry,
            inventory: &inventory,
            readiness_revision: 7,
            now_unix_ms: 1000,
            implicit_fresh_object_refs: &[],
        },
        None,
    )
}

#[test]
fn approved_ui_root_id_matches_resolved_read_on_both_surfaces() {
    assert_ui_read_binding(
        serde_json::json!({"root_id":"session-id","queries":["计算器","Calculator"]}),
    );
}

#[test]
fn ui_wait_uses_one_exact_grant_on_both_surfaces() {
    assert_ui_read_binding(
        serde_json::json!({"element_id":"element","element_only":true,"wait":{"condition":"toggle_is","desired":true}}),
    );
}

fn assert_ui_read_binding(input: serde_json::Value) {
    use crate::chat::{ChatMessage, ToolCall, ToolCallRef};
    use crate::provider_preflight::{ProviderCallSubject, read::ReadCallPreflight};
    let (session, _, _) = decision_fixture();
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let waiting = input.get("wait").is_some();
    let request = fixture_request(
        &ToolCall { id: "request".into(), name: "request_permissions".into(), arguments_json: serde_json::json!({"items":[{"item_id":"inspect","tool_name":"inspect_desktop_ui","exact_input":input,"reason":"Find Calculator"}]}).to_string() },
        &registry, "permission-1".into(), 1, "2026-08-30T00:00:00Z".into(),
    ).unwrap();
    let item = &request.items[0];
    let decisions = vec![PermissionDecisionItem {
        item_id: item.item_id.clone(),
        decision: PermissionItemDecision::Approve {
            resource_scope: item.resource_scope.clone(),
            operation_scope: item.operation_scope.clone(),
            export_destinations: vec![],
            ttl_seconds: 60,
            max_uses: 1,
        },
    }];
    let inventory = vec![CapabilityAvailability {
        provider_id: item.provider_id.clone(),
        capability_id: "desktop.ui.inspect".into(),
        tool_name: item.tool_name.clone(),
        compiled: true,
        enabled: true,
        connected: true,
        ready: true,
        reason: None,
    }];
    let history = vec![
        ChatMessage::agent_tool_calls("observation-call", "", vec![ToolCallRef { id: "observe".into(), name: "inspect_desktop_session".into(), arguments_json: "{}".into() }]),
        ChatMessage::tool_result("observation", "observe", serde_json::json!({"ReadContext":{"DesktopSessionInspect":{"session":{"token":"session-id","snapshot_id":"identity-1","object_kind":"desktop_session","expires_at":""}}}}).to_string()),
    ];
    let original = ReadContextSelection {
        external_issues: Vec::new(),
        external_issue_sources: Vec::new(),
        tool_names: vec![],
        expires_at: None,
        terminal_outputs: Vec::new(),
        object_attachments: vec![],
        live_targets: vec![],
    };
    let destination = DestinationIdentity::Model {
        connection_id: "model".into(),
        connection_revision: 1,
        model_id: "model".into(),
        profile_revision: 1,
    };
    let binding = ObjectReadBinding {
        device_id: &session.device_id,
        original: &original,
        destination: &destination,
        now_unix_ms: 1000,
    };
    for surface in [
        ProductSurface::OssPersonalOwner,
        ProductSurface::ManagerPersonalOwner,
    ] {
        let grants = build_permission_grants(
            &session,
            &request,
            &decisions,
            &PermissionGrantIssuanceContext {
                surface,
                registry: &registry,
                inventory: &inventory,
                readiness_revision: 7,
                now_unix_ms: 1000,
                implicit_fresh_object_refs: &[],
            },
            None,
        )
        .unwrap();
        let subject = ProviderCallSubject {
            actor_id: &session.actor_id,
            run_id: &session.conversation_id,
            input_revision: 1,
            target_device_id: &session.device_id,
            policy_revision: 1,
            readiness_revision: 7,
            now_unix_ms: 1000,
        };
        let mut inputs = vec![input.clone()];
        if waiting {
            assert_eq!(grants[0].use_policy, CapabilityGrantUsePolicy::OneShotExact);
            assert_eq!(grants[0].remaining_uses, 1);
            for (field, value) in [
                ("desired", serde_json::json!(false)),
                ("timeout_ms", serde_json::json!(500)),
            ] {
                let mut changed = input.clone();
                changed["wait"][field] = value;
                inputs.push(changed);
            }
            let mut ordinary = input.clone();
            ordinary.as_object_mut().unwrap().remove("wait");
            inputs.push(ordinary);
        } else {
            let mut changed = input.clone();
            changed["queries"] = serde_json::json!(["another application"]);
            inputs.push(changed);
        }
        for arguments in inputs {
            let changed = arguments != input;
            let call = crate::ui_model_ids::resolve_call(
                &ToolCall {
                    id: "inspect".into(),
                    name: "inspect_desktop_ui".into(),
                    arguments_json: arguments.to_string(),
                },
                &history,
                1000,
            )
            .unwrap();
            let preflight = ReadCallPreflight::build(&registry, surface, &call, &binding).unwrap();
            let result = crate::capability_grant::match_capability_grant(
                &grants[0],
                &preflight.grant_call(&subject).unwrap(),
            );
            assert_eq!(result.is_ok(), !changed);
            if waiting && !changed {
                let mut generic = grants[0].clone();
                generic.use_policy = CapabilityGrantUsePolicy::Reusable;
                generic.canonical_input_digest_sha256 = None;
                assert!(
                    crate::capability_grant::match_capability_grant(
                        &generic,
                        &preflight.grant_call(&subject).unwrap()
                    )
                    .is_err()
                );
            }
        }
    }
}

#[test]
fn oss_and_manager_compile_identical_narrowed_authority_except_surface() {
    let (session, request, decisions) = decision_fixture();
    let original = session.clone();
    let mut oss = compile(
        ProductSurface::OssPersonalOwner,
        &session,
        &request,
        &decisions,
        true,
    )
    .unwrap();
    let manager = compile(
        ProductSurface::ManagerPersonalOwner,
        &session,
        &request,
        &decisions,
        true,
    )
    .unwrap();
    assert_eq!(manager.len(), 1);
    oss[0].surface = ProductSurface::ManagerPersonalOwner;
    assert_eq!(oss, manager);
    assert_eq!(manager[0].actor_id, "owner-1");
    assert_eq!(manager[0].target_device_id, "device-1");
    assert_eq!(manager[0].remaining_uses, 1);
    assert_eq!(manager[0].expires_at_unix_ms, 61_000);
    assert_eq!(
        session.encode_json_for_storage().unwrap(),
        original.encode_json_for_storage().unwrap()
    );
    assert_eq!(request.state, PermissionRequestState::Pending);
}

#[test]
fn compiler_rejects_stale_policy_for_approval_and_denial_on_both_servers() {
    let (mut session, request, decisions) = decision_fixture();
    for surface in [
        ProductSurface::OssPersonalOwner,
        ProductSurface::ManagerPersonalOwner,
    ] {
        for revision in [0, 2, i64::MAX] {
            session.policy_revision = revision;
            let before = session.clone();
            assert!(compile(surface, &session, &request, &decisions, true).is_err());
            let mut denied = decisions.clone();
            denied[0].decision = PermissionItemDecision::Deny;
            assert!(compile(surface, &session, &request, &denied, false).is_err());
            assert_eq!(session, before);
        }
        session.policy_revision = crate::agent_policy::PERSONAL_AGENT_POLICY_REVISION;
        let grants = compile(surface, &session, &request, &decisions, true).unwrap();
        assert_eq!(grants[0].policy_revision, session.policy_revision);
        grants[0].validate().unwrap();
    }
}

#[test]
fn compiler_rejects_incomplete_duplicate_widened_stale_and_unready_decisions() {
    let (mut session, request, mut decisions) = decision_fixture();
    for surface in [
        ProductSurface::OssPersonalOwner,
        ProductSurface::ManagerPersonalOwner,
    ] {
        assert!(compile(surface, &session, &request, &[], true).is_err());
        let duplicate = vec![decisions[0].clone(), decisions[0].clone()];
        assert!(compile(surface, &session, &request, &duplicate, true).is_err());
        assert!(compile(surface, &session, &request, &decisions, false).is_err());
        session.input_revision = 2;
        assert!(compile(surface, &session, &request, &decisions, true).is_err());
        session.input_revision = 1;
    }
    if let PermissionItemDecision::Approve { resource_scope, .. } = &mut decisions[0].decision {
        resource_scope.push("target:other_device".into());
    }
    assert!(
        compile(
            ProductSurface::ManagerPersonalOwner,
            &session,
            &request,
            &decisions,
            true
        )
        .is_err()
    );
}

#[test]
fn a_target_whose_readiness_moved_on_turns_an_owner_approval_into_a_system_refusal() {
    use super::{StaleApprovalTarget, record_outdated_owner_approval};
    use crate::dynamic_run::PermissionDecisionSource;
    let (session, mut request, decisions) = decision_fixture();
    // The request froze revision 6; the device now reports revision 7.
    request.items[0]
        .selected_device_target
        .as_mut()
        .unwrap()
        .readiness_revision = 6;
    for surface in [
        ProductSurface::OssPersonalOwner,
        ProductSurface::ManagerPersonalOwner,
    ] {
        let error = compile(surface, &session, &request, &decisions, true).unwrap_err();
        assert_eq!(error.kind, AgentErrorKind::PermissionDenied);
        assert!(!error.retryable);
        let mut approved = decisions.clone();
        let mut source = PermissionDecisionSource::UserDecision;
        assert!(record_outdated_owner_approval(
            &mut approved,
            &mut source,
            &error
        ));
        assert!(matches!(
            &source,
            PermissionDecisionSource::SystemDecision { reason_code, .. }
                if reason_code == StaleApprovalTarget::STATE_CHANGED_CODE
        ));
    }
}

#[test]
fn denial_creates_no_grant_even_when_provider_is_unready() {
    let (session, request, mut decisions) = decision_fixture();
    decisions[0].decision = PermissionItemDecision::Deny;
    for surface in [
        ProductSurface::OssPersonalOwner,
        ProductSurface::ManagerPersonalOwner,
    ] {
        assert!(
            compile(surface, &session, &request, &decisions, false)
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn exact_external_grant_never_restores_removed_scopes_or_destinations() {
    let (session, mut request, mut decisions) = decision_fixture();
    let canonical = r#"{"query":"test","max_results":1}"#.to_string();
    let digest = format!("{:x}", Sha256::digest(canonical.as_bytes()));
    let item = &mut request.items[0];
    item.selected_device_target = None;
    item.provider_id = "web.search".into();
    item.tool_name = "search_public_web".into();
    item.expected_effect = CapabilityEffect::ExportData;
    item.resource_scope = crate::capability_grant::exact_external_query_resource_scope(&digest);
    item.operation_scope = vec!["search_public_web".into()];
    item.export_destinations = vec![DestinationIdentity::WebResearch {
        connector_id: crate::ai_agent::BRAVE_WEB_SEARCH_CONNECTOR_ID.into(),
    }];
    item.canonical_input_json = Some(canonical);
    item.canonical_input_digest_sha256 = Some(digest);
    decisions[0].decision = PermissionItemDecision::Approve {
        resource_scope: Vec::new(),
        operation_scope: Vec::new(),
        export_destinations: Vec::new(),
        ttl_seconds: 30,
        max_uses: 1,
    };
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let capability = registry
        .provider("web.search")
        .unwrap()
        .capabilities
        .iter()
        .find(|capability| capability.tool_spec.name == "search_public_web")
        .unwrap();
    let inventory = vec![CapabilityAvailability {
        provider_id: item.provider_id.clone(),
        capability_id: capability.wire.capability_id.clone(),
        tool_name: item.tool_name.clone(),
        compiled: true,
        enabled: true,
        connected: true,
        ready: true,
        reason: None,
    }];
    let grants = build_permission_grants(
        &session,
        &request,
        &decisions,
        &PermissionGrantIssuanceContext {
            surface: ProductSurface::OssPersonalOwner,
            registry: &registry,
            inventory: &inventory,
            readiness_revision: 7,
            now_unix_ms: 1000,
            implicit_fresh_object_refs: &[],
        },
        None,
    )
    .unwrap();
    assert_eq!(grants.len(), 1);
    assert!(grants[0].resource_scope.is_empty());
    assert!(grants[0].operation_scope.is_empty());
    assert!(grants[0].export_destinations.is_empty());
}

#[test]
fn readiness_browser_surface_can_back_only_browser_grants() {
    let surface = ObjectRef {
        token: "browser-surface".into(),
        snapshot_id: "browser-connection-1".into(),
        object_kind: ObjectKind::BrowserSurface,
        expires_at: "2026-08-27T12:00:00Z".into(),
    };

    assert!(object_ref_matches_fresh_object_capability(
        desk_agent_protocol::Capability::BrowserPageNavigateConfirmed,
        &surface,
    ));
    assert!(object_ref_matches_fresh_object_capability(
        desk_agent_protocol::Capability::BrowserInputFallbackConfirmed,
        &surface,
    ));
    assert!(!object_ref_matches_fresh_object_capability(
        desk_agent_protocol::Capability::FileMetadataRead,
        &surface,
    ));
}

#[test]
fn renewal_requires_exhausted_or_expired_original_non_revoked_grants() {
    for surface in [
        ProductSurface::OssPersonalOwner,
        ProductSurface::ManagerPersonalOwner,
    ] {
        let (session, mut request, decisions) = decision_fixture();
        let mut grants = compile(surface, &session, &request, &decisions, true).unwrap();
        request.state = PermissionRequestState::Approved;
        assert!(!permission_request_can_renew(
            &session, &request, &grants, 2000
        ));
        grants[0].remaining_uses = 0;
        assert!(permission_request_can_renew(
            &session, &request, &grants, 2000
        ));
        grants[0].remaining_uses = 1;
        assert!(permission_request_can_renew(
            &session, &request, &grants, 61000
        ));
        grants[0].revoked_at_unix_ms = Some(3000);
        assert!(!permission_request_can_renew(
            &session, &request, &grants, 61000
        ));
        grants[0].revoked_at_unix_ms = None;
        request.state = PermissionRequestState::Denied;
        assert!(!permission_request_can_renew(
            &session, &request, &grants, 61000
        ));
        request.state = PermissionRequestState::Approved;
        assert!(!permission_request_can_renew(
            &session,
            &request,
            &[],
            61000
        ));
        grants[0].actor_id = "another-owner".into();
        assert!(!permission_request_can_renew(
            &session, &request, &grants, 61000
        ));
    }
}

#[test]
fn execution_reason_uses_exact_grant_request_item_and_run() {
    let (_, first, _) = decision_fixture();
    let mut second = first.clone();
    second.request_id = "permission-2".into();
    second.items[0].reason = "second operation".into();
    let grant = permission_item_grant_id("run-1", &first, &first.items[0].item_id);
    let expected = first.items[0].reason.clone();
    let requests = vec![second, first];
    assert_eq!(
        permission_reason_for_grant("run-1", &requests, &grant),
        Some(expected.as_str())
    );
    assert_eq!(
        permission_reason_for_grant("other-run", &requests, &grant),
        None
    );
    assert_eq!(
        permission_reason_for_grant("run-1", &requests, "unknown-grant"),
        None
    );
    let mut renewed = requests.clone();
    renewed[1].input_revision += 1;
    assert_eq!(permission_reason_for_grant("run-1", &renewed, &grant), None);
}

#[test]
fn application_scope_is_reusable_but_cannot_cross_actions_apps_or_expiry() {
    use crate::capability_grant::match_capability_grant;
    use crate::provider_preflight::{ProviderCallSubject, UiCallPreflight};
    let (session, _, _) = decision_fixture();
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let app = serde_json::json!({"token":"calendar","snapshot_id":"apps","object_kind":"application","expires_at":"2026-09-11T03:10:00Z"});
    let planning = crate::chat::ToolCall { id:"request".into(), name:crate::permission_tools::REQUEST_CAPABILITY_GRANTS_TOOL_NAME.into(), arguments_json:serde_json::json!({"items":[{"item_id":"calendar", "tool_name":"execute_ui_actions", "application_scope":{"application":app,"actions":["invoke","set_value"]}, "suggested_ttl_seconds":900,"suggested_max_uses":12,"reason":"Create the meeting"}]}).to_string() };
    let request = fixture_request(
        &planning,
        &registry,
        "permission-app".into(),
        1,
        "2026-09-11T03:09:00Z".into(),
    )
    .unwrap();
    let item = &request.items[0];
    assert_eq!(item.suggested_max_uses, 12);
    let inventory = vec![CapabilityAvailability {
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
    }];
    let decisions = vec![PermissionDecisionItem {
        item_id: item.item_id.clone(),
        decision: PermissionItemDecision::Approve {
            resource_scope: item.resource_scope.clone(),
            operation_scope: vec!["ui:set_value".into()],
            export_destinations: vec![],
            ttl_seconds: 120,
            max_uses: 8,
        },
    }];
    let now = desk_utils::datetime::parse_rfc3339("2026-09-11T03:09:00Z")
        .map(desk_utils::datetime::unix_millis)
        .unwrap() as u64;
    for surface in [
        ProductSurface::OssPersonalOwner,
        ProductSurface::ManagerPersonalOwner,
    ] {
        let context = PermissionGrantIssuanceContext {
            surface,
            registry: &registry,
            inventory: &inventory,
            readiness_revision: 7,
            now_unix_ms: now,
            implicit_fresh_object_refs: &[],
        };
        let grant = build_permission_grants(&session, &request, &decisions, &context, None)
            .unwrap()
            .remove(0);
        assert_eq!(grant.use_policy, CapabilityGrantUsePolicy::Reusable);
        assert_eq!(grant.remaining_uses, 8);
        assert_eq!(grant.expires_at_unix_ms, now + 120_000);
        assert!(grant.canonical_input_digest_sha256.is_none());
        // A persisted exact UI grant cannot be re-advertised by a later turn.
        let mut old_grant = grant.clone();
        old_grant.canonical_input_digest_sha256 = item.canonical_input_digest_sha256.clone();
        let mut approved = request.clone();
        approved.state = crate::dynamic_run::PermissionRequestState::Approved;
        assert!(
            crate::permission_tools::active_exact_authorized_tool_names(
                &[old_grant],
                &[approved],
                now,
                session.input_revision,
                7
            )
            .is_empty()
        );
        let mut input = serde_json::json!({"application":app,"target":{"token":"date-control","snapshot_id":"ui","object_kind":"ui_element","expires_at":"2026-09-11T03:10:00Z"},"action":{"kind":"set_value","params":{"value":"09:00"}}});
        let call = |input: &serde_json::Value| crate::chat::ToolCall {
            id: "call".into(),
            name: item.tool_name.clone(),
            arguments_json: input.to_string(),
        };
        let subject = ProviderCallSubject {
            actor_id: &session.actor_id,
            run_id: &session.conversation_id,
            input_revision: 99,
            target_device_id: &session.device_id,
            policy_revision: session.policy_revision,
            readiness_revision: 7,
            now_unix_ms: now + 1000,
        };
        let preflight =
            UiCallPreflight::build(&registry, surface, &call(&input), now + 1000).unwrap();
        assert!(match_capability_grant(&grant, &preflight.grant_call(&subject).unwrap()).is_ok());
        input["target"]["token"] = serde_json::json!("another-calendar-control");
        let other = UiCallPreflight::build(&registry, surface, &call(&input), now + 1000).unwrap();
        assert!(match_capability_grant(&grant, &other.grant_call(&subject).unwrap()).is_ok());
        input["application"]["token"] = serde_json::json!("other-app");
        let other = UiCallPreflight::build(&registry, surface, &call(&input), now + 1000).unwrap();
        assert!(match_capability_grant(&grant, &other.grant_call(&subject).unwrap()).is_err());
        input["application"] = app.clone();
        input["action"] = serde_json::json!({"kind":"invoke"});
        let other = UiCallPreflight::build(&registry, surface, &call(&input), now + 1000).unwrap();
        assert!(match_capability_grant(&grant, &other.grant_call(&subject).unwrap()).is_err());
        input["action"] = serde_json::json!({"kind":"set_value","params":{"value":"meeting"}});
        let later =
            UiCallPreflight::build(&registry, surface, &call(&input), now + 60_000).unwrap();
        let still_authorized = ProviderCallSubject {
            now_unix_ms: now + 60_000,
            ..subject
        };
        assert!(
            match_capability_grant(&grant, &later.grant_call(&still_authorized).unwrap()).is_ok()
        );
        let expired_grant = ProviderCallSubject {
            now_unix_ms: now + 120_000,
            ..still_authorized
        };
        assert!(
            match_capability_grant(&grant, &later.grant_call(&expired_grant).unwrap()).is_err()
        );
    }
}

#[test]
fn scroll_approval_keeps_semantic_and_background_authority_separate() {
    use crate::capability_grant::match_capability_grant;
    use crate::provider_preflight::{ProviderCallSubject, UiCallPreflight};
    let (session, _, _) = decision_fixture();
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let app = serde_json::json!({"token":"app","snapshot_id":"apps","object_kind":"application","expires_at":"2026-09-11T03:10:00Z"});
    let now = desk_utils::datetime::parse_rfc3339("2026-09-11T03:09:00Z")
        .map(desk_utils::datetime::unix_millis)
        .unwrap() as u64;
    for surface in [
        ProductSurface::OssPersonalOwner,
        ProductSurface::ManagerPersonalOwner,
    ] {
        for tool in ["execute_ui_actions", "send_background_input"] {
            let planning = crate::chat::ToolCall {id:"request".into(),name:crate::permission_tools::REQUEST_CAPABILITY_GRANTS_TOOL_NAME.into(),arguments_json:serde_json::json!({"items":[{"item_id":"scroll","tool_name":tool,"application_scope":{"application":app,"actions":["scroll"]},"suggested_ttl_seconds":60,"suggested_max_uses":2,"reason":"Scroll requested content"}]}).to_string()};
            let request = fixture_request(
                &planning,
                &registry,
                "request".into(),
                1,
                "2026-09-11T03:09:00Z".into(),
            )
            .unwrap();
            let item = &request.items[0];
            let expected = if tool == "execute_ui_actions" {
                "ui:scroll"
            } else {
                "background_input:scroll"
            };
            assert_eq!(item.operation_scope, vec![expected]);
            let inventory = vec![CapabilityAvailability {
                provider_id: item.provider_id.clone(),
                capability_id: registry
                    .capability_for_tool(tool)
                    .unwrap()
                    .wire
                    .capability_id
                    .clone(),
                tool_name: tool.into(),
                compiled: true,
                enabled: true,
                connected: true,
                ready: true,
                reason: None,
            }];
            let mut decisions = vec![PermissionDecisionItem {
                item_id: item.item_id.clone(),
                decision: PermissionItemDecision::Approve {
                    resource_scope: item.resource_scope.clone(),
                    operation_scope: item.operation_scope.clone(),
                    export_destinations: vec![],
                    ttl_seconds: 60,
                    max_uses: 2,
                },
            }];
            let context = PermissionGrantIssuanceContext {
                surface,
                registry: &registry,
                inventory: &inventory,
                readiness_revision: 7,
                now_unix_ms: now,
                implicit_fresh_object_refs: &[],
            };
            let grant = build_permission_grants(&session, &request, &decisions, &context, None)
                .unwrap()
                .remove(0);
            let call = crate::chat::ToolCall {id:"call".into(),name:"execute_ui_actions".into(),arguments_json:serde_json::json!({"application":app,"target":{"token":"list","snapshot_id":"ui","object_kind":"ui_element","expires_at":"2026-09-11T03:10:00Z"},"action":{"kind":"scroll","params":{"horizontal":0,"vertical":2}}}).to_string()};
            let preflight = UiCallPreflight::build(&registry, surface, &call, now).unwrap();
            let subject = ProviderCallSubject {
                actor_id: &session.actor_id,
                run_id: &session.conversation_id,
                input_revision: session.input_revision,
                target_device_id: &session.device_id,
                policy_revision: session.policy_revision,
                readiness_revision: 7,
                now_unix_ms: now,
            };
            assert_eq!(
                match_capability_grant(&grant, &preflight.grant_call(&subject).unwrap()).is_ok(),
                tool == "execute_ui_actions"
            );
            if let PermissionItemDecision::Approve {
                operation_scope, ..
            } = &mut decisions[0].decision
            {
                *operation_scope = vec![if tool == "execute_ui_actions" {
                    "background_input:scroll".into()
                } else {
                    "ui:scroll".into()
                }];
            }
            assert!(
                build_permission_grants(&session, &request, &decisions, &context, None).is_err()
            );
        }
    }
}

#[test]
fn background_scope_is_reusable_but_cannot_cross_actions_apps_or_expiry() {
    use crate::capability_grant::match_capability_grant;
    use crate::provider_preflight::{BackgroundInputCallPreflight, ProviderCallSubject};
    let (session, _, _) = decision_fixture();
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let app = serde_json::json!({"token":"calendar","snapshot_id":"apps","object_kind":"application","expires_at":"2026-09-11T03:10:00Z"});
    let planning = crate::chat::ToolCall { id:"request".into(), name:crate::permission_tools::REQUEST_CAPABILITY_GRANTS_TOOL_NAME.into(), arguments_json:serde_json::json!({"items":[{"item_id":"calendar", "tool_name":"send_background_input", "application_scope":{"application":app,"actions":["key_press","type_text"]}, "suggested_ttl_seconds":900,"suggested_max_uses":12,"reason":"Create the meeting"}]}).to_string() };
    let request = fixture_request(
        &planning,
        &registry,
        "permission-app".into(),
        1,
        "2026-09-11T03:09:00Z".into(),
    )
    .unwrap();
    let item = &request.items[0];
    assert_eq!(item.suggested_max_uses, 12);
    let inventory = vec![CapabilityAvailability {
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
    }];
    let decisions = vec![PermissionDecisionItem {
        item_id: item.item_id.clone(),
        decision: PermissionItemDecision::Approve {
            resource_scope: item.resource_scope.clone(),
            operation_scope: vec!["background_input:type_text".into()],
            export_destinations: vec![],
            ttl_seconds: 120,
            max_uses: 8,
        },
    }];
    let now = desk_utils::datetime::parse_rfc3339("2026-09-11T03:09:00Z")
        .map(desk_utils::datetime::unix_millis)
        .unwrap() as u64;
    for surface in [
        ProductSurface::OssPersonalOwner,
        ProductSurface::ManagerPersonalOwner,
    ] {
        let context = PermissionGrantIssuanceContext {
            surface,
            registry: &registry,
            inventory: &inventory,
            readiness_revision: 7,
            now_unix_ms: now,
            implicit_fresh_object_refs: &[],
        };
        let grant = build_permission_grants(&session, &request, &decisions, &context, None)
            .unwrap()
            .remove(0);
        assert_eq!(grant.use_policy, CapabilityGrantUsePolicy::Reusable);
        assert_eq!(grant.remaining_uses, 8);
        assert_eq!(grant.expires_at_unix_ms, now + 120_000);
        assert!(grant.canonical_input_digest_sha256.is_none());
        // A persisted exact UI grant cannot be re-advertised by a later turn.
        let mut old_grant = grant.clone();
        old_grant.canonical_input_digest_sha256 = item.canonical_input_digest_sha256.clone();
        let mut approved = request.clone();
        approved.state = crate::dynamic_run::PermissionRequestState::Approved;
        assert!(
            crate::permission_tools::active_exact_authorized_tool_names(
                &[old_grant],
                &[approved],
                now,
                session.input_revision,
                7
            )
            .is_empty()
        );
        let mut input = serde_json::json!({"application":app,"target":{"token":"date-control","snapshot_id":"ui","object_kind":"window","expires_at":"2026-09-11T03:10:00Z"},"action":{"kind":"type_text","text":"09:00"}});
        let call = |input: &serde_json::Value| crate::chat::ToolCall {
            id: "call".into(),
            name: item.tool_name.clone(),
            arguments_json: input.to_string(),
        };
        let subject = ProviderCallSubject {
            actor_id: &session.actor_id,
            run_id: &session.conversation_id,
            input_revision: 99,
            target_device_id: &session.device_id,
            policy_revision: session.policy_revision,
            readiness_revision: 7,
            now_unix_ms: now + 1000,
        };
        let preflight =
            BackgroundInputCallPreflight::build(&registry, surface, &call(&input), now + 1000)
                .unwrap();
        assert!(match_capability_grant(&grant, &preflight.grant_call(&subject).unwrap()).is_ok());
        input["target"]["token"] = serde_json::json!("another-calendar-control");
        let other =
            BackgroundInputCallPreflight::build(&registry, surface, &call(&input), now + 1000)
                .unwrap();
        assert!(match_capability_grant(&grant, &other.grant_call(&subject).unwrap()).is_ok());
        input["application"]["token"] = serde_json::json!("other-app");
        let other =
            BackgroundInputCallPreflight::build(&registry, surface, &call(&input), now + 1000)
                .unwrap();
        assert!(match_capability_grant(&grant, &other.grant_call(&subject).unwrap()).is_err());
        input["application"] = app.clone();
        input["action"] = serde_json::json!({"kind":"key_press","key":"Enter"});
        let other =
            BackgroundInputCallPreflight::build(&registry, surface, &call(&input), now + 1000)
                .unwrap();
        assert!(match_capability_grant(&grant, &other.grant_call(&subject).unwrap()).is_err());
        input["action"] = serde_json::json!({"kind":"type_text","text":"meeting"});
        let later =
            BackgroundInputCallPreflight::build(&registry, surface, &call(&input), now + 60_000)
                .unwrap();
        let still_authorized = ProviderCallSubject {
            now_unix_ms: now + 60_000,
            ..subject
        };
        assert!(
            match_capability_grant(&grant, &later.grant_call(&still_authorized).unwrap()).is_ok()
        );
        let expired_grant = ProviderCallSubject {
            now_unix_ms: now + 120_000,
            ..still_authorized
        };
        assert!(
            match_capability_grant(&grant, &later.grant_call(&expired_grant).unwrap()).is_err()
        );
    }
}

#[test]
fn conversion_permission_freezes_source_and_directory_for_manual_and_ai_on_both_hosts() {
    use crate::chat::{ChatMessage, ToolCall, ToolCallRef};
    use crate::file_scope::{DirectoryConsentSource, DirectoryProposal};
    use crate::provider_preflight::{ArtifactCallPreflight, ProviderCallSubject};
    use desk_agent_protocol::computer_use::{
        DirectoryEntryProjection, FileMetadataInspectOutput, FileMetadataProjection, ObjectKind,
        ObjectRef,
    };
    use desk_agent_protocol::{OperationOutput, ReadContextOutput};
    const NOW: u64 = 1_800_000_000_000;
    let registry = crate::ai_agent::ai_agent_provider_registry();
    for surface in [
        ProductSurface::OssPersonalOwner,
        ProductSurface::ManagerPersonalOwner,
    ] {
        let (mut session, _, _) = decision_fixture();
        session.adopt_client_metadata(Some("client"), AgentSessionSurface::AiAgent);
        session.policy_revision = crate::agent_policy::PERSONAL_AGENT_POLICY_REVISION;
        session.conversation.push(
            crate::model_message_labels::model_bound_user_message(
                "owner-requirement".into(),
                "Convert the selected file".into(),
                desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                    connection_id: "test".into(),
                    connection_revision: 1,
                    model_id: "test".into(),
                    profile_revision: 1,
                },
            )
            .unwrap(),
        );
        let subject = session
            .file_scope_subject(
                &session.actor_id,
                &session.device_id,
                &session.conversation_id,
            )
            .unwrap();
        let expires = |milliseconds: u64| {
            desk_utils::datetime::rfc3339(
                jiff::Timestamp::from_millisecond(milliseconds as i64).unwrap(),
            )
        };
        let directory = ObjectRef {
            token: "directory-object".into(),
            snapshot_id: "directory-snapshot".into(),
            object_kind: ObjectKind::Directory,
            expires_at: expires(NOW + 120000),
        };
        session
            .file_scope
            .propose(
                &subject,
                0,
                DirectoryProposal {
                    source_directory_handle: None,
                    request_id: "directory".into(),
                    requested_path: "/private/tmp/conversion-test".into(),
                    canonical_path: "/private/tmp/conversion-test".into(),
                    purpose: "Save the requested conversion".into(),
                    source: DirectoryConsentSource::OwnerSelection,
                    directory: directory.clone(),
                },
                NOW,
            )
            .unwrap();
        session
            .file_scope
            .decide(&subject, 1, "directory", true, NOW)
            .unwrap();
        let output = OperationOutput::ReadContext(ReadContextOutput::FileMetadataInspect(
            FileMetadataInspectOutput {
                snapshot_id: directory.snapshot_id.clone(),
                entries: vec![FileMetadataProjection {
                    object_ref: directory.clone(),
                    display_name: "source".into(),
                    is_directory: true,
                    byte_len: None,
                    modified_at: None,
                }],
                directory_entries: vec![DirectoryEntryProjection {
                    parent_snapshot_id: directory.snapshot_id,
                    display_name: "notes.md".into(),
                    exact_name: Some("notes.md".into()),
                    relative_path: None,
                    is_directory: false,
                    byte_len: Some(4),
                    modified_at: None,
                    object_ref: Some(ObjectRef {
                        token: "file-object".into(),
                        snapshot_id: "file-snapshot".into(),
                        object_kind: ObjectKind::File,
                        expires_at: expires(NOW + 30000),
                    }),
                }],
                pagination_id: None,
                truncated: false,
                next_cursor: None,
                pagination_consistency: None,
            },
        ));
        let text = serde_json::to_string(&output).unwrap();
        let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
        let source_descriptor = registry.capability_for_tool("inspect_files").unwrap();
        let source_provider = registry
            .provider_for_capability(&source_descriptor.wire.capability_id)
            .unwrap();
        let mut receipt = ChatMessage::tool_result("source-receipt", "source-read", &text);
        receipt.data_envelope = Some(DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: "source-envelope".into(),
            content: ContentRef::ImmutableBlob {
                blob_id: "source-blob".into(),
                sha256: digest.clone(),
                size_bytes: text.len() as u64,
                media_type: "application/json".into(),
            },
            provenance: DataProvenance {
                source_provider_id: source_provider.wire.provider_id.clone(),
                source_tool_name: "inspect_files".into(),
                source_object_id: Some("source-read".into()),
                source_envelope_ids: vec![],
            },
            sensitivity: Sensitivity::Sensitive,
            allowed_destinations: vec![],
            retention: RetentionBoundary {
                expires_at_unix_ms: Some(NOW + 30000),
                delete_with_run: true,
            },
        });
        session.conversation.push(ChatMessage::agent_tool_calls(
            "source-call",
            "",
            vec![ToolCallRef {
                id: "source-read".into(),
                name: "inspect_files".into(),
                arguments_json: r#"{"directory_request_id":"directory"}"#.into(),
            }],
        ));
        session.conversation.push(receipt);
        let arguments = serde_json::json!({"directory_request_id":"directory", "source":{"kind":"directory_entry","file_result_call_id":"source-read","entry_name":"notes.md"}, "output_name":"converted.pdf", "conversion":{"kind":"markdown_to_pdf"}});
        let operation = ToolCall {
            id: "convert".into(),
            name: "convert_document".into(),
            arguments_json: arguments.to_string(),
        };
        let planning = ToolCall { id: "permission-call".into(), name: crate::permission_tools::REQUEST_CAPABILITY_GRANTS_TOOL_NAME.into(),
            arguments_json: serde_json::json!({"items":[{"item_id":"convert", "tool_name":"convert_document", "exact_input":arguments, "reason":"Convert the requested file", "suggested_ttl_seconds":60, "suggested_max_uses":1}]}).to_string() };
        let mut request = fixture_request(
            &planning,
            &registry,
            "permission-convert".into(),
            session.input_revision,
            expires(NOW),
        )
        .unwrap();
        bind_fixture_device(&mut request, 1);
        crate::permission_tools::bind_artifact_request(
            &mut request,
            &session,
            &registry,
            surface,
            NOW,
        )
        .unwrap();
        let item = &request.items[0];
        assert_eq!(item.resource_scope.len(), 2);
        let decisions = vec![PermissionDecisionItem {
            item_id: item.item_id.clone(),
            decision: PermissionItemDecision::Approve {
                resource_scope: item.resource_scope.clone(),
                operation_scope: item.operation_scope.clone(),
                export_destinations: vec![],
                ttl_seconds: 60,
                max_uses: 1,
            },
        }];
        let descriptor = registry.capability_for_tool("convert_document").unwrap();
        let inventory = vec![CapabilityAvailability {
            provider_id: item.provider_id.clone(),
            capability_id: descriptor.wire.capability_id.clone(),
            tool_name: "convert_document".into(),
            compiled: true,
            enabled: true,
            connected: true,
            ready: true,
            reason: None,
        }];
        let context = PermissionGrantIssuanceContext {
            surface,
            registry: &registry,
            inventory: &inventory,
            readiness_revision: 1,
            now_unix_ms: NOW,
            implicit_fresh_object_refs: &[],
        };
        let mut grants =
            build_permission_grants(&session, &request, &decisions, &context, None).unwrap();
        assert_eq!(grants[0].expires_at_unix_ms, NOW + 30000);
        let preflight =
            ArtifactCallPreflight::from_session(&registry, surface, &session, &operation, NOW)
                .unwrap();
        let subject = ProviderCallSubject {
            actor_id: &session.actor_id,
            run_id: &session.conversation_id,
            input_revision: session.input_revision,
            target_device_id: &session.device_id,
            policy_revision: session.policy_revision,
            readiness_revision: 1,
            now_unix_ms: NOW,
        };
        let authority = preflight.grant_call(&subject).unwrap();
        crate::capability_grant::match_capability_grant(&grants[0], &authority).unwrap();
        let delegation = crate::approval_delegation::ApprovalDelegation::new(
            "delegation".into(),
            session.conversation_id.clone(),
            session.actor_id.clone(),
            session.device_id.clone(),
            "owner-open".into(),
            NOW,
        )
        .unwrap();
        let event = crate::dynamic_run::PermissionDecidedEvent {
            event: crate::dynamic_run::AgentRunEvent {
                schema_version: crate::dynamic_run::AGENT_RUN_EVENT_SCHEMA_VERSION,
                event_id: "decision".into(),
                run_id: session.conversation_id.clone(),
                event_seq: 1,
                input_revision: session.input_revision,
                kind: crate::dynamic_run::AgentRunEventKind::PermissionDecided,
                correlation_id: Some(request.request_id.clone()),
                source_envelope_ids: vec![],
                result_envelope_ids: vec![],
                created_at: expires(NOW),
            },
            request_id: request.request_id.clone(),
            request_input_revision: session.input_revision,
            resulting_state: PermissionRequestState::Approved,
            items: decisions,
            decision_source: crate::dynamic_run::PermissionDecisionSource::AutomaticReview {
                failures: vec![],
                delegation_id: delegation.delegation_id.clone(),
                delegation_revision: delegation.revision,
                reviews: vec![crate::dynamic_run::AiPermissionDecisionEvidence {
                    item_id: item.item_id.clone(),
                    candidate_id: "candidate".into(),
                    candidate_expires_at_unix_ms: NOW + 25000,
                    model_config_revision: 1,
                    reason_code: "within_scope".into(),
                    reason: "Exact source and destination".into(),
                    provenance: None,
                }],
                goal_binding: None,
            },
        };
        bind_ai_permission_grants(
            &session,
            &request,
            &event,
            &delegation,
            None,
            NOW,
            &mut grants,
        )
        .unwrap();
        let CapabilityGrantIssuer::AiApproval(parent) = &grants[0].issued_by else {
            panic!("review provenance is required")
        };
        crate::capability_grant::match_ai_capability_grant(&grants[0], &authority, parent).unwrap();
        assert_eq!(grants[0].expires_at_unix_ms, NOW + 25000);
        let mut changed = session.clone();
        changed.conversation.last_mut().unwrap().text.push(' ');
        assert!(
            ArtifactCallPreflight::from_session(&registry, surface, &changed, &operation, NOW)
                .is_err()
        );
    }
}

#[test]
fn automatic_grant_failure_keeps_transient_and_internal_errors_retryable() {
    let (_, _, original) = decision_fixture();
    for (kind, retryable) in [
        (AgentErrorKind::PermissionDenied, true),
        (AgentErrorKind::Internal, false),
    ] {
        let mut source = crate::dynamic_run::PermissionDecisionSource::AutomaticReview {
            delegation_id: "review".into(),
            delegation_revision: 1,
            reviews: vec![],
            failures: vec![],
            goal_binding: None,
        };
        let before = source.clone();
        let mut decisions = original.clone();
        let error = AgentError {
            kind,
            message: "unavailable".into(),
            retryable,
            safe_for_model: false,
            error_code: None,
        };
        assert!(!apply_automatic_grant_failure(
            &mut decisions,
            &mut source,
            &error
        ));
        assert_eq!(decisions, original);
        assert_eq!(source, before);
    }
}

#[test]
fn a_request_is_stale_when_its_device_reconnected_or_changed_state() {
    use super::{CurrentApprovalTarget, StaleApprovalTarget, stale_approval_target};
    let (_, read, _) = decision_fixture();
    let current = |connection_id, readiness| {
        Some(CurrentApprovalTarget {
            connection_id,
            readiness,
        })
    };
    // The read card froze connection "host" at readiness revision 7.
    assert_eq!(
        stale_approval_target(&read, current("host", Some((7, "s")))),
        None
    );
    assert_eq!(stale_approval_target(&read, current("host", None)), None);
    assert_eq!(
        stale_approval_target(&read, None),
        Some(StaleApprovalTarget::Reconnected)
    );
    assert_eq!(
        stale_approval_target(&read, current("host-2", Some((7, "s")))),
        Some(StaleApprovalTarget::Reconnected)
    );
    assert_eq!(
        stale_approval_target(&read, current("host", Some((8, "s")))),
        Some(StaleApprovalTarget::StateChanged)
    );

    // A command card froze "host:session-1"; a restarted worker on the same
    // connection has a new incarnation.
    let mut canonical = serde_json::json!({"shell":"bash","command":"ls","timeout_ms":1000});
    crate::model_input::fill_versions(crate::command_confirmation::COMMAND_TOOL, &mut canonical);
    let canonical = canonical.to_string();
    let confirmation = crate::command_confirmation::test_policy()
        .prepare(&canonical, 1)
        .unwrap();
    let mut command = read.clone();
    command.items[0].selected_device_target = None;
    command.items[0].tool_name = crate::command_confirmation::COMMAND_TOOL.into();
    command.items[0].command_confirmation = Some(confirmation);
    assert_eq!(
        stale_approval_target(&command, current("host", Some((99, "session-1")))),
        None
    );
    assert_eq!(
        stale_approval_target(&command, current("host", Some((7, "session-2")))),
        Some(StaleApprovalTarget::Reconnected)
    );
}

#[test]
fn only_an_owners_approval_of_a_stale_request_becomes_a_system_refusal() {
    use super::{StaleApprovalTarget, record_stale_target_decision};
    use crate::dynamic_run::PermissionDecisionSource;
    let (_, _, mut approved) = decision_fixture();
    let mut source = PermissionDecisionSource::UserDecision;
    assert!(record_stale_target_decision(
        &mut approved,
        &mut source,
        StaleApprovalTarget::StateChanged
    ));
    assert!(
        approved
            .iter()
            .all(|item| item.decision == PermissionItemDecision::Deny)
    );
    assert!(matches!(
        &source,
        PermissionDecisionSource::SystemDecision { reason_code, reason }
            if reason_code == StaleApprovalTarget::STATE_CHANGED_CODE
                && reason.contains("Request it again")
    ));
    assert_eq!(
        crate::approval_review::system_review_outcome(StaleApprovalTarget::STATE_CHANGED_CODE),
        "superseded"
    );

    let mut refused = approved.clone();
    let mut source = PermissionDecisionSource::UserDecision;
    assert!(!record_stale_target_decision(
        &mut refused,
        &mut source,
        StaleApprovalTarget::Reconnected
    ));
    assert!(matches!(source, PermissionDecisionSource::UserDecision));
}

#[test]
fn only_a_non_retryable_policy_refusal_turns_an_owner_approval_into_a_system_refusal() {
    use super::{StaleApprovalTarget, record_outdated_owner_approval};
    use crate::dynamic_run::PermissionDecisionSource;
    let failure = |kind, retryable| AgentError {
        kind,
        message: "the command plan, target or policy changed; request permission again".into(),
        retryable,
        safe_for_model: true,
        error_code: None,
    };

    let (_, _, mut approved) = decision_fixture();
    let mut source = PermissionDecisionSource::UserDecision;
    assert!(record_outdated_owner_approval(
        &mut approved,
        &mut source,
        &failure(AgentErrorKind::PermissionDenied, false)
    ));
    assert!(
        approved
            .iter()
            .all(|item| item.decision == PermissionItemDecision::Deny)
    );
    assert!(matches!(
        &source,
        PermissionDecisionSource::SystemDecision { reason_code, .. }
            if reason_code == StaleApprovalTarget::STATE_CHANGED_CODE
    ));

    // Any other failure stays the caller's error and leaves the decision alone.
    for error in [
        failure(AgentErrorKind::Internal, false),
        failure(AgentErrorKind::PermissionDenied, true),
    ] {
        let (_, _, mut approved) = decision_fixture();
        let mut source = PermissionDecisionSource::UserDecision;
        assert!(!record_outdated_owner_approval(
            &mut approved,
            &mut source,
            &error
        ));
        assert!(matches!(source, PermissionDecisionSource::UserDecision));
        assert!(
            approved
                .iter()
                .all(|item| matches!(item.decision, PermissionItemDecision::Approve { .. }))
        );
    }
}

#[test]
fn tool_authorization_is_bound_to_the_consumed_item_in_a_mixed_batch() {
    use crate::dynamic_run::{
        PermissionDecisionActor as Actor, PermissionDecisionProjection, PermissionItemDisposition,
    };
    use desk_agent_protocol::agent_event::ToolAuthority;
    let (mut session, mut request, decisions) = decision_fixture();
    let mut grant = compile(
        ProductSurface::OssPersonalOwner,
        &session,
        &request,
        &decisions,
        true,
    )
    .unwrap()
    .remove(0);
    let mut another = request.items[0].clone();
    another.item_id = "other".into();
    request.items.push(another);
    let mut second = request.clone();
    second.request_id = "newer".into();
    let item = |id: &str, actor| PermissionItemDisposition {
        item_id: id.into(),
        approved: true,
        actor,
        reason_code: None,
    };
    session.permission_decisions = vec![
        PermissionDecisionProjection {
            request_id: request.request_id.clone(),
            input_revision: 1,
            actor: Actor::Mixed,
            items: vec![
                item("other", Actor::Owner),
                item("inspect", Actor::AiApproval),
            ],
        },
        PermissionDecisionProjection {
            request_id: second.request_id.clone(),
            input_revision: 1,
            actor: Actor::Owner,
            items: vec![item("inspect", Actor::Owner)],
        },
    ];
    session.permission_requests = vec![request.clone(), second];
    let shown = tool_authorization(&session, &grant, true).unwrap();
    assert_eq!(shown.authority, ToolAuthority::AiApproval);
    assert!(shown.concrete_call_reviewed);
    grant.grant_id = permission_item_grant_id(&grant.run_id, &request, "other");
    assert_eq!(
        tool_authorization(&session, &grant, false)
            .unwrap()
            .authority,
        ToolAuthority::OwnerApproval
    );
    session.permission_decisions[0].items[0].approved = false;
    session.permission_decisions[0].items[0].actor = Actor::System;
    assert_eq!(tool_authorization(&session, &grant, false), None);
    grant.issued_by = CapabilityGrantIssuer::ApprovalExemption(
        desk_agent_protocol::exec::ApprovalExemption::CommandTemplate,
    );
    assert_eq!(
        tool_authorization(&session, &grant, false)
            .unwrap()
            .authority,
        ToolAuthority::CommandTemplate
    );
    grant.issued_by = CapabilityGrantIssuer::PolicyAuto;
    assert_eq!(
        tool_authorization(&session, &grant, false)
            .unwrap()
            .authority,
        ToolAuthority::PolicyAuto
    );
}
