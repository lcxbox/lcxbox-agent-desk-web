use super::*;
use crate::ai_agent::*;
use serde_json::json;

fn now() -> u64 {
    1_800_000_000_000
}
fn call(action: UiSemanticAction) -> ToolCall {
    ToolCall { id: "call".into(), name: EXECUTE_CONFIRMED_UI_ACTION_TOOL.into(),
        arguments_json: json!({"application":{"token":"app","snapshot_id":"apps","object_kind":"application","expires_at":desk_utils::datetime::rfc3339(jiff::Timestamp::from_millisecond((now()+60_000) as i64).unwrap())},"target":{"token":"edge-only-reference","snapshot_id":"snapshot",
            "object_kind":"ui_element","expires_at":desk_utils::datetime::rfc3339(jiff::Timestamp::from_millisecond((now()+60_000) as i64).unwrap())},
            "action":action}).to_string() }
}

#[test]
fn both_orchestrators_derive_application_ui_authority_for_the_same_bounded_actions() {
    let registry = ai_agent_provider_registry();
    for action in [
        UiSemanticAction::Invoke,
        UiSemanticAction::Select,
        UiSemanticAction::Focus,
        UiSemanticAction::Toggle { desired: true },
        UiSemanticAction::SetExpanded { desired: true },
        UiSemanticAction::SetExpanded { desired: false },
        UiSemanticAction::SetRangeValue { value: -37.5 },
        UiSemanticAction::SetValue {
            value: "test value".into(),
        },
        UiSemanticAction::Scroll {
            horizontal: 0,
            vertical: 2,
        },
    ] {
        let call = call(action.clone());
        for surface in [
            ProductSurface::OssPersonalOwner,
            ProductSurface::ManagerPersonalOwner,
        ] {
            let input = UiCallPreflight::build(&registry, surface, &call, now()).unwrap();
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
            assert_eq!(authority.risk_tier, CapabilityRiskTier::R2);
            assert_eq!(
                authority.resource_scope,
                crate::application_ui::resource(&input.application)
            );
            assert_eq!(
                authority.operation_scope,
                [crate::application_ui::operation(&action)]
            );
            assert!(authority.export_destinations.is_empty());
            assert_eq!(
                authority.canonical_input_digest_sha256,
                format!(
                    "{:x}",
                    Sha256::digest(input.canonical_input_json().as_bytes())
                )
            );
        }
    }
}

#[test]
fn ui_decoder_rejects_non_ui_targets_extra_authority_and_unbounded_actions() {
    for case in 0..12 {
        let mut call = call(UiSemanticAction::Invoke);
        let mut value: serde_json::Value = serde_json::from_str(&call.arguments_json).unwrap();
        match case {
            0 => value["target"]["object_kind"] = json!("browser_surface"),
            1 => value["target"]["token"] = json!(" "),
            2 => value["target"]["token"] = json!(""),
            3 => value["risk_tier"] = json!("r0"),
            4 => {
                value["action"] = json!({"kind":"scroll","params":{"horizontal":0,"vertical":300}})
            }
            5 => {
                value["action"] =
                    json!({"kind":"set_value","params":{"value":"x".repeat(16*1024+1)}})
            }
            6 => call.name = "browser_open_page".into(),
            7 => value["target"]["snapshot_id"] = json!(""),
            8 => value["scope"] = json!(["arbitrary"]),
            9 => {
                value.as_object_mut().unwrap().remove("application");
            }
            10 => value["application"] = json!(null),
            _ => value["application"]["object_kind"] = json!("ui_element"),
        }
        call.arguments_json = value.to_string();
        assert!(ui_action_from_call(&call).is_err(), "case {case}");
    }
}

#[test]
fn numeric_and_expansion_actions_keep_their_exact_type_and_target() {
    let num = UiSemanticAction::SetRangeValue {
        value: 37.5_f64.next_up(),
    };
    let expand = UiSemanticAction::SetExpanded { desired: true };
    assert_eq!(crate::application_ui::operation(&num), "ui:set_range_value");
    assert_eq!(crate::application_ui::operation(&expand), "ui:set_expanded");
    assert_eq!(ui_action_from_call(&call(num.clone())).unwrap().1, num);
    let registry = ai_agent_provider_registry();
    let digest = |a| {
        UiCallPreflight::build(
            &registry,
            ProductSurface::ManagerPersonalOwner,
            &call(a),
            now(),
        )
        .unwrap()
        .canonical_input_digest_sha256
    };
    assert_ne!(
        digest(num),
        digest(UiSemanticAction::SetRangeValue { value: 37.5 })
    );
    assert_ne!(
        digest(expand),
        digest(UiSemanticAction::SetExpanded { desired: false })
    );
    for action in [
        json!({"kind":"set_range_value","params":{"value":"37.5"}}),
        json!({"kind":"set_range_value","params":{"value":9007199254740993_u64}}),
        json!({"kind":"set_range_value","params":{"value":-9007199254740993_i64}}),
        json!({"kind":"set_range_value","params":{"value":null}}),
        json!({"kind":"set_expanded","params":{"desired":1}}),
        json!({"kind":"set_expanded","params":{"value":true}}),
    ] {
        let mut c = call(UiSemanticAction::Invoke);
        let mut v: serde_json::Value = serde_json::from_str(&c.arguments_json).unwrap();
        v["action"] = action;
        c.arguments_json = v.to_string();
        assert!(ui_action_from_call(&c).is_err(), "{c:?}");
    }
}

#[test]
fn semantic_scroll_accepts_only_nonempty_discrete_axis_amounts() {
    for horizontal in [i32::MIN, -3, -2, -1, 0, 1, 2, 3, i32::MAX] {
        for vertical in [-3, -2, -1, 0, 1, 2, 3] {
            let valid = (-2..=2).contains(&horizontal)
                && (-2..=2).contains(&vertical)
                && (horizontal != 0 || vertical != 0);
            assert_eq!(
                ui_action_from_call(&call(UiSemanticAction::Scroll {
                    horizontal,
                    vertical
                }))
                .is_ok(),
                valid
            );
        }
    }
}

#[test]
fn original_ui_reference_deadline_and_policy_are_checked_without_renewal() {
    let registry = ai_agent_provider_registry();
    let call = call(UiSemanticAction::Invoke);
    let input = UiCallPreflight::build(
        &registry,
        ProductSurface::ManagerPersonalOwner,
        &call,
        now(),
    )
    .unwrap();
    assert_eq!(input.valid_until_unix_ms(), u64::MAX);
    assert!(
        UiCallPreflight::build(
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
                    now_unix_ms: clock
                })
                .is_err()
        );
    }
}

#[test]
fn malformed_action_returns_the_required_shape_and_can_be_corrected() {
    let mut input = call(UiSemanticAction::Invoke);
    let mut value: serde_json::Value = serde_json::from_str(&input.arguments_json).unwrap();
    value["action"] = json!({"kind":"set_value","value":"meeting"});
    input.arguments_json = value.to_string();
    let err = ui_action_from_call(&input).unwrap_err();
    assert_eq!(err.kind, AgentErrorKind::InvalidInput);
    assert!(err.message.contains(r#""params":{"value":"text"}"#));
    assert!(err.message.contains("does not mean the target expired"));
    value["action"] = json!({"kind":"set_value","params":{"value":"meeting"}});
    input.arguments_json = value.to_string();
    assert!(
        matches!(ui_action_from_call(&input).unwrap().1, UiSemanticAction::SetValue { value } if value == "meeting")
    );
}
