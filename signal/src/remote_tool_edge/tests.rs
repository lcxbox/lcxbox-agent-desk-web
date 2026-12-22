use super::*;

#[test]
fn only_ai_reviewed_or_owner_decided_grants_release_secrets() {
    use desk_agent_protocol::capability_grant::CapabilityGrantIssuer;
    let mut session = desk_diagnose_core::session::PersistedAgentSession::new(
        "child",
        "1",
        "device",
        1,
        desk_agent_protocol::AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-12-01T00:00:00Z",
    );
    session.agent_role = desk_diagnose_core::subagent::AgentRole::subagent_for_test("root");
    assert_eq!(
        secret_release(&session, &CapabilityGrantIssuer::UserDecision),
        Some(crate::agent_secrets::SecretRelease {
            owner: "1".into(),
            scope: "root".into(),
        })
    );
    let ai = CapabilityGrantIssuer::AiApproval(
        desk_agent_protocol::capability_grant::AiApprovalGrantProvenance {
            delegation_id: "delegation".into(),
            delegation_revision: 1,
            model_config_revision: 1,
            candidate_id: "candidate".into(),
            decision_event_id: "decision".into(),
            goal_id: None,
            goal_revision: None,
        },
    );
    assert!(secret_release(&session, &ai).is_some());
    for issuer in [
        CapabilityGrantIssuer::PolicyAuto,
        CapabilityGrantIssuer::OwnerNoReview(
            desk_agent_protocol::capability_grant::NoReviewGrantProvenance {
                root_conversation_id: "root".into(),
                mode_revision: 2,
                confirmation_id: "confirmation".into(),
                decision_event_id: "decision".into(),
            },
        ),
    ] {
        assert_eq!(secret_release(&session, &issuer), None, "{issuer:?}");
    }
}
#[test]
fn file_restores_target_the_directory_they_restore_into() {
    let action = FilePatchAction::RestoreChanges {
        recovery_id: "a".repeat(64),
        entries: vec![],
    };
    assert_eq!(
        semantic_action_target_kind(&ComputerActionKind::File(action)),
        Some(ObjectKind::Directory)
    );
}

#[test]
fn browser_read_failure_preserves_result_and_delivery_identity() {
    let outcome = browser_read_outcome(ExecOutcome::Failed {
        output: ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: desk_diagnose_core::seam::ToolOutputFormat::Text,
            content: "browser_reference_stale: read browser_take_snapshot".into(),
            image_data_url: None,
            document_preview: None,
        },
        event_id: Some("failed-read-event".into()),
        data_envelope: None,
    })
    .unwrap();
    match outcome {
        ReadOutcome::Completed {
            output,
            ok,
            event_id,
            ..
        } => {
            assert!(!ok);
            assert!(output.content.contains("browser_reference_stale"));
            assert_eq!(event_id.as_deref(), Some("failed-read-event"));
        }
        other => panic!("expected completed failure, got {other:?}"),
    }
}

fn object_ref(token: &str, object_kind: ObjectKind) -> ObjectRef {
    ObjectRef {
        token: token.into(),
        snapshot_id: format!("snapshot-{token}"),
        object_kind,
        expires_at: "2099-01-01T00:00:00Z".into(),
    }
}

#[tokio::test]
async fn office_batch_preflight_requires_a_recorded_source() {
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    let tools = SignalAiAgentTools::new(
        db.clone(),
        desk_diagnose_core::ai_agent::ai_agent_provider_registry(),
        Arc::new(SharedConnectionMap::default()),
        Arc::new(SignalRemoteToolPendingStore::default()),
        "host".into(),
        "device".into(),
        "owner".into(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        "run".into(),
        "turn".into(),
        1,
        1,
        vec![],
        30_000,
    );
    for (name, arguments) in [
        (
            "inspect_spreadsheet_cell",
            r#"{"sheet_name":"Sheet1","address":"B2","max_bytes":4096}"#,
        ),
        ("inspect_document_file", r#"{"max_bytes":4096}"#),
        (
            "inspect_presentation_file",
            r#"{"slide_number":1,"max_bytes":4096}"#,
        ),
    ] {
        let call = ToolCall {
            id: "read".into(),
            name: name.into(),
            arguments_json: arguments.into(),
        };
        let (capability, _) = build_read_operation(&call).unwrap();
        assert!(tools.preflight_selected_context(&call, capability).is_err());
        let mut arguments: serde_json::Value = serde_json::from_str(&call.arguments_json).unwrap();
        arguments["source"] = serde_json::json!({
            "kind":"directory_entry","file_result_call_id":"listing","entry_name":"source"
        });
        let call = ToolCall {
            arguments_json: arguments.to_string(),
            ..call
        };
        // Candidate preflight accepts a result selector without user attachments.
        // Dispatch separately verifies its saved receipt, directory consent and grant.
        tools.preflight_selected_context(&call, capability).unwrap();
    }
    for name in [
        "inspect_live_spreadsheet",
        "inspect_live_document",
        "inspect_live_presentation",
    ] {
        let call = ToolCall {
            id: "live".into(),
            name: name.into(),
            arguments_json: "{}".into(),
        };
        let (capability, _) = build_read_operation(&call).unwrap();
        assert!(tools.preflight_selected_context(&call, capability).is_err());
    }
}

#[tokio::test]
async fn web_fetch_preflight_allows_task_urls_without_message_provenance() {
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    let tools = SignalAiAgentTools::new(
        db,
        desk_diagnose_core::ai_agent::ai_agent_provider_registry(),
        Arc::new(SharedConnectionMap::default()),
        Arc::new(SignalRemoteToolPendingStore::default()),
        "host".into(),
        "device".into(),
        "owner".into(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        "run".into(),
        "turn".into(),
        1,
        1,
        vec![],
        30_000,
    );
    for (url, valid) in [
        ("http://example.com/docs", true),
        ("https://example.com:8443/docs", true),
        ("ftp://example.com/docs", false),
        ("http://127.0.0.1/", false),
    ] {
        let call = ToolCall {
            id: "fetch".into(),
            name: WEB_FETCH_TOOL_NAME.into(),
            arguments_json: serde_json::json!({"url":url}).to_string(),
        };
        assert_eq!(
            tools
                .preflight_selected_context(
                    &call,
                    desk_agent_protocol::Capability::WebResearchFetch
                )
                .is_ok(),
            valid
        );
    }
}

#[test]
fn background_batch_preflight_targets_pass_signal_semantic_gate() {
    let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
    for input in [
        serde_json::json!({"kind":"scroll","position":{"x":300,"y":450},"horizontal_pixels":0,"vertical_pixels":-400}),
        serde_json::json!({"kind":"type_text","text":"hello"}),
        serde_json::json!({"kind":"key_press","key":"ArrowDown","modifiers":[]}),
        serde_json::json!({"kind":"click","position":{"x":300,"y":450}}),
        serde_json::json!({"kind":"double_click","position":{"x":300,"y":450}}),
    ] {
        let call = ToolCall {
            id: "background".into(),
            name: EXECUTE_BACKGROUND_INPUT_TOOL.into(),
            arguments_json: serde_json::json!({
                "application":object_ref("app",ObjectKind::Application),
                "target":object_ref("window",ObjectKind::Window),
                "action":input,
                "remaining_steps":[]
            })
            .to_string(),
        };
        let preflight =
            desk_diagnose_core::provider_preflight::BackgroundInputCallPreflight::build(
                &registry,
                desk_agent_protocol::capability_provider::ProductSurface::OssPersonalOwner,
                &call,
                1_800_000_000_000,
            )
            .unwrap();
        assert_eq!(
            semantic_action_target_kind(&preflight.computer_action()),
            Some(preflight.target().object_kind)
        );
        assert_ne!(
            semantic_action_target_kind(&preflight.computer_action()),
            Some(ObjectKind::UiElement)
        );
    }
}

#[test]
fn verified_read_label_rejects_changed_or_expired_result() {
    let output = ToolRunOutput {
        ui_retirements: vec![],
        directory_registration: false,
        authorization: None,
        format: desk_diagnose_core::seam::ToolOutputFormat::Text,
        content: "bounded result".into(),
        image_data_url: None,
        document_preview: None,
    };
    let (_, digest_sha256) = tool_output_fingerprint(&output).unwrap();
    let verified = VerifiedReadLabel {
        digest_sha256,
        expires_at_unix_ms: 200,
        failed: false,
    };
    verify_read_label(&output, &verified, 199).unwrap();
    assert!(verify_read_label(&output, &verified, 200).is_err());
    assert!(
        verify_read_label(
            &ToolRunOutput {
                ui_retirements: vec![],
                directory_registration: false,
                authorization: None,
                format: desk_diagnose_core::seam::ToolOutputFormat::Text,
                content: "changed result".into(),
                image_data_url: None,
                document_preview: None,
            },
            &verified,
            199,
        )
        .is_err()
    );
}

#[test]
fn failed_preview_uses_identical_provider_and_history_bytes_without_bypassing_labels() {
    let problem = error(
        AgentErrorKind::InvalidInput,
        "invalid action preview: missing action",
        false,
        true,
    );
    let frozen = desk_diagnose_core::model_input::error_output("preview_computer_action", &problem);
    assert!(frozen.content.contains("Structural example"));
    let (_, digest_sha256) = tool_output_fingerprint(&frozen).unwrap();
    let verified = VerifiedReadLabel {
        digest_sha256,
        expires_at_unix_ms: 200,
        failed: true,
    };
    let mut history =
        desk_diagnose_core::model_input::error_output("preview_computer_action", &problem);
    verify_read_label(&history, &verified, 199).unwrap();
    history.content.push(' ');
    assert!(verify_read_label(&history, &verified, 199).is_err());
    assert!(verify_read_label(&frozen, &verified, 200).is_err());
    let private = error(
        AgentErrorKind::Internal,
        "secret provider detail",
        false,
        false,
    );
    let safe = desk_diagnose_core::model_input::error_output("preview_computer_action", &private);
    assert_eq!(safe.content, "tool error: the tool could not complete");
}

#[test]
fn batch_document_mutation_targets_the_source_file() {
    let destination = object_ref("destination", ObjectKind::Directory);
    let action = ComputerActionKind::DocumentCopy(DocumentCopyPatchAction {
        output: BatchDocumentOutput {
            destination_parent: destination,
            native_file_name: "copy.pages".into(),
        },
        action: DocumentLivePatchAction::ReplaceBodyText {
            text: "replacement".into(),
        },
    });
    assert_eq!(semantic_action_target_kind(&action), Some(ObjectKind::File));
}

#[test]
fn presentation_batch_targets_observed_slide_not_source_file() {
    let action = ComputerActionKind::PresentationCopy(PresentationCopyPatchAction {
        output: desk_agent_protocol::computer_use::BatchDocumentOutput {
            destination_parent: object_ref("destination", ObjectKind::Directory),
            native_file_name: "copy.pptx".into(),
        },
        action: desk_agent_protocol::computer_use::PresentationLivePatchAction::ReplaceSlideTitle {
            text: "reviewed title".into(),
        },
    });
    assert_eq!(
        semantic_action_target_kind(&action),
        Some(ObjectKind::Slide)
    );
}

#[test]
fn capability_input_canonicalization_sorts_nested_objects() {
    let first = ToolCall {
        id: "call-1".into(),
        name: "inspect_desktop_session".into(),
        arguments_json: r#"{"z":{"b":2,"a":1},"a":true}"#.into(),
    };
    let second = ToolCall {
        arguments_json: r#"{"a":true,"z":{"a":1,"b":2}}"#.into(),
        ..first.clone()
    };
    let (first_json, first_digest) = SignalAiAgentTools::canonical_call_input(&first).unwrap();
    let (second_json, second_digest) = SignalAiAgentTools::canonical_call_input(&second).unwrap();
    assert_eq!(
        first_json,
        r#"{"a":true,"include_active_application":true,"z":{"a":1,"b":2}}"#
    );
    assert_eq!(first_json, second_json);
    assert_eq!(first_digest, second_digest);
}

#[test]
fn web_search_exact_input_canonicalization_expands_default_result_count() {
    let omitted = ToolCall {
        id: "search-omitted".into(),
        name: WEB_SEARCH_TOOL_NAME.into(),
        arguments_json: r#"{"query":"Rust language"}"#.into(),
    };
    let explicit = ToolCall {
        id: "search-explicit".into(),
        name: WEB_SEARCH_TOOL_NAME.into(),
        arguments_json: r#"{"max_results":5,"query":"Rust language"}"#.into(),
    };
    let (omitted_json, omitted_digest) =
        SignalAiAgentTools::canonical_call_input(&omitted).unwrap();
    let (explicit_json, explicit_digest) =
        SignalAiAgentTools::canonical_call_input(&explicit).unwrap();
    assert_eq!(omitted_json, r#"{"max_results":5,"query":"Rust language"}"#);
    assert_eq!(omitted_json, explicit_json);
    assert_eq!(omitted_digest, explicit_digest);
}

#[test]
fn provider_risk_classifies_bounded_diagnostics_and_sensitive_reads() {
    let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
    let call = |name: &str, arguments_json: &str| ToolCall {
        id: format!("call-{name}"),
        name: name.into(),
        arguments_json: arguments_json.into(),
    };
    let session = registry
        .capability(desk_diagnose_core::ai_agent::DESKTOP_SESSION_CAPABILITY_ID)
        .unwrap();
    let office = registry
        .capability(desk_diagnose_core::ai_agent::DOCUMENT_LIVE_INSPECT_CAPABILITY_ID)
        .unwrap();
    let file = registry
        .capability(desk_diagnose_core::ai_agent::FILE_METADATA_CAPABILITY_ID)
        .unwrap();
    let system = registry
        .capability(desk_diagnose_core::ai_agent::SYSTEM_INFO_CAPABILITY_ID)
        .unwrap();
    let process = registry
        .capability(desk_diagnose_core::ai_agent::SYSTEM_PROCESS_CAPABILITY_ID)
        .unwrap();
    let terminal = registry
        .capability(desk_diagnose_core::ai_agent::TERMINAL_OUTPUT_CAPABILITY_ID)
        .unwrap();
    let browser_snapshot = registry
        .capability(desk_diagnose_core::ai_agent::BROWSER_SNAPSHOT_CAPABILITY_ID)
        .unwrap();
    let browser_open = registry
        .capability(desk_diagnose_core::ai_agent::BROWSER_OPEN_CAPABILITY_ID)
        .unwrap();
    let browser_fill = registry
        .capability(desk_diagnose_core::ai_agent::BROWSER_FILL_CAPABILITY_ID)
        .unwrap();
    assert_eq!(
        SignalAiAgentTools::capability_risk(session, &call("inspect_desktop_session", "{}"))
            .unwrap(),
        CapabilityRiskTier::R1
    );
    assert_eq!(
        SignalAiAgentTools::capability_risk(office, &call("inspect_live_document", "{}")).unwrap(),
        CapabilityRiskTier::R1
    );
    assert_eq!(
        SignalAiAgentTools::capability_risk(file, &call("inspect_files", "{}")).unwrap(),
        CapabilityRiskTier::R1
    );
    assert_eq!(
        SignalAiAgentTools::capability_risk(system, &call("read_system_info", "{}")).unwrap(),
        CapabilityRiskTier::R0
    );
    assert_eq!(
        SignalAiAgentTools::capability_risk(
            process,
            &call("read_process_list", r#"{"query":"Calendar"}"#)
        )
        .unwrap(),
        CapabilityRiskTier::R0
    );
    assert_eq!(
        SignalAiAgentTools::capability_risk(
            process,
            &call(
                "read_process_list",
                r#"{"query":"Calendar","include_command_line":true}"#
            )
        )
        .unwrap(),
        CapabilityRiskTier::R1
    );
    assert_eq!(
        SignalAiAgentTools::capability_risk(terminal, &call("read_terminal_output", "{}")).unwrap(),
        CapabilityRiskTier::R1
    );
    assert_eq!(
        SignalAiAgentTools::capability_risk(browser_snapshot, &call("browser_take_snapshot", "{}"))
            .unwrap(),
        CapabilityRiskTier::R1
    );
    assert_eq!(
        SignalAiAgentTools::capability_risk(browser_open, &call("browser_open_page", "{}"))
            .unwrap(),
        CapabilityRiskTier::R2
    );
    assert_eq!(
        SignalAiAgentTools::capability_risk(browser_fill, &call("browser_fill_form", "{}"))
            .unwrap(),
        CapabilityRiskTier::R3
    );
}

#[test]
fn generic_browser_fill_is_server_pinned_to_input_fallback() {
    use desk_agent_protocol::browser_control::{
        BrowserAdapterRef, BrowserElementRole, BrowserEngineKind, BrowserOrigin, BrowserOriginKind,
    };
    let page = BrowserPageRef {
        schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
        adapter: BrowserAdapterRef {
            engine: BrowserEngineKind::ChromeExtension,
            device_id: "device-1".into(),
            os_session_id: "session-1".into(),
            browser_major_version: 151,
            browser_version: "151.0.7922.174".into(),
            adapter_id: "lcxbox-browser-extension".into(),
            adapter_version: "1.7.0".into(),
            profile_incarnation: "profile-1".into(),
            connection_revision: 7,
        },
        page_id: "page-1".into(),
        page_incarnation: "page-incarnation-1".into(),
        origin: BrowserOrigin {
            kind: BrowserOriginKind::Https,
            host_ascii: "mail.google.com".into(),
            port: 443,
        },
        document_revision: 2,
        url_sha256: "a".repeat(64),
        observed_at_unix_ms: 42,
    };
    let element = BrowserElementRef {
        page_id: page.page_id.clone(),
        page_incarnation: page.page_incarnation.clone(),
        document_revision: page.document_revision,
        element_id: "subject".into(),
        role: BrowserElementRole::Textbox,
        accessible_name: "Subject".into(),
        value: None,
        element_revision: 1,
    };
    let call = ToolCall {
        id: "model-call".into(),
        name: "browser_fill_form".into(),
        arguments_json: serde_json::json!({
            "page": page,
            "fields": [{"element": element, "value": "bounded value"}]
        })
        .to_string(),
    };
    let request = SignalAiAgentTools::browser_action_from_call(&call, "server-call").unwrap();
    assert_eq!(request.call_id, "server-call");
    assert!(matches!(request.action, BrowserAction::FillForm { .. }));
}

#[test]
fn browser_grant_and_runtime_share_compiled_operation_scope() {
    let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
    let capability = registry
        .capability_for_tool("browser_open_page")
        .expect("browser open capability is compiled");
    let scope = canonical_compiled_scope(
        &capability.wire.authorization_hint.resources,
        capability.wire.effect,
    )
    .expect("browser capability has a compiled grant scope");

    assert_eq!(scope.operations, vec!["use_selected_object"]);
    assert_ne!(scope.operations, vec!["browser_open_page"]);
}

#[test]
fn browser_policy_auto_authorizes_only_low_risk_observation() {
    assert!(browser_policy_auto_authorized(CapabilityRiskTier::R0));
    assert!(browser_policy_auto_authorized(CapabilityRiskTier::R1));
    assert!(!browser_policy_auto_authorized(CapabilityRiskTier::R2));
    assert!(!browser_policy_auto_authorized(CapabilityRiskTier::R3));
}

/// Only an error the device replied with is a known failed completion; a
/// read lost in transit keeps an unknown outcome.
#[test]
fn only_a_device_reply_makes_a_failed_read_known() {
    let store = SignalRemoteToolPendingStore::default();
    let (tx, mut rx) = oneshot::channel();
    assert!(store.register("refused".into(), "host".into(), tx));
    let refusal = error(
        AgentErrorKind::PermissionDenied,
        "this read is disabled by the device's local policy",
        false,
        true,
    );
    assert!(matches!(
        store.fail("host", "refused", refusal.clone()),
        AcceptOutcome::Delivered
    ));
    let Ok(Err(failure @ RemoteToolFailure::Device(_))) = rx.try_recv() else {
        panic!("a device reply")
    };
    let known = ProviderInvokeError::from(failure);
    let (outcome, digest) = known.known_completion.expect("known completion");
    assert_eq!(outcome, CapabilityDispatchOutcome::Failed);
    assert_eq!(
        digest,
        format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&refusal).unwrap())
        )
    );
    assert_eq!(known.error, refusal);

    let (tx, mut rx) = oneshot::channel();
    assert!(store.register("lost".into(), "host".into(), tx));
    assert_eq!(store.drain_for_connection("host"), 1);
    let Ok(Err(failure @ RemoteToolFailure::Local(_))) = rx.try_recv() else {
        panic!("a local failure")
    };
    assert!(
        ProviderInvokeError::from(failure)
            .known_completion
            .is_none()
    );
}

#[test]
fn source_binding_rejects_a_different_host() {
    let store = SignalRemoteToolPendingStore::default();
    let (tx, _rx) = oneshot::channel();
    assert!(store.register("r1".into(), "host-a".into(), tx));
    let outcome = store.fail(
        "host-b",
        "r1",
        error(AgentErrorKind::Internal, "no", false, true),
    );
    assert!(matches!(outcome, AcceptOutcome::Rejected(_)));
}

#[test]
fn screen_envelope_fingerprint_binds_the_image_bytes() {
    let text_only = ToolRunOutput {
        ui_retirements: vec![],
        directory_registration: false,
        authorization: None,
        format: desk_diagnose_core::seam::ToolOutputFormat::Text,
        content: "screen metadata".into(),
        image_data_url: None,
        document_preview: None,
    };
    let with_image = ToolRunOutput {
        ui_retirements: vec![],
        directory_registration: false,
        authorization: None,
        format: desk_diagnose_core::seam::ToolOutputFormat::Text,
        content: text_only.content.clone(),
        image_data_url: Some("data:image/jpeg;base64,AQID".into()),
        document_preview: None,
    };
    let (text_size, text_digest) = tool_output_fingerprint(&text_only).unwrap();
    let (image_size, image_digest) = tool_output_fingerprint(&with_image).unwrap();
    assert!(image_size > text_size);
    assert_ne!(image_digest, text_digest);

    let mut changed = with_image;
    changed.image_data_url = Some("data:image/jpeg;base64,BAUG".into());
    assert_ne!(tool_output_fingerprint(&changed).unwrap().1, image_digest);
}

#[actix_web::test]
async fn target_version_gates_block_all_edge_entries_and_allow_central_and_targetless() {
    use desk_agent_protocol::application_launch::{
        ApplicationTarget, ApplicationTargetKind, LaunchApplicationRequest,
    };
    use desk_agent_protocol::capability_grant::{
        CAPABILITY_GRANT_SCHEMA_VERSION, CapabilityGrant, CapabilityGrantIssuer,
        CapabilityGrantLimits, CapabilityGrantUsePolicy,
    };
    use desk_agent_protocol::capability_provider::ProductSurface;
    use desk_agent_protocol::computer_use::{ComputerUseReadiness, FileDirectoryResolveParams};
    use sea_orm::{ActiveModelTrait, EntityTrait, Set};

    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();

    let scope = desk_agent_protocol::AgentScope {
        granted: vec![],
        expires_at: None,
        policy_name: None,
    };
    let mut session = desk_diagnose_core::session::PersistedAgentSession::new(
        "run-ver",
        "owner",
        "device-1",
        desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
        scope.clone(),
        "1970-01-01T00:00:00Z",
    );
    session.surface = desk_diagnose_core::session::AgentSessionSurface::AiAgent;
    session.begin_focus_epoch(1, Vec::new()).unwrap();
    session.input_revision = 1;
    session.latest_input_seq = 1;
    let now_db = sea_orm::prelude::DateTimeUtc::from_timestamp_millis(1).unwrap();
    crate::entity::agent_session::ActiveModel {
        conversation_id: Set(session.conversation_id.clone()),
        actor_id: Set(session.actor_id.clone()),
        device_id: Set(session.device_id.clone()),
        conversation_schema_version: Set(Some(i32::from(
            desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
        ))),
        state_json: Set(session.encode_json_for_storage().unwrap()),
        version: Set(session.version),
        lease_token: Set(session.lease_token as i64),
        created_at: Set(now_db),
        updated_at: Set(now_db),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();

    let old_host = {
        let mut h =
            crate::command_policy::tests::owner_host("old-host", "device-1", &["bash"], None).await;
        let mut model = (*h.model).clone();
        model.version_info.as_mut().unwrap().api_version = 0;
        h.model = Arc::new(model);
        h
    };

    // Unit helpers verify each gate rejects api_version=0 while None falls back to current.
    assert_eq!(target_api_version(&old_host), 0);
    for gate in [
        TargetVersionGate::RemoteTool,
        TargetVersionGate::ComputerUse,
        TargetVersionGate::EdgeExec,
    ] {
        assert_eq!(
            check_target_version(&old_host, gate).unwrap_err().kind,
            AgentErrorKind::UnsupportedCapability
        );
    }

    let connections = Arc::new(SharedConnectionMap::new_oss());
    connections
        .write()
        .await
        .insert("old-host".into(), old_host.clone());
    assert_eq!(
        ensure_target_version_if_connected(&connections, "old-host", TargetVersionGate::RemoteTool)
            .await
            .unwrap_err()
            .kind,
        AgentErrorKind::UnsupportedCapability
    );
    let Err(req_err) =
        require_connected_target_version(&connections, "old-host", TargetVersionGate::ComputerUse)
            .await
    else {
        panic!("expected version rejection");
    };
    assert_eq!(req_err.kind, AgentErrorKind::UnsupportedCapability);

    // Seed readiness so ComputerUse / RemoteTool paths pass readiness and hit the version gate.
    let now = jiff::Timestamp::now();
    let expires_at = desk_utils::datetime::rfc3339(now + jiff::SignedDuration::from_secs(60));
    let observed_at = desk_utils::datetime::rfc3339(now);
    let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
    let ready_capabilities: Vec<_> = [
        "read_system_info",
        "browser_open_page",
        "create_word_report",
        "prepare_outlook_draft",
    ]
    .into_iter()
    .filter_map(|tool| registry.capability_for_tool(tool))
    .map(
        |cap| desk_agent_protocol::computer_use::ComputerUseCapabilityReadiness {
            capability: cap.required_capability,
            adapter: desk_agent_protocol::computer_use::ComputerUseAdapterRef {
                kind: desk_agent_protocol::computer_use::ComputerUseAdapterKind::SystemDiagnostics,
                version: "1".into(),
            },
            supported: true,
            ready: true,
            reason: None,
        },
    )
    .collect();
    crate::computer_use_readiness::global_computer_use_readiness_cache()
        .update(
            "old-host",
            ComputerUseReadiness {
                schema_version: desk_agent_protocol::computer_use::COMPUTER_USE_SCHEMA_VERSION,
                revision: 1,
                observed_at,
                expires_at,
                server_api_version: 0,
                os: "windows".into(),
                interactive_user_home: None,
                exec_sandbox: desk_agent_protocol::exec::ExecSandboxSupport::Supported,
                exec_identity: desk_agent_protocol::exec::ExecIdentity {
                    elevated: false,
                    system: false,
                    root: false,
                },
                interactive_session_incarnation: "inc-1".into(),
                local_ceiling_revision: 1,
                unattended_command_execution: false,
                capabilities: ready_capabilities,
                context_references: Vec::new(),
            },
            now,
        )
        .unwrap();

    let tools = SignalAiAgentTools::new(
        db.clone(),
        registry.clone(),
        connections.clone(),
        Arc::new(SignalRemoteToolPendingStore::default()),
        "old-host".into(),
        "device-1".into(),
        "owner".into(),
        None,
        None,
        None,
        None,
        None,
        Some(desk_agent_protocol::computer_use::ObjectRef {
            token: "tok".into(),
            snapshot_id: "snap".into(),
            object_kind: desk_agent_protocol::computer_use::ObjectKind::Window,
            expires_at: "2099-01-01T00:00:00Z".into(),
        }),
        Some(desk_agent_protocol::computer_use::ObjectRef {
            token: "outlook".into(),
            snapshot_id: "snap".into(),
            object_kind: desk_agent_protocol::computer_use::ObjectKind::Window,
            expires_at: "2099-01-01T00:00:00Z".into(),
        }),
        "run-ver".into(),
        "turn".into(),
        desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
        1,
        vec![],
        30_000,
    );
    tools
        .bind_original_input(
            1,
            desk_diagnose_core::input_read_context::ReadContextSelection {
                external_issues: Vec::new(),
                external_issue_sources: Vec::new(),
                tool_names: vec!["read_system_info".into()],
                expires_at: None,
                terminal_outputs: Vec::new(),
                object_attachments: vec![],
                live_targets: vec![],
            },
            desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                connection_id: "gateway".into(),
                connection_revision: 1,
                model_id: "test".into(),
                profile_revision: 1,
            },
            None,
        )
        .unwrap();
    let ctx = ExecContext {
        agent_turn_fence: None,
        conversation_id: "run-ver".into(),
        turn_id: "turn".into(),
        tool_call_id: "call-1".into(),
        actor_id: "owner".into(),
        policy_revision: desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
        scope,
        connection_id: None,
    };

    // 1. read_dispatch (Edge) rejects api_version=0 before issuing grants.
    let read_err = tools
        .authorize_and_invoke_inner(&ToolCall {
            id: "c-read".into(),
            name: "read_system_info".into(),
            arguments_json: "{}".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(read_err.kind, AgentErrorKind::UnsupportedCapability);

    // 2. command rejects api_version=0.
    let cmd_err = tools
        .authorize_and_execute_command_inner(
            &ToolCall {
                id: "c-cmd".into(),
                name: desk_diagnose_core::exec_tools::EXEC_TOOL_NAME.into(),
                arguments_json: r#"{"shell":"bash","command":"echo hi"}"#.into(),
            },
            &ctx,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(cmd_err.kind, AgentErrorKind::UnsupportedCapability);

    // 3. semantic_action rejects api_version=0.
    let sem_err = tools
        .authorize_and_execute_semantic_action_inner(
            &desk_diagnose_core::resolved_call::ResolvedCall::fixture(&ToolCall {
                id: "c-sem".into(),
                name: desk_diagnose_core::application_launch::TOOL_NAME.into(),
                arguments_json: r#"{"target":{"kind":"macos_bundle","value":"/System/Applications/Calculator.app"}}"#.into(),
            }),
            &ctx,
        )
        .await
        .unwrap_err();
    assert_eq!(sem_err.kind, AgentErrorKind::UnsupportedCapability);

    // 4. browser rejects api_version=0.
    let br_err = tools
        .authorize_and_execute_browser_inner(
            &desk_diagnose_core::resolved_call::ResolvedCall::fixture(&ToolCall {
                id: "c-br".into(),
                name: "browser_open_page".into(),
                arguments_json: r#"{"url":"https://example.com"}"#.into(),
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(br_err.kind, AgentErrorKind::UnsupportedCapability);

    // 5. artifact rejects api_version=0.
    let art_err = tools
        .authorize_and_execute_artifact_inner(
            &desk_diagnose_core::resolved_call::ResolvedCall::fixture(&ToolCall {
                id: "c-art".into(),
                name: "create_word_report".into(),
                arguments_json: r#"{"title":"Report","filename":"report.docx"}"#.into(),
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(art_err.kind, AgentErrorKind::UnsupportedCapability);

    // 6. outlook rejects api_version=0.
    let out_err = tools
        .authorize_and_execute_outlook_handoff_inner(
            &desk_diagnose_core::resolved_call::ResolvedCall::fixture(&ToolCall {
                id: "c-out".into(),
                name: "prepare_outlook_draft".into(),
                arguments_json: "{}".into(),
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(out_err.kind, AgentErrorKind::UnsupportedCapability);

    // 7. application::resolve_candidate rejects api_version=0.
    let app_err = crate::remote_tool_edge::application::resolve_candidate(
        &connections,
        "old-host",
        "owner",
        "device-1",
        &LaunchApplicationRequest {
            target: ApplicationTarget {
                kind: ApplicationTargetKind::MacosBundle,
                value: "/System/Applications/Calculator.app".into(),
            },
            args: vec![],
            cwd: None,
            run_as_admin: false,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(app_err.kind, AgentErrorKind::UnsupportedCapability);

    // 8. directory::resolve_candidate rejects api_version=0.
    let dir_err = crate::remote_tool_edge::directory::resolve_candidate(
        &connections,
        "old-host",
        "owner",
        "device-1",
        &FileDirectoryResolveParams::Path {
            path: "/tmp".into(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(dir_err.kind, AgentErrorKind::UnsupportedCapability);

    // 9. document_preview::render_page rejects api_version=0.
    let doc_err = crate::remote_tool_edge::document_preview::render_page(
        &connections,
        "old-host",
        "owner",
        "device-1",
        "run-ver",
        "prev-1",
        1,
    )
    .await
    .unwrap_err();
    assert_eq!(doc_err.kind, AgentErrorKind::UnsupportedCapability);

    // 10. invoke_inner rejects api_version=0.
    let sys_cap = registry.capability_for_tool("read_system_info").unwrap();
    let sys_prov = registry
        .provider_for_capability(&sys_cap.wire.capability_id)
        .unwrap();
    let now_ms = jiff::Timestamp::now().as_millisecond() as u64;
    let grant = CapabilityGrant {
        schema_version: CAPABILITY_GRANT_SCHEMA_VERSION,
        grant_id: "g-1".into(),
        actor_id: "owner".into(),
        run_id: "run-ver".into(),
        input_revision: 1,
        surface: ProductSurface::OssPersonalOwner,
        target_device_id: "device-1".into(),
        target_session_id: None,
        provider_id: sys_prov.wire.provider_id.clone(),
        capability_id: sys_cap.wire.capability_id.clone(),
        tool_name: "read_system_info".into(),
        tool_schema_version: sys_cap.wire.input_schema_version,
        effect: sys_cap.wire.effect,
        risk_tier: CapabilityRiskTier::R0,
        resource_scope: vec!["target:current_device".into()],
        operation_scope: vec!["observe".into()],
        export_destinations: vec![],
        allowed_envelope_ids: vec![],
        use_policy: CapabilityGrantUsePolicy::Reusable,
        canonical_input_digest_sha256: None,
        issued_by: CapabilityGrantIssuer::UserDecision,
        issued_at_unix_ms: now_ms,
        remaining_uses: 3,
        limits: CapabilityGrantLimits {
            max_bytes_per_call: sys_cap.wire.limits.max_output_bytes,
            max_items_per_call: sys_cap.wire.limits.max_objects,
            max_calls: 3,
        },
        policy_revision: desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
        readiness_revision: 1,
        revoked_at_unix_ms: None,
        revoked_reason: None,
    };
    let inv_err = tools
        .invoke_inner(
            &ToolCall {
                id: "c-inv".into(),
                name: "read_system_info".into(),
                arguments_json: "{}".into(),
            },
            &grant.limits,
            &desk_diagnose_core::file_model_input::CallAuthority::Grant(grant.grant_id.clone()),
            u64::MAX,
            Vec::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(inv_err.error.kind, AgentErrorKind::UnsupportedCapability);

    // Zero capability grants were persisted across any rejected call.
    assert!(
        crate::entity::agent_capability_grant::Entity::find()
            .all(&db)
            .await
            .unwrap()
            .is_empty()
    );

    // Central capability bypasses target version check cleanly (fails later at SSRF/input validation, never UnsupportedCapability).
    let central_err = tools
        .authorize_and_invoke_inner(&ToolCall {
            id: "c-web".into(),
            name: desk_diagnose_core::web_research::WEB_FETCH_TOOL_NAME.into(),
            arguments_json: r#"{"url":"http://127.0.0.1/"}"#.into(),
        })
        .await
        .unwrap_err();
    assert_ne!(central_err.kind, AgentErrorKind::UnsupportedCapability);

    // Targetless invocation bypasses target version check cleanly.
    let targetless_tools = SignalAiAgentTools::new(
        db,
        registry,
        connections,
        Arc::new(SignalRemoteToolPendingStore::default()),
        "old-host".into(),
        String::new(),
        "owner".into(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        "run-ver".into(),
        "turn".into(),
        desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
        1,
        vec![],
        30_000,
    );
    let targetless_err = targetless_tools
        .authorize_and_invoke_inner(&ToolCall {
            id: "c-targetless".into(),
            name: "read_system_info".into(),
            arguments_json: "{}".into(),
        })
        .await
        .unwrap_err();
    assert_ne!(targetless_err.kind, AgentErrorKind::UnsupportedCapability);
}
