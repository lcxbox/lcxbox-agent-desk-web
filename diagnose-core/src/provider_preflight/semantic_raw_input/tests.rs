use super::*;
use crate::ai_agent::*;
use desk_agent_protocol::computer_use::{
    RawInputKey, RawInputMouseButton, RawInputScreenContext, RawInputStep,
};
use serde_json::json;

fn now() -> u64 {
    1_800_000_000_000
}

fn action() -> RawInputAction {
    RawInputAction {
        screen: RawInputScreenContext {
            display: r"\\.\DISPLAY1".into(),
            width: 1920,
            height: 1080,
            dpi_x: 96,
            dpi_y: 96,
        },
        observation_id: None,
        step: RawInputStep::Click {
            x: 100,
            y: 200,
            button: RawInputMouseButton::Primary,
        },
    }
}

fn call(action: RawInputAction) -> ToolCall {
    ToolCall {
        id: "call".into(),
        name: EXECUTE_CONFIRMED_RAW_INPUT_TOOL.into(),
        arguments_json: json!({
            "target": {
                "token": "edge-only-application",
                "snapshot_id": "snapshot",
                "object_kind": "application",
                "expires_at": desk_utils::datetime::rfc3339(jiff::Timestamp::from_millisecond((now() + 60_000) as i64)
                    .unwrap())
            },
            "action": action
        })
        .to_string(),
    }
}

#[test]
fn both_orchestrators_derive_one_exact_r3_raw_input_authority() {
    let registry = ai_agent_provider_registry();
    for action in [
        action(),
        RawInputAction {
            step: RawInputStep::KeyPress {
                key: RawInputKey::Enter,
            },
            ..action()
        },
        RawInputAction {
            step: RawInputStep::TypeText {
                text: "bounded text".into(),
            },
            ..action()
        },
        RawInputAction {
            step: RawInputStep::Scroll {
                horizontal: 0,
                vertical: 120,
            },
            ..action()
        },
    ] {
        let call = call(action.clone());
        for surface in [
            ProductSurface::OssPersonalOwner,
            ProductSurface::ManagerPersonalOwner,
        ] {
            let input = RawInputCallPreflight::build(&registry, surface, &call, now()).unwrap();
            assert_eq!(input.action(), &action);
            let subject = ProviderCallSubject {
                actor_id: "owner",
                run_id: "run",
                input_revision: 1,
                target_device_id: "device",
                policy_revision: 1,
                readiness_revision: 7,
                now_unix_ms: now(),
            };
            let authority = input.grant_call(&subject).unwrap();
            assert_eq!(authority.surface, surface);
            assert_eq!(authority.risk_tier, CapabilityRiskTier::R3);
            assert_eq!(
                authority.resource_scope,
                fresh_object_resource_scope(std::slice::from_ref(input.target()))
            );
            assert_eq!(authority.operation_scope, ["use_selected_object"]);
            assert_eq!(authority.item_count, 1);
            assert!(authority.export_destinations.is_empty());
        }
    }
}

#[test]
fn raw_input_decoder_rejects_changed_authority_and_unbounded_inputs() {
    for case in 0..9 {
        let mut call = call(action());
        let mut value: serde_json::Value = serde_json::from_str(&call.arguments_json).unwrap();
        match case {
            0 => value["target"]["object_kind"] = json!("ui_element"),
            1 => value["target"]["token"] = json!(" "),
            2 => value["target"]["snapshot_id"] = json!(""),
            3 => value["target"]["token"] = json!(""),
            4 => value["action"]["screen"]["width"] = json!(0),
            5 => value["action"]["step"]["params"]["x"] = json!(1920),
            6 => {
                value["action"]["step"] =
                    json!({"kind":"type_text","params":{"text":"x".repeat(4097)}})
            }
            7 => value["risk_tier"] = json!("r0"),
            _ => call.name = EXECUTE_CONFIRMED_UI_ACTION_TOOL.into(),
        }
        call.arguments_json = value.to_string();
        assert!(raw_input_from_call(&call).is_err(), "case {case}");
    }
}

#[test]
fn raw_input_reference_deadline_and_subject_facts_are_not_renewed() {
    let registry = ai_agent_provider_registry();
    let call = call(action());
    let input = RawInputCallPreflight::build(
        &registry,
        ProductSurface::ManagerPersonalOwner,
        &call,
        now(),
    )
    .unwrap();
    assert_eq!(input.valid_until_unix_ms(), u64::MAX);
    assert!(
        RawInputCallPreflight::build(
            &registry,
            ProductSurface::ManagerPersonalOwner,
            &call,
            now() + 60_000
        )
        .is_ok()
    );
    for (policy, revision, clock) in [(0, 7, now()), (1, 0, now()), (1, 7, 0)] {
        assert!(
            input
                .grant_call(&ProviderCallSubject {
                    actor_id: "owner",
                    run_id: "run",
                    input_revision: 1,
                    target_device_id: "device",
                    policy_revision: policy,
                    readiness_revision: revision,
                    now_unix_ms: clock,
                })
                .is_err()
        );
    }
}

#[test]
fn macos_raw_input_requires_direct_untruncated_screen_observation_and_rejects_restored_attachments()
{
    use crate::chat::{ChatMessage, ChatRole, ToolCallRef};
    use desk_agent_protocol::data_lineage::*;

    let registry = ai_agent_provider_registry();
    let display = "display:69733248";
    let screen_json = json!({"ReadContext":{"ScreenCaptureCurrent":{
        "display": display, "width": 1440, "height": 900, "dpi_x": 96, "dpi_y": 96,
        "format": "png", "window": null, "window_geometry": null, "image": [], "truncated": false,
        "frame_observation": {
            "observation_id": "obs-live-1",
            "stream_generation": 0,
            "received_at_unix_ms": now(),
            "receipt_age_ms": 0,
            "source_timestamp_ns": null,
            "freshness": "fresh",
            "output_reference": null
        }
    }}})
    .to_string();

    let mut assistant = ChatMessage::text("a1", ChatRole::Assistant, "");
    assistant.tool_calls.push(ToolCallRef {
        id: "screen-1".into(),
        name: crate::tool_names::READ_CURRENT_SCREEN.into(),
        arguments_json: "{}".into(),
    });
    let mut screen_msg = ChatMessage::tool_result("r1", "screen-1", screen_json)
        .with_image("data:image/png;base64,AQID");
    let bytes = crate::model_egress::message_content_bytes(&screen_msg).unwrap();
    screen_msg.data_envelope = Some(DataEnvelope {
        schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
        envelope_id: "env-screen-1".into(),
        content: ContentRef::EphemeralObservation {
            observation_id: "obs-live-1".into(),
            size_bytes: bytes.len() as u64,
            expires_at_unix_ms: now() + 60_000,
        },
        provenance: DataProvenance {
            source_provider_id: CURRENT_SCREEN_PROVIDER_ID.into(),
            source_tool_name: crate::tool_names::READ_CURRENT_SCREEN.into(),
            source_object_id: Some("dev-1".into()),
            source_envelope_ids: vec![],
        },
        sensitivity: Sensitivity::Sensitive,
        allowed_destinations: vec![],
        retention: RetentionBoundary {
            expires_at_unix_ms: None,
            delete_with_run: true,
        },
    });
    let mut history = vec![assistant.clone(), screen_msg.clone()];

    // Missing observation_id on macOS is rejected.
    let missing_obs = RawInputAction {
        screen: RawInputScreenContext {
            display: display.into(),
            width: 1440,
            height: 900,
            dpi_x: 96,
            dpi_y: 96,
        },
        observation_id: None,
        step: RawInputStep::Click {
            x: 100,
            y: 200,
            button: RawInputMouseButton::Primary,
        },
    };
    assert!(
        RawInputCallPreflight::from_history(
            &registry,
            ProductSurface::OssPersonalOwner,
            &call(missing_obs.clone()),
            &history,
            "macos",
            now(),
        )
        .is_err()
    );
    // Windows allows missing observation_id when no observation_id is supplied.
    assert!(
        RawInputCallPreflight::from_history(
            &registry,
            ProductSurface::OssPersonalOwner,
            &call(missing_obs),
            &history,
            "windows",
            now(),
        )
        .is_ok()
    );

    // Valid macOS call succeeds against live image message AND after strip_session_images.
    let valid_macos = RawInputAction {
        observation_id: Some("obs-live-1".into()),
        screen: RawInputScreenContext {
            display: display.into(),
            width: 1440,
            height: 900,
            dpi_x: 96,
            dpi_y: 96,
        },
        step: RawInputStep::Click {
            x: 100,
            y: 200,
            button: RawInputMouseButton::Primary,
        },
    };
    assert!(
        RawInputCallPreflight::from_history(
            &registry,
            ProductSurface::ManagerPersonalOwner,
            &call(valid_macos.clone()),
            &history,
            "macos",
            now(),
        )
        .is_ok()
    );
    crate::image_input::strip_session_images(&mut history);
    assert!(
        RawInputCallPreflight::from_history(
            &registry,
            ProductSurface::ManagerPersonalOwner,
            &call(valid_macos.clone()),
            &history,
            "macos",
            now(),
        )
        .is_ok()
    );

    // Mismatched geometry or expired observation fails closed.
    let mut bad_dim = valid_macos.clone();
    bad_dim.screen.width = 1280;
    assert!(
        RawInputCallPreflight::from_history(
            &registry,
            ProductSurface::OssPersonalOwner,
            &call(bad_dim),
            &history,
            "macos",
            now(),
        )
        .is_err()
    );
    assert!(
        RawInputCallPreflight::from_history(
            &registry,
            ProductSurface::OssPersonalOwner,
            &call(valid_macos.clone()),
            &history,
            "macos",
            now() + 60_001,
        )
        .is_err()
    );

    // Restored attachment message (`read_conversation_attachment`) cannot pass as fresh observation.
    let mut restored_call = ChatMessage::text("a2", ChatRole::Assistant, "");
    restored_call.tool_calls.push(ToolCallRef {
        id: "att-call-1".into(),
        name: crate::conversation_attachment::READ_ATTACHMENT_TOOL.into(),
        arguments_json: r#"{"attachment_id":"att-1"}"#.into(),
    });
    let mut restored_msg = screen_msg;
    restored_msg.tool_call_id = Some("att-call-1".into());
    let restored_history = vec![restored_call, restored_msg];
    assert!(
        RawInputCallPreflight::from_history(
            &registry,
            ProductSurface::OssPersonalOwner,
            &call(valid_macos),
            &restored_history,
            "macos",
            now(),
        )
        .is_err()
    );
}
