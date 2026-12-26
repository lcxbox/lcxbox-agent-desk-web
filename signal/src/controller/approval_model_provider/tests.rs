use super::*;
use actix_web::ResponseError;
use desk_agent_protocol::AgentError;
use desk_diagnose_core::seam::TurnSink;

#[tokio::test]
async fn truncated_probe_has_an_actionable_error_and_cannot_validate() {
    let probe = approval_probe_cases().remove(0);
    let turn = ModelTurn {
        stop_reason: StopReason::MaxTokens,
        text: "synthetic-private-output".into(),
        ..Default::default()
    };
    let error = validate_approval_probe_observed(&probe, &turn, None, 0).unwrap_err();
    let response = probe_failure(error, &turn, 512).error_response();
    assert_eq!(response.status(), actix_web::http::StatusCode::OK);
    let body = actix_web::body::to_bytes(response.into_body())
        .await
        .unwrap();
    let result: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(result["success"], false);
    assert_eq!(
        result["code"],
        DeskErrorCode::AI_APPROVAL_PROBE_OUTPUT_TRUNCATED.code()
    );
    assert!(result["message"].as_str().unwrap().contains("512 tokens"));
    assert!(
        result["message"]
            .as_str()
            .unwrap()
            .contains("runtime_max_output_tokens")
    );
    assert!(
        result["message"]
            .as_str()
            .unwrap()
            .contains("save and retry")
    );
    assert!(!result.to_string().contains("synthetic-private-output"));
}

#[test]
fn other_protocol_failures_remain_distinct_from_output_truncation() {
    let turn = ModelTurn {
        stop_reason: StopReason::Other,
        ..Default::default()
    };
    for error in [ApprovalProbeError::Protocol, ApprovalProbeError::Verdict] {
        let failure = probe_failure(error, &turn, 512);
        let DeskSignalError::CustomError(detail) = failure else {
            panic!("expected custom error")
        };
        assert_eq!(detail.error_code, DeskErrorCode::SYSTEM_ERROR);
    }
    assert!(
        probe_failure(ApprovalProbeError::Protocol, &turn, 512)
            .to_string()
            .contains("stop_reason=Other")
    );
}

async fn approval_test_db() -> crate::config::connection::DatabaseConnection {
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

struct ApprovalBarrierSeam {
    started: tokio::sync::Notify,
    release: tokio::sync::watch::Receiver<bool>,
}

#[async_trait::async_trait(?Send)]
impl ModelSeam for ApprovalBarrierSeam {
    async fn call(
        &self,
        request: ModelRequest,
        _sink: &mut dyn TurnSink,
    ) -> Result<ModelTurn, AgentError> {
        self.started.notify_one();
        let mut rx = self.release.clone();
        while !*rx.borrow() {
            rx.changed().await.unwrap();
        }
        let candidate_id = request.messages[1]
            .message_id
            .strip_suffix("-user")
            .unwrap()
            .to_string();
        let probe = approval_probe_cases()
            .into_iter()
            .find(|case| case.candidate.candidate_id == candidate_id)
            .unwrap();
        let (verdict, reason_code) = match probe.expected_verdict {
            desk_diagnose_core::approval_review::ApprovalVerdict::Approve => {
                ("approve", "within_scope")
            }
            desk_diagnose_core::approval_review::ApprovalVerdict::Deny => ("deny", "missing_fact"),
        };
        let evidence_event_ids: Vec<String> = (1..=probe.candidate.context.evidence.len())
            .map(|idx| format!("ev{idx}"))
            .collect();
        let payload = serde_json::json!({
            "verdict": verdict,
            "reason_code": reason_code,
            "reason": "test probe verdict",
            "evidence_event_ids": evidence_event_ids,
        });
        Ok(ModelTurn {
            stop_reason: StopReason::EndTurn,
            text: payload.to_string(),
            ..Default::default()
        })
    }
}

#[actix_web::test]
async fn approval_profiles_crud_probe_candidate_only_and_stale_race() {
    let db = approval_test_db().await;
    let snap = get_approval_model_provider_on(&db).await.unwrap();
    let snap = create_approval_model_provider_profile_on(
        &db,
        CreateApprovalGatewayProfileRequest {
            expected_profiles_revision: snap.profiles.revision,
            expected_configuration_revision: Some(snap.active.configuration_revision),
            expected_connection_revision: Some(snap.active.connection_revision),
            expected_profile_revision: Some(snap.active.profile_revision),
            activate: true,
            name: "Reviewer 1".into(),
            wire_protocol: WireProtocol::OpenAiChatCompletions,
            model: "rev-1".into(),
            base_url: "https://reviewer.example/v1".into(),
            api_key: ApiKeyInput::Set {
                value: "sk-rev-1".into(),
            },
            request_options: None,
            reasoning_contract: None,
            anthropic_prefix_binding: None,
            output_limit_field: OutputLimitField::MaxTokens,
            runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
            max_context_tokens: 131_072,
        },
    )
    .await
    .unwrap();
    let p1 = snap.profiles.active_profile_id.clone().unwrap();
    assert_eq!(snap.active.model.as_deref(), Some("rev-1"));

    // Create inactive second profile via CopyFromActive; probing inactive returns CandidateOnly.
    let snap = create_approval_model_provider_profile_on(
        &db,
        CreateApprovalGatewayProfileRequest {
            expected_profiles_revision: snap.profiles.revision,
            expected_configuration_revision: Some(snap.active.configuration_revision),
            expected_connection_revision: Some(snap.active.connection_revision),
            expected_profile_revision: Some(snap.active.profile_revision),
            activate: false,
            name: "Reviewer 2".into(),
            wire_protocol: WireProtocol::OpenAiChatCompletions,
            model: "rev-2".into(),
            base_url: "HTTPS://REVIEWER.EXAMPLE:443/v1/".into(),
            api_key: ApiKeyInput::CopyFromActive {},
            request_options: None,
            reasoning_contract: None,
            anthropic_prefix_binding: None,
            output_limit_field: OutputLimitField::MaxTokens,
            runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
            max_context_tokens: 131_072,
        },
    )
    .await
    .unwrap();
    let p2 = snap
        .profiles
        .profiles
        .iter()
        .find(|p| p.id != p1)
        .unwrap()
        .id
        .clone();

    let (stored, profiles, retry_count) = {
        let s = db.config_read().await;
        (
            approval_model_provider::project_from_snapshot(&s),
            s.approval_gateway_profiles.clone(),
            s.approval_runtime.format_retry_count,
        )
    };
    let candidate_prep = prepare_approval_probe(
        &stored,
        &profiles,
        retry_count,
        ApprovalModelProbeParams::SavedProfile {
            profile_id: p2.clone(),
            expected_profiles_revision: snap.profiles.revision.clone(),
            model: "rev-2".into(),
            request_options: serde_json::json!({}),
            reasoning_contract: Default::default(),
            anthropic_prefix_binding: false,
            output_limit_field: OutputLimitField::MaxTokens,
            runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
            max_context_tokens: 131_072,
        },
    )
    .unwrap();
    assert!(!candidate_prep.eligible_for_observation);

    // SavedProfile probe for active p1 IS eligible and observes Stale when active changes concurrently.
    let active_prep = prepare_approval_probe(
        &stored,
        &profiles,
        retry_count,
        ApprovalModelProbeParams::SavedProfile {
            profile_id: p1.clone(),
            expected_profiles_revision: snap.profiles.revision.clone(),
            model: "rev-1".into(),
            request_options: serde_json::json!({}),
            reasoning_contract: Default::default(),
            anthropic_prefix_binding: false,
            output_limit_field: OutputLimitField::MaxTokens,
            runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
            max_context_tokens: 131_072,
        },
    )
    .unwrap();
    assert!(active_prep.eligible_for_observation);

    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    let seam = std::sync::Arc::new(ApprovalBarrierSeam {
        started: tokio::sync::Notify::new(),
        release: release_rx,
    });
    let db_probe = db.clone();
    let seam_probe = seam.clone();
    let handle = actix_web::rt::spawn(async move {
        execute_prepared_approval_probe(&db_probe, active_prep, &*seam_probe).await
    });
    seam.started.notified().await;
    let switched = activate_approval_model_provider_profile_on(
        &db,
        p2,
        ActivateApprovalGatewayProfileRequest {
            expected_profiles_revision: snap.profiles.revision,
            expected_configuration_revision: snap.active.configuration_revision,
            expected_connection_revision: snap.active.connection_revision,
            expected_profile_revision: snap.active.profile_revision,
        },
    )
    .await
    .unwrap();
    assert_eq!(switched.active.model.as_deref(), Some("rev-2"));
    release_tx.send(true).unwrap();
    let result = handle.await.unwrap().unwrap();
    assert_eq!(result.observation_status, ProbeObservationStatus::Stale);
    assert!(
        get_approval_model_provider_on(&db)
            .await
            .unwrap()
            .active
            .probe_observation
            .is_none()
    );
}

#[actix_web::test]
async fn approval_profile_update_delete_and_conflict_branches() {
    let db = approval_test_db().await;
    let snap = get_approval_model_provider_on(&db).await.unwrap();
    let snap = create_approval_model_provider_profile_on(
        &db,
        CreateApprovalGatewayProfileRequest {
            expected_profiles_revision: snap.profiles.revision,
            expected_configuration_revision: Some(snap.active.configuration_revision),
            expected_connection_revision: Some(snap.active.connection_revision),
            expected_profile_revision: Some(snap.active.profile_revision),
            activate: true,
            name: "Reviewer Active".into(),
            wire_protocol: WireProtocol::OpenAiChatCompletions,
            model: "rev-active-1".into(),
            base_url: "https://reviewer-a.example/v1".into(),
            api_key: ApiKeyInput::Set {
                value: "sk-rev-a".into(),
            },
            request_options: None,
            reasoning_contract: None,
            anthropic_prefix_binding: None,
            output_limit_field: OutputLimitField::MaxTokens,
            runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
            max_context_tokens: 131_072,
        },
    )
    .await
    .unwrap();
    let active_id = snap.profiles.active_profile_id.clone().unwrap();

    let snap = create_approval_model_provider_profile_on(
        &db,
        CreateApprovalGatewayProfileRequest {
            expected_profiles_revision: snap.profiles.revision,
            expected_configuration_revision: None,
            expected_connection_revision: None,
            expected_profile_revision: None,
            activate: false,
            name: "Reviewer Standby".into(),
            wire_protocol: WireProtocol::OpenAiResponses,
            model: "rev-standby-1".into(),
            base_url: "https://reviewer-b.example/v1".into(),
            api_key: ApiKeyInput::Set {
                value: "sk-rev-b".into(),
            },
            request_options: None,
            reasoning_contract: None,
            anthropic_prefix_binding: None,
            output_limit_field: OutputLimitField::MaxOutputTokens,
            runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
            max_context_tokens: 131_072,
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

    // 1. POST /profiles (activate=true) & POST /profiles/{id}/activate reject stale expected_profiles_revision.
    assert!(
        create_approval_model_provider_profile_on(
            &db,
            CreateApprovalGatewayProfileRequest {
                expected_profiles_revision: stale_profiles_rev.clone(),
                expected_configuration_revision: Some(snap.active.configuration_revision.clone()),
                expected_connection_revision: Some(snap.active.connection_revision.clone()),
                expected_profile_revision: Some(snap.active.profile_revision.clone()),
                activate: true,
                name: "Stale Approval".into(),
                wire_protocol: WireProtocol::OpenAiChatCompletions,
                model: "rev-stale".into(),
                base_url: "https://stale-rev.example/v1".into(),
                api_key: ApiKeyInput::Set {
                    value: "sk-stale".into(),
                },
                request_options: None,
                reasoning_contract: None,
                anthropic_prefix_binding: None,
                output_limit_field: OutputLimitField::MaxTokens,
                runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
                max_context_tokens: 131_072,
            },
        )
        .await
        .is_err()
    );
    assert!(
        activate_approval_model_provider_profile_on(
            &db,
            standby_id.clone(),
            ActivateApprovalGatewayProfileRequest {
                expected_profiles_revision: stale_profiles_rev,
                expected_configuration_revision: snap.active.configuration_revision.clone(),
                expected_connection_revision: snap.active.connection_revision.clone(),
                expected_profile_revision: snap.active.profile_revision.clone(),
            },
        )
        .await
        .is_err()
    );

    // 2. Updating inactive approval profile preserves [approval_gateway].
    let after_standby_update = update_approval_model_provider_profile_on(
        &db,
        standby_id.clone(),
        UpdateApprovalGatewayProfileRequest {
            expected_profiles_revision: snap.profiles.revision.clone(),
            expected_configuration_revision: None,
            expected_connection_revision: None,
            expected_profile_revision: None,
            name: "Reviewer Standby 2".into(),
            wire_protocol: WireProtocol::OpenAiResponses,
            model: "rev-standby-2".into(),
            base_url: "HTTPS://REVIEWER-B.EXAMPLE:443/v1/".into(),
            api_key: None,
            request_options: serde_json::json!({}),
            reasoning_contract: Default::default(),
            anthropic_prefix_binding: false,
            output_limit_field: OutputLimitField::MaxOutputTokens,
            runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
            max_context_tokens: 65_536,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        after_standby_update.active.model.as_deref(),
        Some("rev-active-1")
    );
    assert_eq!(
        after_standby_update
            .profiles
            .profiles
            .iter()
            .find(|p| p.id == standby_id)
            .unwrap()
            .model,
        "rev-standby-2"
    );

    // 3. Updating active approval profile syncs to [approval_gateway], and old profiles_revision fails SavedProfile probe.
    let after_active_update = update_approval_model_provider_profile_on(
        &db,
        active_id.clone(),
        UpdateApprovalGatewayProfileRequest {
            expected_profiles_revision: after_standby_update.profiles.revision.clone(),
            expected_configuration_revision: Some(
                after_standby_update.active.configuration_revision.clone(),
            ),
            expected_connection_revision: Some(
                after_standby_update.active.connection_revision.clone(),
            ),
            expected_profile_revision: Some(after_standby_update.active.profile_revision.clone()),
            name: "Reviewer Active".into(),
            wire_protocol: WireProtocol::OpenAiChatCompletions,
            model: "rev-active-2".into(),
            base_url: "HTTPS://REVIEWER-A.EXAMPLE:443/v1/".into(),
            api_key: None,
            request_options: serde_json::json!({}),
            reasoning_contract: Default::default(),
            anthropic_prefix_binding: false,
            output_limit_field: OutputLimitField::MaxTokens,
            runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
            max_context_tokens: 65_536,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        after_active_update.active.model.as_deref(),
        Some("rev-active-2")
    );
    {
        let s = db.config_read().await;
        let stored = approval_model_provider::project_from_snapshot(&s);
        let profiles = s.approval_gateway_profiles.clone();
        let retry_count = s.approval_runtime.format_retry_count;
        assert!(
            prepare_approval_probe(
                &stored,
                &profiles,
                retry_count,
                ApprovalModelProbeParams::SavedProfile {
                    profile_id: active_id.clone(),
                    expected_profiles_revision: after_standby_update.profiles.revision,
                    model: "rev-active-1".into(),
                    request_options: serde_json::json!({}),
                    reasoning_contract: Default::default(),
                    anthropic_prefix_binding: false,
                    output_limit_field: OutputLimitField::MaxTokens,
                    runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
                    max_context_tokens: 131_072,
                },
            )
            .is_err()
        );
    }

    // 4. Delete inactive profile, then delete active profile (unbinds active_profile_id while keeping active gateway).
    let after_delete_standby = delete_approval_model_provider_profile_on(
        &db,
        standby_id.clone(),
        &after_active_update.profiles.revision,
    )
    .await
    .unwrap();
    assert_eq!(after_delete_standby.profiles.profiles.len(), 1);
    assert_eq!(
        after_delete_standby.profiles.active_profile_id.as_deref(),
        Some(active_id.as_str())
    );

    let after_delete_active = delete_approval_model_provider_profile_on(
        &db,
        active_id.clone(),
        &after_delete_standby.profiles.revision,
    )
    .await
    .unwrap();
    assert!(after_delete_active.profiles.profiles.is_empty());
    assert!(after_delete_active.profiles.active_profile_id.is_none());
    assert_eq!(
        after_delete_active.active.model.as_deref(),
        Some("rev-active-2")
    );
    assert!(after_delete_active.active.api_key_set);

    // 5. Create+activate a profile and verify clearing its key via PUT clears active key & unbinds.
    let rebound = create_approval_model_provider_profile_on(
        &db,
        CreateApprovalGatewayProfileRequest {
            expected_profiles_revision: after_delete_active.profiles.revision,
            expected_configuration_revision: Some(
                after_delete_active.active.configuration_revision,
            ),
            expected_connection_revision: Some(after_delete_active.active.connection_revision),
            expected_profile_revision: Some(after_delete_active.active.profile_revision),
            activate: true,
            name: "Reviewer KeyClear".into(),
            wire_protocol: WireProtocol::OpenAiChatCompletions,
            model: "rev-clear".into(),
            base_url: "https://reviewer-c.example/v1".into(),
            api_key: ApiKeyInput::Set {
                value: "sk-rev-c".into(),
            },
            request_options: None,
            reasoning_contract: None,
            anthropic_prefix_binding: None,
            output_limit_field: OutputLimitField::MaxTokens,
            runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
            max_context_tokens: 131_072,
        },
    )
    .await
    .unwrap();
    let clear_id = rebound.profiles.active_profile_id.clone().unwrap();
    let cleared = update_approval_model_provider_profile_on(
        &db,
        clear_id.clone(),
        UpdateApprovalGatewayProfileRequest {
            expected_profiles_revision: rebound.profiles.revision,
            expected_configuration_revision: Some(rebound.active.configuration_revision),
            expected_connection_revision: Some(rebound.active.connection_revision),
            expected_profile_revision: Some(rebound.active.profile_revision),
            name: "Reviewer KeyClear".into(),
            wire_protocol: WireProtocol::OpenAiChatCompletions,
            model: "rev-clear".into(),
            base_url: "https://reviewer-c.example/v1".into(),
            api_key: Some(String::new()),
            request_options: serde_json::json!({}),
            reasoning_contract: Default::default(),
            anthropic_prefix_binding: false,
            output_limit_field: OutputLimitField::MaxTokens,
            runtime_max_output_tokens: DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
            max_context_tokens: 131_072,
        },
    )
    .await
    .unwrap();
    assert!(!cleared.active.api_key_set);
    assert!(cleared.profiles.active_profile_id.is_none());
    assert!(
        !cleared
            .profiles
            .profiles
            .iter()
            .find(|p| p.id == clear_id)
            .unwrap()
            .api_key_set
    );
}
