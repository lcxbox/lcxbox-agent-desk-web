use super::*;
use desk_agent_protocol::computer_use::{
    COMPUTER_USE_SCHEMA_VERSION, ComputerUseAdapterKind, ComputerUseAdapterRef,
    ComputerUseCapabilityReadiness, ComputerUseContextReference,
};

const TOOLS: [&str; 3] = [
    "inspect_live_document",
    "inspect_live_presentation",
    "inspect_live_spreadsheet",
];

fn readiness() -> ComputerUseReadiness {
    ComputerUseReadiness {
        schema_version: COMPUTER_USE_SCHEMA_VERSION,
        revision: 1,
        observed_at: "2026-08-31T00:00:00Z".into(),
        expires_at: "2026-08-31T00:01:00Z".into(),
        server_api_version: 1,
        os: "macos".into(),
        interactive_user_home: None,
        interactive_session_incarnation: "worker-1".into(),
        local_ceiling_revision: 1,
        unattended_command_execution: false,
        exec_sandbox: desk_agent_protocol::exec::ExecSandboxSupport::Supported,
        exec_identity: desk_agent_protocol::exec::ExecIdentity {
            elevated: false,
            system: false,
            root: false,
        },
        capabilities: TOOLS
            .iter()
            .map(|name| ComputerUseCapabilityReadiness {
                capability: target_kind(name).unwrap().0,
                adapter: ComputerUseAdapterRef {
                    kind: match *name {
                        "inspect_live_document" => ComputerUseAdapterKind::IworkPages,
                        "inspect_live_spreadsheet" => ComputerUseAdapterKind::IworkNumbers,
                        _ => ComputerUseAdapterKind::IworkKeynote,
                    },
                    version: crate::ai_agent::IWORK_ADAPTER_VERSION.into(),
                },
                supported: true,
                ready: true,
                reason: None,
            })
            .collect(),
        context_references: TOOLS
            .iter()
            .map(|name| ComputerUseContextReference {
                capability: target_kind(name).unwrap().0,
                object_ref: ObjectRef {
                    token: format!("token-{name}"),
                    snapshot_id: "snapshot-1".into(),
                    object_kind: target_kind(name).unwrap().1,
                    expires_at: "2026-08-31T00:02:00Z".into(),
                },
            })
            .collect(),
    }
}

fn now() -> u64 {
    millis("2026-08-31T00:00:01Z").unwrap()
}

fn selection(names: &[&str]) -> ReadContextSelection {
    ReadContextSelection {
        external_issues: Vec::new(),
        external_issue_sources: Vec::new(),
        tool_names: names.iter().map(|s| (*s).into()).collect(),
        expires_at: None,
        terminal_outputs: Vec::new(),
        object_attachments: vec![],
        live_targets: vec![],
    }
}

fn captured() -> ReadContextSelection {
    let mut selection = selection(&TOOLS);
    selection.live_targets = capture(&selection, "device", Some(&readiness()), now()).unwrap();
    selection
}

#[test]
fn captures_only_exposed_live_reads_and_never_batch_file_targets() {
    assert!(
        capture(
            &selection(&["inspect_live_document", "inspect_document_file"]),
            "device",
            Some(&readiness()),
            now()
        )
        .is_err()
    );
    let mut input = selection(&["inspect_live_document"]);
    input.live_targets = capture(&input, "device", Some(&readiness()), now()).unwrap();
    assert_eq!(input.live_targets.len(), 1);
    assert_eq!(input.live_targets[0].tool_name, "inspect_live_document");
    assert_eq!(
        input.live_targets[0].object_ref,
        readiness().context_references[0].object_ref
    );
    assert!(
        capture(&selection(&["read_system_info"]), "device", None, now())
            .unwrap()
            .is_empty()
    );
    assert!(
        capture(
            &selection(&["inspect_live_document"]),
            "device",
            None,
            now()
        )
        .is_err()
    );
    assert_eq!(captured().live_targets.len(), 3);
}

#[test]
fn the_same_live_tool_keeps_separate_device_targets_and_readiness() {
    let mut original = selection(&["inspect_live_document"]);
    let first = readiness();
    let mut second = first.clone();
    second.interactive_session_incarnation = "worker-b".into();
    for reference in &mut second.context_references {
        reference.object_ref.token = "device-b-object".into();
    }
    let a = capture(&original, "device-a", Some(&first), now()).unwrap();
    let b = capture(&original, "device-b", Some(&second), now()).unwrap();
    original.live_targets.extend(a.clone());
    original.live_targets.extend(b.clone());
    assert_eq!(
        target(&original, "device-a", "inspect_live_document", now()).unwrap(),
        &a[0]
    );
    assert_eq!(
        target(&original, "device-b", "inspect_live_document", now()).unwrap(),
        &b[0]
    );
    assert!(target(&original, "device-c", "inspect_live_document", now()).is_err());
    assert!(validate_current(&original, "device-a", Some(&first), now()).is_ok());
    assert!(validate_current(&original, "device-b", Some(&first), now()).is_err());
    assert!(validate_current(&original, "device-b", Some(&second), now()).is_ok());
    let mut json = serde_json::to_value(&original).unwrap();
    json["live_targets"][0]
        .as_object_mut()
        .unwrap()
        .remove("device_id");
    assert!(serde_json::from_value::<ReadContextSelection>(json).is_err());
}

#[test]
fn fresh_readiness_does_not_extend_the_original_deadline() {
    let selection = captured();
    let before = selection.clone();
    let mut current = readiness();
    current.revision += 1;
    current.expires_at = "2026-08-31T00:03:00Z".into();
    validate_current(&selection, "device", Some(&current), now()).unwrap();
    let deadline = millis("2026-08-31T00:02:00Z").unwrap();
    assert_eq!(
        expiry(&selection, &selection.live_targets[0]).unwrap(),
        deadline
    );
    assert!(validate_current(&selection, "device", Some(&current), deadline).is_err());
    let mut shorter = selection.clone();
    shorter.expires_at = Some("2026-08-31T00:00:30Z".into());
    assert!(
        target(
            &shorter,
            "device",
            TOOLS[0],
            millis("2026-08-31T00:00:30Z").unwrap()
        )
        .is_err()
    );
    assert_eq!(selection, before);
}

#[test]
fn capture_uses_object_reference_deadline_not_short_heartbeat_lease() {
    let selection = captured();
    let captured_target = &selection.live_targets[0];

    assert_eq!(
        captured_target.readiness_expires_at_unix_ms,
        millis(&captured_target.object_ref.expires_at).unwrap()
    );
    assert!(
        captured_target.readiness_expires_at_unix_ms > millis(&readiness().expires_at).unwrap()
    );
    assert!(
        target(
            &selection,
            "device",
            TOOLS[0],
            millis("2026-08-31T00:01:30Z").unwrap()
        )
        .is_ok()
    );
}

#[test]
fn changed_worker_kind_and_unready_reports_are_rejected() {
    let selection = captured();
    for variant in 0..7 {
        let mut current = readiness();
        match variant {
            0 => current.interactive_session_incarnation = "worker-2".into(),
            1 => current.capabilities[0].ready = false,
            2 => current.capabilities[0].supported = false,
            3 => current.context_references.clear(),
            4 => current.context_references[0].object_ref.object_kind = ObjectKind::File,
            5 => current.expires_at = "2026-08-31T00:00:01Z".into(),
            6 => current.observed_at = "2026-08-31T00:00:32Z".into(),
            _ => unreachable!(),
        }
        assert!(
            validate_current(&selection, "device", Some(&current), now()).is_err(),
            "variant {variant}"
        );
    }
    assert!(validate_current(&selection, "device", None, now()).is_err());
}

#[test]
fn rotated_current_reference_is_accepted_with_same_incarnation_kind_and_ready_capability() {
    let selection = captured();
    let mut current = readiness();
    current.revision += 1;
    current.context_references[0].object_ref.token = "rotated-token".into();
    current.context_references[0].object_ref.snapshot_id = "rotated-snapshot".into();
    current.context_references[0].object_ref.expires_at = "2026-08-31T00:03:00Z".into();
    validate_current(&selection, "device", Some(&current), now()).unwrap();
    assert_eq!(
        target(&selection, "device", TOOLS[0], now())
            .unwrap()
            .object_ref,
        readiness().context_references[0].object_ref
    );
}

#[test]
fn invalid_duplicate_unknown_or_unselected_targets_never_validate() {
    for variant in 0..8 {
        let mut selection = captured();
        match variant {
            0 => selection.live_targets.swap(0, 1),
            1 => selection
                .live_targets
                .push(selection.live_targets[0].clone()),
            2 => selection.live_targets[0].tool_name = "read_system_info".into(),
            3 => {
                selection.tool_names.remove(0);
            }
            4 => selection.live_targets[0].object_ref.object_kind = ObjectKind::File,
            5 => selection.live_targets[0].object_ref.token = " ".into(),
            6 => selection.live_targets[0].interactive_session_incarnation = "x".repeat(4097),
            7 => selection.live_targets[0].object_ref.expires_at = "invalid".into(),
            _ => unreachable!(),
        }
        assert!(selection.validate().is_err(), "variant {variant}");
    }
}

#[test]
fn an_input_without_live_targets_cannot_authorize_a_live_tool() {
    let old = serde_json::json!({"tool_names":["inspect_live_document"], "expires_at":null});
    let selection: ReadContextSelection = serde_json::from_value(old.clone()).unwrap();
    selection.validate().unwrap();
    assert_eq!(serde_json::to_value(&selection).unwrap(), old);
    assert!(target(&selection, "device", "inspect_live_document", now()).is_err());
    let current = captured();
    assert_eq!(
        serde_json::from_str::<ReadContextSelection>(&serde_json::to_string(&current).unwrap())
            .unwrap(),
        current
    );
    let mut corrupt = serde_json::to_value(current).unwrap();
    corrupt["live_targets"][0]["unexpected"] = true.into();
    assert!(serde_json::from_value::<ReadContextSelection>(corrupt).is_err());
}

#[test]
fn object_deadline_is_independent_of_readiness_deadline() {
    let mut current = readiness();
    current.context_references[0].object_ref.expires_at = "2026-08-31T00:00:20Z".into();
    let mut selection = selection(&[TOOLS[0]]);
    selection.live_targets = capture(&selection, "device", Some(&current), now()).unwrap();
    let deadline = millis("2026-08-31T00:00:20Z").unwrap();
    validate_current(&selection, "device", Some(&current), deadline - 1).unwrap();
    assert!(validate_current(&selection, "device", Some(&current), deadline).is_err());
}

#[test]
fn accepted_clock_skew_is_preserved_but_original_targets_cannot_be_recaptured() {
    let mut current = readiness();
    current.observed_at = "2026-08-31T00:00:31Z".into();
    let mut selection = selection(&[TOOLS[0]]);
    selection.live_targets = capture(&selection, "device", Some(&current), now()).unwrap();
    validate_current(&selection, "device", Some(&current), now()).unwrap();
    assert!(capture(&selection, "device", Some(&current), now()).is_err());
}

#[test]
fn actual_read_binding_ignores_model_targets_and_preserves_original_source_and_deadline() {
    use crate::{
        chat::ToolCall,
        input_read_context::object_read::{ObjectReadBinding, requires_objects},
        seam::ToolRunOutput,
    };
    use desk_agent_protocol::{
        ContextKind, OperationInput, ReadContextInput, data_lineage::DestinationIdentity,
    };
    let selection = captured();
    let destination = DestinationIdentity::Model {
        connection_id: "gateway".into(),
        connection_revision: 1,
        model_id: "model".into(),
        profile_revision: 1,
    };
    let binding = ObjectReadBinding {
        device_id: "device",
        original: &selection,
        destination: &destination,
        now_unix_ms: now(),
    };
    for name in TOOLS {
        assert!(requires_objects(name));
        let mut forged = target(&selection, "device", name, now())
            .unwrap()
            .object_ref
            .clone();
        forged.token = "model-supplied-other-target".into();
        let mut arguments = serde_json::json!({"max_bytes":1024});
        arguments["target"] = serde_json::to_value(forged).unwrap();
        let call = ToolCall {
            id: "read".into(),
            name: name.into(),
            arguments_json: arguments.to_string(),
        };
        let (_, mut operation) = crate::read_tools::build_read_operation(&call).unwrap();
        binding.bind(&call, &mut operation).unwrap();
        let reference = match operation {
            OperationInput::ReadContext(ReadContextInput {
                kind:
                    ContextKind::SpreadsheetLiveInspect(p)
                    | ContextKind::DocumentLiveInspect(p)
                    | ContextKind::PresentationLiveInspect(p),
            }) => {
                assert_eq!(p.max_bytes, 1024);
                p.target.unwrap()
            }
            _ => panic!("unexpected live operation"),
        };
        assert_eq!(
            reference,
            target(&selection, "device", name, now())
                .unwrap()
                .object_ref
        );
        let output = ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: crate::seam::ToolOutputFormat::Text,
            content: "synthetic document content".into(),
            image_data_url: None,
            document_preview: None,
        };
        let envelope = crate::model_message_labels::read_result_envelope(
            &crate::ai_agent::ai_agent_provider_registry(),
            &call,
            &output,
            crate::model_message_labels::ReadResultLabel {
                envelope_id: "result".into(),
                observation_id: "observation".into(),
                source_object_id: None,
                observed_at_unix_ms: now(),
            },
        )
        .unwrap();
        let labeled = binding.label(&call, &output, envelope.clone()).unwrap();
        assert_eq!(
            labeled.allowed_destinations.as_slice(),
            std::slice::from_ref(&destination)
        );
        assert_eq!(
            labeled.retention.expires_at_unix_ms,
            Some(binding.expiry(&call).unwrap())
        );
        assert!(
            labeled
                .provenance
                .source_object_id
                .as_ref()
                .unwrap()
                .starts_with("live-target:sha256:")
        );
        assert!(
            !serde_json::to_string(&labeled)
                .unwrap()
                .contains(&reference.token)
        );
        let oversized = ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: crate::seam::ToolOutputFormat::Text,
            content: "x".repeat(1025),
            image_data_url: None,
            document_preview: None,
        };
        assert!(binding.label(&call, &oversized, envelope.clone()).is_err());
        let image = ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: crate::seam::ToolOutputFormat::Text,
            content: "".into(),
            image_data_url: Some("data:image/png;base64,x".into()),
            document_preview: None,
        };
        assert!(binding.label(&call, &image, envelope.clone()).is_err());
        let mut changed = selection.clone();
        changed
            .live_targets
            .iter_mut()
            .find(|t| t.tool_name == name)
            .unwrap()
            .object_ref
            .token = "other".into();
        let changed_binding = ObjectReadBinding {
            original: &changed,
            ..binding
        };
        assert_ne!(
            changed_binding
                .label(&call, &output, envelope)
                .unwrap()
                .provenance
                .source_object_id,
            labeled.provenance.source_object_id
        );
    }
}

#[test]
fn durable_selection_withdrawal_and_later_reselection_cannot_revive_old_input() {
    use crate::{
        capability_availability::CapabilityAvailability,
        live_context::{LiveContextBuild, build_live_context, reconcile_live_context},
        session::{AgentSessionSurface, PersistedAgentSession},
    };
    use desk_agent_protocol::{AgentScope, data_lineage::DestinationIdentity};

    let registry = crate::ai_agent::ai_agent_provider_registry();
    let capability = registry
        .capability_for_tool("inspect_live_document")
        .unwrap();
    let provider = registry
        .provider_for_capability(&capability.wire.capability_id)
        .unwrap();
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
    let destination = DestinationIdentity::Model {
        connection_id: "gateway".into(),
        connection_revision: 1,
        model_id: "model".into(),
        profile_revision: 1,
    };
    let mut nonce = 0_u64;
    let mut claim = |request_id: &str, ids: &[String], at: u64| {
        build_live_context(
            LiveContextBuild {
                registry: &registry,
                inventory: &inventory,
                readiness: Some(&readiness()),
                selected_capability_ids: ids,
                request_id,
                actor_id: "owner",
                device_id: "device",
                destination: &destination,
                now_unix_ms: at,
                skip_unready: false,
            },
            || {
                nonce += 1;
                format!("nonce-{nonce}")
            },
        )
        .unwrap()
    };
    let mut session = PersistedAgentSession::new(
        "run",
        "owner",
        "device",
        0,
        AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-08-31T00:00:00Z",
    );
    session.adopt_client_metadata(Some("client"), AgentSessionSurface::AiAgent);
    let ids = vec![capability.wire.capability_id.clone()];
    let selected = claim("select", &ids, now());
    reconcile_live_context(&mut session, "device", &selected).unwrap();
    let mut original = selection(&["inspect_live_document"]);
    original.live_targets = capture(&original, "device", Some(&readiness()), now()).unwrap();
    let input_time = now() + 1;
    validate_durable_selection(
        &original,
        &session,
        &registry,
        &destination,
        input_time,
        input_time,
    )
    .unwrap();

    let cleared = claim("clear", &[], input_time + 1);
    reconcile_live_context(&mut session, "device", &cleared).unwrap();
    assert!(
        validate_durable_selection(
            &original,
            &session,
            &registry,
            &destination,
            input_time,
            input_time + 1,
        )
        .is_err()
    );

    let reselected = claim("reselect", &ids, input_time + 2);
    reconcile_live_context(&mut session, "device", &reselected).unwrap();
    assert!(
        validate_durable_selection(
            &original,
            &session,
            &registry,
            &destination,
            input_time,
            input_time + 2,
        )
        .is_err()
    );
}

#[test]
fn legacy_live_reads_cannot_bypass_the_original_object_fence() {
    use crate::{chat::ToolCall, input_read_context::object_read::ObjectReadBinding};
    use desk_agent_protocol::data_lineage::DestinationIdentity;
    let legacy = selection(&TOOLS);
    let destination = DestinationIdentity::Model {
        connection_id: "gateway".into(),
        connection_revision: 1,
        model_id: "model".into(),
        profile_revision: 1,
    };
    let binding = ObjectReadBinding {
        device_id: "device",
        original: &legacy,
        destination: &destination,
        now_unix_ms: now(),
    };
    for name in TOOLS {
        let call = ToolCall {
            id: "read".into(),
            name: name.into(),
            arguments_json: "{}".into(),
        };
        let (_, mut operation) = crate::read_tools::build_read_operation(&call).unwrap();
        assert!(binding.bind(&call, &mut operation).is_err());
        assert!(binding.expiry(&call).is_err());
    }
}

#[test]
fn all_live_read_grants_survive_readiness_ref_rotation_on_both_servers() {
    use crate::{
        capability_availability::CapabilityAvailability,
        chat::ToolCall,
        dynamic_run::{PermissionDecisionItem, PermissionItemDecision},
        permission_grant::{PermissionGrantIssuanceContext, build_permission_grants},
    };
    use desk_agent_protocol::{
        AgentScope, capability_provider::ProductSurface, data_lineage::DestinationIdentity,
    };
    let original = captured();
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let destination = DestinationIdentity::Model {
        connection_id: "gateway".into(),
        connection_revision: 1,
        model_id: "model".into(),
        profile_revision: 1,
    };
    let mut session = crate::session::PersistedAgentSession::new(
        "run",
        "owner",
        "device",
        crate::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
        AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-08-31T00:00:00Z",
    );
    session.adopt_client_metadata(
        Some("live-read"),
        crate::session::AgentSessionSurface::AiAgent,
    );
    session.input_revision = 1;
    session.bind_agent_input_targets(&[]).unwrap();
    session.conversation.push(
        crate::model_message_labels::model_bound_user_message(
            "input".into(),
            "Read selected documents".into(),
            destination,
        )
        .unwrap(),
    );
    for name in TOOLS {
        let capability = registry.capability_for_tool(name).unwrap();
        let provider = registry
            .provider_for_capability(&capability.wire.capability_id)
            .unwrap();
        let mut request = crate::permission_tools::build_permission_request(&ToolCall {
            id:"request".into(),name:"request_permissions".into(),arguments_json:serde_json::json!({"items":[{
                "item_id":"read","provider_id":provider.wire.provider_id,"tool_name":name,"expected_effect":capability.wire.effect,
                "suggested_max_uses":1,"reason":"Read original document"}]}).to_string(),
        },&registry,"request".into(),1,"2026-08-31T00:00:01Z".into()).unwrap();
        request.items[0].selected_device_target =
            Some(crate::request_devices::SelectedDeviceTarget {
                device_id: session.device_id.clone(),
                target_ref: session.device_id.clone(),
                connection_id: "host".into(),
                readiness_revision: 1,
            });
        let decisions = [PermissionDecisionItem {
            item_id: "read".into(),
            decision: PermissionItemDecision::Approve {
                resource_scope: request.items[0].resource_scope.clone(),
                operation_scope: request.items[0].operation_scope.clone(),
                export_destinations: vec![],
                max_uses: 1,
            },
        }];
        let inventory = [CapabilityAvailability {
            provider_id: provider.wire.provider_id.clone(),
            capability_id: capability.wire.capability_id.clone(),
            tool_name: name.into(),
            compiled: true,
            enabled: true,
            connected: true,
            ready: true,
            reason: None,
        }];
        let reference = target(&original, "device", name, now())
            .unwrap()
            .object_ref
            .clone();
        let mut ambient = reference.clone();
        ambient.token = "later-unselected-document".into();
        let refs = [reference.clone(), ambient.clone()];
        for surface in [
            ProductSurface::OssPersonalOwner,
            ProductSurface::ManagerPersonalOwner,
        ] {
            let context = PermissionGrantIssuanceContext {
                surface,
                registry: &registry,
                inventory: &inventory,
                readiness_revision: 1,
                now_unix_ms: now(),
                implicit_fresh_object_refs: &refs,
            };
            let grants =
                build_permission_grants(&session, &request, &decisions, &context, Some(&original))
                    .unwrap();
            assert_eq!(grants.len(), 1);
            assert_eq!(
                grants[0].resource_scope,
                crate::capability_grant::fresh_object_resource_scope(std::slice::from_ref(
                    &reference
                )),
                "{surface:?}/{name}"
            );
            assert!(grants[0].revoked_at_unix_ms.is_none());
            let rotated = PermissionGrantIssuanceContext {
                implicit_fresh_object_refs: std::slice::from_ref(&ambient),
                ..context
            };
            let rotated_grants =
                build_permission_grants(&session, &request, &decisions, &rotated, Some(&original));
            assert_eq!(
                rotated_grants.unwrap()[0].resource_scope,
                crate::capability_grant::fresh_object_resource_scope(std::slice::from_ref(
                    &reference
                )),
                "{surface:?}/{name}"
            );
        }
    }
}

#[test]
fn selected_live_reads_freeze_only_explicit_device_objects() {
    use crate::{
        capability_availability::CapabilityAvailability,
        live_context::{LiveContextBuild, build_live_context},
    };
    use desk_agent_protocol::data_lineage::DestinationIdentity;
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let name = "inspect_live_document";
    let capability = registry.capability_for_tool(name).unwrap();
    let id = &capability.wire.capability_id;
    let provider = registry.provider_for_capability(id).unwrap();
    let ids = vec![id.clone()];
    let inventory = [CapabilityAvailability {
        provider_id: provider.wire.provider_id.clone(),
        capability_id: id.clone(),
        tool_name: name.into(),
        compiled: true,
        enabled: true,
        connected: true,
        ready: true,
        reason: None,
    }];
    let destination = DestinationIdentity::Model {
        connection_id: "model".into(),
        connection_revision: 1,
        model_id: "test".into(),
        profile_revision: 1,
    };
    let first = readiness();
    let mut second = readiness();
    second.context_references[0].object_ref.token = "second-device-document".into();
    let mut input = ReadContextSelection::default();
    for (device, readiness) in [("device-a", &first), ("device-b", &second)] {
        let mut nonce = 0;
        let metadata = build_live_context(
            LiveContextBuild {
                registry: &registry,
                inventory: &inventory,
                readiness: Some(readiness),
                selected_capability_ids: &ids,
                request_id: device,
                actor_id: "owner",
                device_id: device,
                destination: &destination,
                now_unix_ms: now(),
                skip_unready: false,
            },
            || {
                nonce += 1;
                format!("{device}-{nonce}")
            },
        )
        .unwrap();
        capture_selected(
            &mut input,
            device,
            &metadata.candidates,
            readiness,
            &destination,
            now(),
        )
        .unwrap();
        input.object_attachments.extend(metadata.candidates);
    }
    capture_selected(&mut input, "not-selected", &[], &first, &destination, now()).unwrap();
    input.validate().unwrap();
    assert!(input.is_selectable_input());
    assert_eq!(input.tool_names, [name]);
    assert_eq!(
        target(&input, "device-a", name, now()).unwrap().object_ref,
        first.context_references[0].object_ref
    );
    assert_eq!(
        target(&input, "device-b", name, now()).unwrap().object_ref,
        second.context_references[0].object_ref
    );
    assert!(target(&input, "not-selected", name, now()).is_err());
    input.object_attachments.pop();
    assert!(!input.is_selectable_input());
}

#[test]
fn current_session_may_validate_an_observed_object_but_cannot_reopen_an_expired_front_target() {
    let mut input = captured();
    let mut current = readiness();
    current.observed_at = "2026-08-31T01:00:00Z".into();
    current.expires_at = "2026-08-31T01:01:00Z".into();
    let later = millis(&current.observed_at).unwrap() + 1;
    current.context_references[0].object_ref.expires_at = "2026-08-31T01:05:00Z".into();
    validate_session_binding(&input, "device", Some(&current), later).unwrap();
    assert!(validate_current(&input, "device", Some(&current), later).is_err());
    assert!(target(&input, "device", "inspect_live_document", later).is_err());
    input.expires_at = Some(current.observed_at.clone());
    assert!(validate_session_binding(&input, "device", Some(&current), later).is_err());
    input.expires_at = None;
    current.interactive_session_incarnation.push('x');
    assert!(validate_session_binding(&input, "device", Some(&current), later).is_err());
}
