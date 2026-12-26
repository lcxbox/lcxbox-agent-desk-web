use super::*;
use desk_agent_protocol::{AgentError, AgentErrorKind};
use desk_diagnose_core::chat::ModelTurn;
use desk_diagnose_core::seam::TurnSink;
use std::sync::Arc;

struct OkSeam;

#[async_trait::async_trait(?Send)]
impl ModelSeam for OkSeam {
    async fn call(
        &self,
        request: ModelRequest,
        _sink: &mut dyn TurnSink,
    ) -> Result<ModelTurn, AgentError> {
        let visual = request.messages[0].has_images();
        assert_eq!(request.use_case, ModelUseCase::Probe);
        assert_eq!(request.caller_output_hard_cap, None);
        Ok(ModelTurn {
            stop_reason: desk_diagnose_core::chat::StopReason::EndTurn,
            text: if visual { "LCXL7F" } else { "pong" }.into(),
            ..Default::default()
        })
    }
}

struct ErrSeam;
struct BlindSeam;

#[async_trait::async_trait(?Send)]
impl ModelSeam for BlindSeam {
    async fn call(
        &self,
        _request: ModelRequest,
        _sink: &mut dyn TurnSink,
    ) -> Result<ModelTurn, AgentError> {
        Ok(ModelTurn {
            stop_reason: desk_diagnose_core::chat::StopReason::EndTurn,
            text: "I received your request".into(),
            ..Default::default()
        })
    }
}

#[async_trait::async_trait(?Send)]
impl ModelSeam for ErrSeam {
    async fn call(
        &self,
        _request: ModelRequest,
        _sink: &mut dyn TurnSink,
    ) -> Result<ModelTurn, AgentError> {
        Err(AgentError {
            kind: AgentErrorKind::Internal,
            message: "boom".into(),
            retryable: false,
            safe_for_model: true,
            error_code: None,
        })
    }
}

fn stored_main() -> ModelProviderConfig {
    ModelProviderConfig {
        config_instance: "inst-1".into(),
        wire_protocol: Some(WireProtocol::OpenAiChatCompletions),
        model: Some("saved-model".into()),
        supports_image_input: false,
        base_url: Some("https://saved.example/v1".into()),
        api_key: Some("saved-key".into()),
        max_context_tokens: Some(131_072),
        ..Default::default()
    }
}

#[test]
fn draft_probe_rejects_endpoint_drift_without_new_key_and_rejects_clear_key() {
    let stored = stored_main();
    let profiles = crate::gateway_profiles::MainGatewayProfilesConfig::default();

    // Same normalized endpoint reuses stored key and is eligible for observation.
    let prepared = prepare_probe(
        &stored,
        &profiles,
        32_768,
        ProviderTestParams::Draft {
            reasoning_contract: Default::default(),
            anthropic_prefix_binding: false,
            wire_protocol: WireProtocol::OpenAiChatCompletions,
            model: "saved-model".into(),
            supports_image_input: false,
            base_url: "HTTPS://SAVED.EXAMPLE:443/v1///".into(),
            request_options: serde_json::json!({}),
            output_limit_field: OutputLimitField::MaxTokens,
            runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
            max_context_tokens: 131_072,
            response_format: ResponseFormatMode::JsonObject,
            api_key: None,
        },
    )
    .unwrap();
    assert_eq!(prepared.candidate.api_key.as_deref(), Some("saved-key"));
    assert!(prepared.eligible_for_observation);

    // Changing response_format marks eligible_for_observation = false.
    let tuned = prepare_probe(
        &stored,
        &profiles,
        32_768,
        ProviderTestParams::Draft {
            reasoning_contract: Default::default(),
            anthropic_prefix_binding: false,
            wire_protocol: WireProtocol::OpenAiChatCompletions,
            model: "saved-model".into(),
            supports_image_input: false,
            base_url: "https://saved.example/v1".into(),
            request_options: serde_json::json!({}),
            output_limit_field: OutputLimitField::MaxTokens,
            runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
            max_context_tokens: 131_072,
            response_format: ResponseFormatMode::JsonSchema,
            api_key: None,
        },
    )
    .unwrap();
    assert!(!tuned.eligible_for_observation);

    // Changing base_url without supplying api_key is rejected.
    assert!(
        prepare_probe(
            &stored,
            &profiles,
            32_768,
            ProviderTestParams::Draft {
                reasoning_contract: Default::default(),
                anthropic_prefix_binding: false,
                wire_protocol: WireProtocol::OpenAiChatCompletions,
                model: "saved-model".into(),
                supports_image_input: false,
                base_url: "https://other.example/v1".into(),
                request_options: serde_json::json!({}),
                output_limit_field: OutputLimitField::MaxTokens,
                runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
                max_context_tokens: 131_072,
                response_format: ResponseFormatMode::JsonObject,
                api_key: None,
            },
        )
        .is_err()
    );

    // Passing empty api_key (clearing) forbids probing.
    assert!(
        prepare_probe(
            &stored,
            &profiles,
            32_768,
            ProviderTestParams::Draft {
                reasoning_contract: Default::default(),
                anthropic_prefix_binding: false,
                wire_protocol: WireProtocol::OpenAiChatCompletions,
                model: "saved-model".into(),
                supports_image_input: false,
                base_url: "https://saved.example/v1".into(),
                request_options: serde_json::json!({}),
                output_limit_field: OutputLimitField::MaxTokens,
                runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
                max_context_tokens: 131_072,
                response_format: ResponseFormatMode::JsonObject,
                api_key: Some(String::new()),
            },
        )
        .is_err()
    );
}

#[test]
fn probe_request_enum_rejects_unknown_fields_and_saved_profile_forbids_unkeyed_borrow() {
    assert!(
        serde_json::from_value::<ProviderTestParams>(serde_json::json!({
            "target": "saved_profile",
            "profile_id": uuid::Uuid::new_v4().to_string(),
            "expected_profiles_revision": "1",
            "wire_protocol": "open_ai_chat_completions",
            "model": "m",
            "supports_image_input": false,
            "request_options": {},
            "reasoning_contract": "conservative",
            "anthropic_prefix_binding": false,
            "output_limit_field": "max_tokens",
            "runtime_max_output_tokens": 4096,
            "max_context_tokens": 131072,
            "response_format": "json_object"
        }))
        .is_err()
    );

    let stored = stored_main();
    let draft_id = uuid::Uuid::new_v4().to_string();
    let profiles = crate::gateway_profiles::MainGatewayProfilesConfig {
        revision: 2,
        active_profile_id: None,
        profiles: vec![SavedMainGatewayProfile {
            id: draft_id.clone(),
            name: "Unkeyed".into(),
            wire_protocol: WireProtocol::OpenAiChatCompletions,
            model: "m".into(),
            base_url: "https://saved.example/v1".into(),
            output_limit_field: OutputLimitField::MaxTokens,
            max_context_tokens: 131_072,
            api_key: None,
            supports_image_input: false,
            reasoning_contract: Default::default(),
            anthropic_prefix_binding: false,
            profile_schema_version: MODEL_PROFILE_SCHEMA_VERSION,
            request_options: serde_json::json!({}),
            runtime_max_output_tokens: 4096,
            response_format: ResponseFormatMode::JsonObject,
        }],
    };
    assert!(
        prepare_probe(
            &stored,
            &profiles,
            32_768,
            ProviderTestParams::SavedProfile {
                profile_id: draft_id,
                expected_profiles_revision: "2".into(),
                model: "m".into(),
                supports_image_input: false,
                request_options: serde_json::json!({}),
                reasoning_contract: Default::default(),
                anthropic_prefix_binding: false,
                output_limit_field: OutputLimitField::MaxTokens,
                runtime_max_output_tokens: 4096,
                max_context_tokens: 131_072,
                response_format: ResponseFormatMode::JsonObject,
            },
        )
        .is_err()
    );
}

#[test]
fn shared_oss_profile_rejects_manual_thinking_above_completion_cap() {
    let config = ModelProviderConfig {
        wire_protocol: Some(WireProtocol::AnthropicMessages),
        model: Some("claude-custom".into()),
        base_url: Some("https://api.example".into()),
        api_key: Some("secret".into()),
        request_options: serde_json::json!({
            "thinking": {"type": "enabled", "budget_tokens": 600}
        }),
        output_limit_field: OutputLimitField::MaxTokens,
        runtime_max_output_tokens: 4096,
        max_context_tokens: Some(131_072),
        ..Default::default()
    };

    let error = validate_shared_profile(&config, 512)
        .expect_err("the singleton must remain valid for terminal completion");
    assert!(error.to_string().contains("effective output limit (512)"));
}

#[tokio::test]
async fn probe_dto_omits_sample_and_provenance() {
    let dto = run_probe(&OkSeam, false, ProbeObservationStatus::SavedCurrent)
        .await
        .expect("probe ok");
    let json = serde_json::to_value(&dto).unwrap();
    assert!(json.get("sample").is_none());
    assert!(json.get("provenance").is_none());
    assert_eq!(json["observation_status"], "saved_current");
    assert_eq!(dto.validated_capabilities, vec!["text"]);
}

#[tokio::test]
async fn probe_error_surfaces_upstream_reason_as_business_failure() {
    let err = run_probe(&ErrSeam, false, ProbeObservationStatus::CandidateOnly)
        .await
        .expect_err("probe should fail");
    assert!(matches!(err, DeskSignalError::CustomError(_)));
    assert!(
        err.to_string().contains("boom"),
        "the upstream reason should pass through: {err}"
    );
}

#[tokio::test]
async fn visual_probe_proves_image_access() {
    let dto = run_probe(&OkSeam, true, ProbeObservationStatus::SavedCurrent)
        .await
        .expect("visual probe ok");
    assert_eq!(dto.validated_capabilities, vec!["text", "image_input"]);
}

#[tokio::test]
async fn visual_probe_rejects_a_non_marker_response() {
    let error = run_probe(&BlindSeam, true, ProbeObservationStatus::SavedCurrent)
        .await
        .expect_err("a generic reply does not prove image access");
    assert!(error.to_string().contains("did not prove image access"));
}

#[tokio::test]
async fn probe_observes_final_validation_once_in_its_candidate_scope() {
    use desk_diagnose_core::chat::StopReason;
    use desk_diagnose_core::model_observability::*;
    use std::cell::Cell;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Recorder(Mutex<Vec<ObservationEvent>>);
    impl ObservabilitySeam for Recorder {
        fn submit(&self, event: ObservationEvent) {
            self.0.lock().unwrap().push(event);
        }
    }
    struct ObservedProbe {
        context: ObservationContext,
        turn: Option<ModelTurn>,
        calls: Cell<usize>,
    }
    #[async_trait::async_trait(?Send)]
    impl ModelSeam for ObservedProbe {
        fn observation_context(
            &self,
            use_case: ModelUseCase,
            origin: Origin,
        ) -> Option<ObservationContext> {
            assert_eq!(use_case, ModelUseCase::Probe);
            assert_eq!(origin, Origin::User);
            Some(self.context.clone())
        }
        async fn call(
            &self,
            request: ModelRequest,
            _: &mut dyn TurnSink,
        ) -> Result<ModelTurn, AgentError> {
            self.calls.set(self.calls.get() + 1);
            let context = request.observation.unwrap();
            assert_eq!(context.attribution.surface, Surface::Probe);
            assert_eq!(
                context.attribution.configuration_scope,
                ConfigurationScope::Candidate
            );
            let mut dial = RequestObservation::new(context, request.messages.len(), 0);
            dial.outbound(1_001);
            if let Some(turn) = &self.turn {
                dial.finish(RequestOutcome::Returned, OutputOutcome::NotEvaluated, 1_002);
                Ok(turn.clone())
            } else {
                dial.finish(
                    RequestOutcome::TransportError,
                    OutputOutcome::NotEvaluated,
                    1_002,
                );
                Err(AgentError {
                    kind: AgentErrorKind::TransportError,
                    message: "upstream unavailable".into(),
                    retryable: false,
                    safe_for_model: true,
                    error_code: None,
                })
            }
        }
    }
    for (text, vision, stop, expected, success) in [
        (
            Some("pong"),
            false,
            StopReason::EndTurn,
            Some(OutputOutcome::Accepted),
            true,
        ),
        (
            Some("LCXL7F"),
            true,
            StopReason::EndTurn,
            Some(OutputOutcome::Accepted),
            true,
        ),
        (
            Some("private wrong marker"),
            true,
            StopReason::EndTurn,
            Some(OutputOutcome::InvalidStructuredOutput),
            false,
        ),
        (
            Some(""),
            false,
            StopReason::EndTurn,
            Some(OutputOutcome::EmptyResponse),
            false,
        ),
        (
            Some(""),
            false,
            StopReason::MaxTokens,
            Some(OutputOutcome::OutputTruncated),
            false,
        ),
        (
            Some("pong"),
            false,
            StopReason::MaxTokens,
            Some(OutputOutcome::OutputTruncated),
            false,
        ),
        (None, false, StopReason::EndTurn, None, false),
    ] {
        let recorder = Arc::new(Recorder::default());
        let turn = text.map(|text| {
            let mut turn = ModelTurn {
                text: text.into(),
                stop_reason: stop,
                ..Default::default()
            };
            turn.provider_meta.reasoning_observed = stop == StopReason::MaxTokens;
            turn
        });
        let probe = ObservedProbe {
            context: ObservationContext::new(
                "actual_probe".into(),
                1_000,
                Attribution {
                    provider_id: "candidate".into(),
                    model_id: "candidate".into(),
                    model_name: "model".into(),
                    configuration_revision: "2".into(),
                    contract_revision: "1".into(),
                    surface: Surface::Agent,
                    purpose: Purpose::Probe,
                    origin: Origin::User,
                    configuration_scope: ConfigurationScope::Local,
                    protocol: Protocol::OpenAiChatCompletions,
                },
                recorder.clone(),
            ),
            turn,
            calls: Cell::new(0),
        };
        assert_eq!(
            run_probe(&probe, vision, ProbeObservationStatus::CandidateOnly)
                .await
                .is_ok(),
            success
        );
        assert_eq!(probe.calls.get(), 1);
        let events = recorder.0.lock().unwrap();
        let outputs: Vec<_> = events
            .iter()
            .filter(|event| event.phase == ObservationPhase::Output)
            .collect();
        assert_eq!(outputs.len(), usize::from(expected.is_some()));
        if let Some(expected) = expected {
            assert!(
                matches!(&outputs[0].payload, ObservationPayload::Call(call) if call.output == expected)
            );
        }
        assert!(
            events
                .iter()
                .all(|event| event.attribution.purpose == Purpose::Probe
                    && !matches!(
                        &event.payload,
                        ObservationPayload::Tool(_) | ObservationPayload::Operation(_)
                    ))
        );
        assert!(
            !serde_json::to_string(&*events)
                .unwrap()
                .contains("private wrong marker")
        );
    }
}

async fn test_db() -> crate::config::connection::DatabaseConnection {
    use sea_orm::{ConnectionTrait, Schema};
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    let schema = Schema::new(db.get_database_backend());
    db.execute(&schema.create_table_from_entity(crate::entity::model_probe_observation::Entity))
        .await
        .unwrap();
    db.execute(
        &schema.create_table_from_entity(crate::entity::approval_model_probe_observation::Entity),
    )
    .await
    .unwrap();
    db
}

struct BarrierSeam {
    started: tokio::sync::Notify,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait(?Send)]
impl ModelSeam for BarrierSeam {
    async fn call(
        &self,
        _request: ModelRequest,
        _sink: &mut dyn TurnSink,
    ) -> Result<ModelTurn, AgentError> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(ModelTurn {
            stop_reason: desk_diagnose_core::chat::StopReason::EndTurn,
            text: "pong".into(),
            ..Default::default()
        })
    }
}

#[actix_web::test]
async fn gateway_profiles_crud_large_revisions_state2_policies_and_same_content_switch() {
    let db = test_db().await;
    // Seed large (> 2^53) revisions directly into config to verify canonical decimal string round-trip.
    db.config_context()
        .update::<_, sea_orm::DbErr, _>(|cfg| {
            cfg.ai_gateway.connection_revision = 9_007_199_254_740_993;
            cfg.ai_gateway.profile_revision = 9_007_199_254_740_994;
            cfg.ai_gateway.configuration_revision = 9_007_199_254_740_995;
            cfg.ai_gateway_profiles.revision = 9_007_199_254_740_996;
            Ok(Some(()))
        })
        .await
        .unwrap();

    let snap = get_model_provider_on(&db).await.unwrap();
    assert_eq!(snap.active.connection_revision, "9007199254740993");
    assert_eq!(snap.profiles.revision, "9007199254740996");

    // Stale expected_profiles_revision conflicts on create.
    assert!(
        create_model_provider_profile_on(
            &db,
            CreateMainGatewayProfileRequest {
                expected_profiles_revision: "9007199254740995".into(),
                expected_connection_revision: None,
                expected_profile_revision: None,
                expected_configuration_revision: None,
                activate: false,
                name: "Bad".into(),
                wire_protocol: WireProtocol::OpenAiChatCompletions,
                model: "m1".into(),
                supports_image_input: false,
                base_url: "https://api.example/v1".into(),
                api_key: ApiKeyInput::Set {
                    value: "sk-one".into()
                },
                request_options: None,
                reasoning_contract: None,
                anthropic_prefix_binding: None,
                output_limit_field: OutputLimitField::MaxTokens,
                runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
                max_context_tokens: 131_072,
                response_format: ResponseFormatMode::JsonObject,
            },
        )
        .await
        .is_err()
    );

    // Create + activate profile P1.
    let snap = create_model_provider_profile_on(
        &db,
        CreateMainGatewayProfileRequest {
            expected_profiles_revision: snap.profiles.revision.clone(),
            expected_connection_revision: Some(snap.active.connection_revision.clone()),
            expected_profile_revision: Some(snap.active.profile_revision.clone()),
            expected_configuration_revision: Some(snap.active.configuration_revision.clone()),
            activate: true,
            name: "Primary".into(),
            wire_protocol: WireProtocol::AnthropicMessages,
            model: "m1".into(),
            supports_image_input: false,
            base_url: "https://api.example/v1".into(),
            api_key: ApiKeyInput::Set {
                value: "sk-one".into(),
            },
            request_options: None,
            reasoning_contract: None,
            anthropic_prefix_binding: None,
            output_limit_field: OutputLimitField::MaxTokens,
            runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
            max_context_tokens: 131_072,
            response_format: ResponseFormatMode::JsonObject,
        },
    )
    .await
    .unwrap();
    let p1_id = snap.profiles.active_profile_id.clone().unwrap();
    assert_eq!(snap.active.model.as_deref(), Some("m1"));
    assert!(snap.active.api_key_set);

    // Probe current saved active gateway -> SavedCurrent.
    let (stored, profiles, max_out) = {
        let s = db.config_read().await;
        (
            model_provider::project_from_snapshot(&s),
            s.ai_gateway_profiles.clone(),
            s.terminal_completion.max_output_tokens,
        )
    };
    let prepared = prepare_probe(
        &stored,
        &profiles,
        max_out,
        ProviderTestParams::SavedProfile {
            profile_id: p1_id.clone(),
            expected_profiles_revision: snap.profiles.revision.clone(),
            model: "m1".into(),
            supports_image_input: false,
            request_options: serde_json::json!({}),
            reasoning_contract: Default::default(),
            anthropic_prefix_binding: false,
            output_limit_field: OutputLimitField::MaxTokens,
            runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
            max_context_tokens: 131_072,
            response_format: ResponseFormatMode::JsonObject,
        },
    )
    .unwrap();
    let probe_res = execute_prepared_probe(&db, prepared, &OkSeam)
        .await
        .unwrap();
    assert_eq!(
        probe_res.observation_status,
        ProbeObservationStatus::SavedCurrent
    );

    // Enable native_tool_loading after SavedCurrent probe.
    let snap = update_model_provider_on(
        &db,
        ModelProviderUpdate {
            expected_connection_revision: Some(snap.active.connection_revision.clone()),
            expected_profile_revision: Some(snap.active.profile_revision.clone()),
            expected_configuration_revision: Some(snap.active.configuration_revision.clone()),
            expected_profiles_revision: Some(snap.profiles.revision.clone()),
            expected_native_tool_loading: Some(false),
            native_tool_loading: Some(true),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(snap.active.native_tool_loading);

    // Create P2 with CopyFromActive and identical normalized endpoint + settings -> switch preserves native_tool_loading & observation!
    let snap = create_model_provider_profile_on(
        &db,
        CreateMainGatewayProfileRequest {
            expected_profiles_revision: snap.profiles.revision.clone(),
            expected_connection_revision: Some(snap.active.connection_revision.clone()),
            expected_profile_revision: Some(snap.active.profile_revision.clone()),
            expected_configuration_revision: Some(snap.active.configuration_revision.clone()),
            activate: false,
            name: "Clone".into(),
            wire_protocol: WireProtocol::AnthropicMessages,
            model: "m1".into(),
            supports_image_input: false,
            base_url: "HTTPS://API.EXAMPLE:443/v1///".into(),
            api_key: ApiKeyInput::CopyFromActive {},
            request_options: None,
            reasoning_contract: None,
            anthropic_prefix_binding: None,
            output_limit_field: OutputLimitField::MaxTokens,
            runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
            max_context_tokens: 131_072,
            response_format: ResponseFormatMode::JsonObject,
        },
    )
    .await
    .unwrap();
    let p2_id = snap
        .profiles
        .profiles
        .iter()
        .find(|p| p.id != p1_id)
        .unwrap()
        .id
        .clone();
    let snap = activate_model_provider_profile_on(
        &db,
        p2_id.clone(),
        ActivateMainGatewayProfileRequest {
            expected_profiles_revision: snap.profiles.revision.clone(),
            expected_connection_revision: snap.active.connection_revision.clone(),
            expected_profile_revision: snap.active.profile_revision.clone(),
            expected_configuration_revision: snap.active.configuration_revision.clone(),
        },
    )
    .await
    .unwrap();
    assert!(snap.active.native_tool_loading);
    assert!(
        snap.active
            .probe_observation
            .as_ref()
            .is_some_and(|o| o.current)
    );

    // Delete active profile P2: keeps live ai_gateway intact while unbinding active_profile_id.
    let snap = delete_model_provider_profile_on(&db, p2_id, &snap.profiles.revision)
        .await
        .unwrap();
    assert_eq!(snap.profiles.active_profile_id, None);
    assert_eq!(snap.active.model.as_deref(), Some("m1"));
    assert!(snap.active.api_key_set);

    // Clear api_key -> enters State 2; policy update in State 2 still succeeds!
    let snap = update_model_provider_on(
        &db,
        ModelProviderUpdate {
            expected_connection_revision: Some(snap.active.connection_revision.clone()),
            expected_profile_revision: Some(snap.active.profile_revision.clone()),
            expected_configuration_revision: Some(snap.active.configuration_revision.clone()),
            expected_profiles_revision: Some(snap.profiles.revision.clone()),
            api_key: Some(String::new()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!snap.active.api_key_set);
    assert_eq!(snap.active.model.as_deref(), Some("m1"));

    let snap = update_model_provider_on(
        &db,
        ModelProviderUpdate {
            expected_connection_revision: Some(snap.active.connection_revision.clone()),
            expected_profile_revision: Some(snap.active.profile_revision.clone()),
            expected_configuration_revision: Some(snap.active.configuration_revision.clone()),
            expected_profiles_revision: Some(snap.profiles.revision.clone()),
            exec_enabled: Some(true),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(snap.active.exec_enabled);
    assert!(!snap.active.api_key_set);

    // Stale exec_enabled / old revision write fails cleanly.
    assert!(
        update_model_provider_on(
            &db,
            ModelProviderUpdate {
                expected_connection_revision: Some(snap.active.connection_revision.clone()),
                expected_profile_revision: Some(snap.active.profile_revision.clone()),
                expected_configuration_revision: Some("1".into()),
                expected_profiles_revision: Some(snap.profiles.revision.clone()),
                exec_enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .is_err()
    );

    // Endpoint drift without api_key fails for CopyFromActive & CopyFromProfile.
    assert!(
        create_model_provider_profile_on(
            &db,
            CreateMainGatewayProfileRequest {
                expected_profiles_revision: snap.profiles.revision.clone(),
                expected_connection_revision: None,
                expected_profile_revision: None,
                expected_configuration_revision: None,
                activate: false,
                name: "DriftCopy".into(),
                wire_protocol: WireProtocol::OpenAiChatCompletions,
                model: "m1".into(),
                supports_image_input: false,
                base_url: "https://other.example/v1".into(),
                api_key: ApiKeyInput::CopyFromProfile {
                    profile_id: p1_id.clone()
                },
                request_options: None,
                reasoning_contract: None,
                anthropic_prefix_binding: None,
                output_limit_field: OutputLimitField::MaxTokens,
                runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
                max_context_tokens: 131_072,
                response_format: ResponseFormatMode::JsonObject,
            },
        )
        .await
        .is_err()
    );
}

#[actix_web::test]
async fn controlled_probe_race_marks_observation_stale_when_active_gateway_changes_mid_flight() {
    let db = test_db().await;
    let snap = get_model_provider_on(&db).await.unwrap();
    let snap = create_model_provider_profile_on(
        &db,
        CreateMainGatewayProfileRequest {
            expected_profiles_revision: snap.profiles.revision,
            expected_connection_revision: Some(snap.active.connection_revision),
            expected_profile_revision: Some(snap.active.profile_revision),
            expected_configuration_revision: Some(snap.active.configuration_revision),
            activate: true,
            name: "RaceA".into(),
            wire_protocol: WireProtocol::OpenAiChatCompletions,
            model: "m-race".into(),
            supports_image_input: false,
            base_url: "https://race.example/v1".into(),
            api_key: ApiKeyInput::Set {
                value: "sk-race".into(),
            },
            request_options: None,
            reasoning_contract: None,
            anthropic_prefix_binding: None,
            output_limit_field: OutputLimitField::MaxTokens,
            runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
            max_context_tokens: 131_072,
            response_format: ResponseFormatMode::JsonObject,
        },
    )
    .await
    .unwrap();
    let p_id = snap.profiles.active_profile_id.clone().unwrap();
    let (stored, profiles, max_out) = {
        let s = db.config_read().await;
        (
            model_provider::project_from_snapshot(&s),
            s.ai_gateway_profiles.clone(),
            s.terminal_completion.max_output_tokens,
        )
    };
    let prepared = prepare_probe(
        &stored,
        &profiles,
        max_out,
        ProviderTestParams::SavedProfile {
            profile_id: p_id.clone(),
            expected_profiles_revision: snap.profiles.revision.clone(),
            model: "m-race".into(),
            supports_image_input: false,
            request_options: serde_json::json!({}),
            reasoning_contract: Default::default(),
            anthropic_prefix_binding: false,
            output_limit_field: OutputLimitField::MaxTokens,
            runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
            max_context_tokens: 131_072,
            response_format: ResponseFormatMode::JsonObject,
        },
    )
    .unwrap();
    assert!(prepared.eligible_for_observation);

    let release = Arc::new(tokio::sync::Notify::new());
    let seam = Arc::new(BarrierSeam {
        started: tokio::sync::Notify::new(),
        release: release.clone(),
    });
    let db_probe = db.clone();
    let seam_probe = seam.clone();
    let handle = actix_web::rt::spawn(async move {
        execute_prepared_probe(&db_probe, prepared, &*seam_probe).await
    });
    seam.started.notified().await;

    // Concurrent edit mutates active model while probe is paused at barrier.
    let updated = update_model_provider_on(
        &db,
        ModelProviderUpdate {
            expected_connection_revision: Some(snap.active.connection_revision),
            expected_profile_revision: Some(snap.active.profile_revision),
            expected_configuration_revision: Some(snap.active.configuration_revision),
            expected_profiles_revision: Some(snap.profiles.revision),
            model: Some("m-edited".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    release.notify_one();

    let result = handle.await.unwrap().unwrap();
    assert_eq!(result.observation_status, ProbeObservationStatus::Stale);
    assert!(
        get_model_provider_on(&db)
            .await
            .unwrap()
            .active
            .probe_observation
            .is_none()
    );
    assert_eq!(updated.active.model.as_deref(), Some("m-edited"));
}

#[actix_web::test]
async fn update_profile_syncs_active_clears_key_and_rejects_stale_revisions() {
    let db = test_db().await;
    let snap = get_model_provider_on(&db).await.unwrap();
    let snap = create_model_provider_profile_on(
        &db,
        CreateMainGatewayProfileRequest {
            expected_profiles_revision: snap.profiles.revision,
            expected_connection_revision: Some(snap.active.connection_revision),
            expected_profile_revision: Some(snap.active.profile_revision),
            expected_configuration_revision: Some(snap.active.configuration_revision),
            activate: true,
            name: "ActiveProfile".into(),
            wire_protocol: WireProtocol::OpenAiChatCompletions,
            model: "m-active-1".into(),
            supports_image_input: false,
            base_url: "https://active.example/v1".into(),
            api_key: ApiKeyInput::Set {
                value: "sk-active-1".into(),
            },
            request_options: None,
            reasoning_contract: None,
            anthropic_prefix_binding: None,
            output_limit_field: OutputLimitField::MaxTokens,
            runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
            max_context_tokens: 131_072,
            response_format: ResponseFormatMode::JsonObject,
        },
    )
    .await
    .unwrap();
    let active_id = snap.profiles.active_profile_id.clone().unwrap();

    // Create an inactive profile so we can test updating both inactive and active profiles,
    // plus cross-profile activation conflict.
    let snap = create_model_provider_profile_on(
        &db,
        CreateMainGatewayProfileRequest {
            expected_profiles_revision: snap.profiles.revision,
            expected_connection_revision: None,
            expected_profile_revision: None,
            expected_configuration_revision: None,
            activate: false,
            name: "StandbyProfile".into(),
            wire_protocol: WireProtocol::OpenAiResponses,
            model: "m-standby-1".into(),
            supports_image_input: true,
            base_url: "https://standby.example/v1".into(),
            api_key: ApiKeyInput::Set {
                value: "sk-standby-1".into(),
            },
            request_options: None,
            reasoning_contract: None,
            anthropic_prefix_binding: None,
            output_limit_field: OutputLimitField::MaxOutputTokens,
            runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
            max_context_tokens: 131_072,
            response_format: ResponseFormatMode::JsonSchema,
        },
    )
    .await
    .unwrap();
    let standby_id = snap
        .profiles
        .profiles
        .iter()
        .find(|p| p.id != active_id)
        .unwrap()
        .id
        .clone();
    let stale_profiles_rev = "1".to_string();

    // 1. POST /profiles (activate=true) rejects stale expected_profiles_revision.
    assert!(
        create_model_provider_profile_on(
            &db,
            CreateMainGatewayProfileRequest {
                expected_profiles_revision: stale_profiles_rev.clone(),
                expected_connection_revision: Some(snap.active.connection_revision.clone()),
                expected_profile_revision: Some(snap.active.profile_revision.clone()),
                expected_configuration_revision: Some(snap.active.configuration_revision.clone()),
                activate: true,
                name: "StaleCreate".into(),
                wire_protocol: WireProtocol::OpenAiChatCompletions,
                model: "m-stale".into(),
                supports_image_input: false,
                base_url: "https://stale.example/v1".into(),
                api_key: ApiKeyInput::Set {
                    value: "sk-stale".into(),
                },
                request_options: None,
                reasoning_contract: None,
                anthropic_prefix_binding: None,
                output_limit_field: OutputLimitField::MaxTokens,
                runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
                max_context_tokens: 131_072,
                response_format: ResponseFormatMode::JsonObject,
            },
        )
        .await
        .is_err()
    );

    // 2. POST /profiles/{id}/activate (different content) rejects stale expected_profiles_revision.
    assert!(
        activate_model_provider_profile_on(
            &db,
            standby_id.clone(),
            ActivateMainGatewayProfileRequest {
                expected_profiles_revision: stale_profiles_rev.clone(),
                expected_connection_revision: snap.active.connection_revision.clone(),
                expected_profile_revision: snap.active.profile_revision.clone(),
                expected_configuration_revision: snap.active.configuration_revision.clone(),
            },
        )
        .await
        .is_err()
    );

    // 3. Updating an inactive profile preserves the active gateway untouched.
    let snap_after_standby_edit = update_model_provider_profile_on(
        &db,
        standby_id.clone(),
        UpdateMainGatewayProfileRequest {
            expected_profiles_revision: snap.profiles.revision.clone(),
            expected_connection_revision: None,
            expected_profile_revision: None,
            expected_configuration_revision: None,
            name: "StandbyProfileRenamed".into(),
            wire_protocol: WireProtocol::OpenAiResponses,
            model: "m-standby-2".into(),
            supports_image_input: true,
            base_url: "HTTPS://STANDBY.EXAMPLE:443/v1/".into(),
            api_key: None,
            request_options: serde_json::json!({}),
            reasoning_contract: ReasoningContract::Conservative,
            anthropic_prefix_binding: false,
            output_limit_field: OutputLimitField::MaxOutputTokens,
            runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
            max_context_tokens: 131_072,
            response_format: ResponseFormatMode::JsonSchema,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        snap_after_standby_edit.active.model.as_deref(),
        Some("m-active-1")
    );
    assert_eq!(
        snap_after_standby_edit.active.connection_revision,
        snap.active.connection_revision
    );
    let edited_standby = snap_after_standby_edit
        .profiles
        .profiles
        .iter()
        .find(|p| p.id == standby_id)
        .unwrap();
    assert_eq!(edited_standby.model, "m-standby-2");
    assert_eq!(edited_standby.base_url, "https://standby.example/v1");
    assert!(edited_standby.api_key_set);

    // 4. Updating the active profile syncs changes directly into [ai_gateway].
    let snap_after_active_edit = update_model_provider_profile_on(
        &db,
        active_id.clone(),
        UpdateMainGatewayProfileRequest {
            expected_profiles_revision: snap_after_standby_edit.profiles.revision.clone(),
            expected_connection_revision: Some(
                snap_after_standby_edit.active.connection_revision.clone(),
            ),
            expected_profile_revision: Some(
                snap_after_standby_edit.active.profile_revision.clone(),
            ),
            expected_configuration_revision: Some(
                snap_after_standby_edit
                    .active
                    .configuration_revision
                    .clone(),
            ),
            name: "ActiveProfile".into(),
            wire_protocol: WireProtocol::OpenAiChatCompletions,
            model: "m-active-2".into(),
            supports_image_input: true,
            base_url: "HTTPS://ACTIVE.EXAMPLE:443/v1/".into(),
            api_key: None,
            request_options: serde_json::json!({}),
            reasoning_contract: ReasoningContract::Conservative,
            anthropic_prefix_binding: false,
            output_limit_field: OutputLimitField::MaxTokens,
            runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
            max_context_tokens: 65_536,
            response_format: ResponseFormatMode::JsonSchema,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        snap_after_active_edit.active.model.as_deref(),
        Some("m-active-2")
    );
    assert_eq!(
        snap_after_active_edit.active.base_url.as_deref(),
        Some("https://active.example/v1")
    );
    assert!(snap_after_active_edit.active.supports_image_input);
    assert!(snap_after_active_edit.active.api_key_set);

    // 5. SavedProfile probe using pre-edit expected_profiles_revision is rejected.
    {
        let s = db.config_read().await;
        let stored = model_provider::project_from_snapshot(&s);
        let profiles = s.ai_gateway_profiles.clone();
        let max_out = s.terminal_completion.max_output_tokens;
        assert!(
            prepare_probe(
                &stored,
                &profiles,
                max_out,
                ProviderTestParams::SavedProfile {
                    profile_id: active_id.clone(),
                    expected_profiles_revision: snap_after_standby_edit.profiles.revision,
                    model: "m-active-1".into(),
                    supports_image_input: false,
                    request_options: serde_json::json!({}),
                    reasoning_contract: Default::default(),
                    anthropic_prefix_binding: false,
                    output_limit_field: OutputLimitField::MaxTokens,
                    runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
                    max_context_tokens: 131_072,
                    response_format: ResponseFormatMode::JsonObject,
                },
            )
            .is_err()
        );
    }

    // 6. Clearing api_key on an active profile clears [ai_gateway].api_key and unbinds active_profile_id.
    let cleared = update_model_provider_profile_on(
        &db,
        active_id.clone(),
        UpdateMainGatewayProfileRequest {
            expected_profiles_revision: snap_after_active_edit.profiles.revision,
            expected_connection_revision: Some(snap_after_active_edit.active.connection_revision),
            expected_profile_revision: Some(snap_after_active_edit.active.profile_revision),
            expected_configuration_revision: Some(
                snap_after_active_edit.active.configuration_revision,
            ),
            name: "ActiveProfile".into(),
            wire_protocol: WireProtocol::OpenAiChatCompletions,
            model: "m-active-2".into(),
            supports_image_input: true,
            base_url: "https://active.example/v1".into(),
            api_key: Some(String::new()),
            request_options: serde_json::json!({}),
            reasoning_contract: ReasoningContract::Conservative,
            anthropic_prefix_binding: false,
            output_limit_field: OutputLimitField::MaxTokens,
            runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
            max_context_tokens: 65_536,
            response_format: ResponseFormatMode::JsonSchema,
        },
    )
    .await
    .unwrap();
    assert!(!cleared.active.api_key_set);
    assert!(cleared.profiles.active_profile_id.is_none());
    let cleared_profile = cleared
        .profiles
        .profiles
        .iter()
        .find(|p| p.id == active_id)
        .unwrap();
    assert!(!cleared_profile.api_key_set);
}
