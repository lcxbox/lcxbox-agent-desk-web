use super::*;
use crate::approval_model_provider::{load, save_probe_if_current};
use crate::model_provider::{ModelProbeObservation, ModelProviderConfig, ModelProviderUpdate};
use desk_diagnose_core::{
    approval_review::REQUIRED_APPROVAL_PROBES,
    model_profile::{OutputLimitField, WireProtocol},
};
use sea_orm::DbErr;

fn source() -> ModelProviderConfig {
    let mut value = ModelProviderConfig::default();
    value.apply_update(ModelProviderUpdate {
        wire_protocol: Some(WireProtocol::OpenAiChatCompletions),
        model: Some("main-model".into()),
        base_url: Some("https://example.test/v1".into()),
        api_key: Some("synthetic-main-key".into()),
        request_options: Some(serde_json::json!({"reasoning_effort": "high"})),
        output_limit_field: Some(OutputLimitField::MaxCompletionTokens),
        runtime_max_output_tokens: Some(8192),
        max_context_tokens: Some(262_144),
        supports_image_input: Some(true),
        ..Default::default()
    });
    value.connection_revision = 41;
    value.profile_revision = 17;
    value
}

async fn database(enabled: bool) -> DatabaseConnection {
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    db.config_context()
        .update::<_, DbErr, _>(|config| {
            config.ai_gateway = source();
            config.approval_gateway.enabled = enabled;
            Ok(Some(()))
        })
        .await
        .unwrap();
    db
}

fn expected(
    config: &ApprovalModelConfig,
    profiles_revision: u64,
    source: &ModelProviderConfig,
) -> ApprovalModelReuseParams {
    ApprovalModelReuseParams {
        expected_configuration_revision: config.configuration_revision.to_string(),
        expected_connection_revision: config.gateway.connection_revision.to_string(),
        expected_profile_revision: config.gateway.profile_revision.to_string(),
        expected_profiles_revision: profiles_revision.to_string(),
        expected_source_connection_revision: source.connection_revision.to_string(),
        expected_source_profile_revision: source.profile_revision.to_string(),
    }
}

async fn expected_from_db(db: &DatabaseConnection) -> ApprovalModelReuseParams {
    let snapshot = db.config_read().await;
    expected(
        &snapshot.approval_gateway,
        snapshot.approval_gateway_profiles.revision,
        &snapshot.ai_gateway,
    )
}

fn observation(config: &ApprovalModelConfig) -> ModelProbeObservation {
    ModelProbeObservation {
        connection_revision: config.gateway.connection_revision,
        profile_revision: config.gateway.profile_revision,
        tested_at: desk_agent_data_store::datetime::utc_now(),
        reasoning_observed: false,
        reasoning_tokens: None,
        stop_reason: Some("stop".into()),
        validated_capabilities: serde_json::Value::Object(
            REQUIRED_APPROVAL_PROBES
                .iter()
                .map(|name| ((*name).into(), serde_json::Value::Bool(true)))
                .collect(),
        ),
        current: true,
    }
}

#[tokio::test]
async fn copies_credentials_and_profile_but_preserves_independent_approval_settings() {
    for enabled in [false, true] {
        let db = database(enabled).await;
        let original = serde_json::to_value(&db.config_read().await.ai_gateway).unwrap();
        let params = expected_from_db(&db).await;
        let (copied, _) = reuse_ai_gateway(&db, &params).await.unwrap();
        assert_eq!(copied.enabled, enabled);
        let gateway = &copied.gateway;
        assert_eq!(gateway.model.as_deref(), Some("main-model"));
        assert_eq!(gateway.base_url.as_deref(), Some("https://example.test/v1"));
        assert_eq!(gateway.api_key.as_deref(), Some("synthetic-main-key"));
        assert_eq!(
            gateway.wire_protocol,
            Some(WireProtocol::OpenAiChatCompletions)
        );
        assert_eq!(
            gateway.request_options,
            serde_json::json!({"reasoning_effort": "high"})
        );
        assert_eq!(
            gateway.output_limit_field,
            OutputLimitField::MaxCompletionTokens
        );
        assert_eq!(gateway.runtime_max_output_tokens, 8192);
        assert_eq!(gateway.max_context_tokens, Some(262_144));
        assert_eq!(
            gateway.profile_schema_version,
            source().profile_schema_version
        );
        assert!(!gateway.exec_enabled);
        assert!(!gateway.supports_image_input);
        assert_ne!(gateway.connection_revision, 41);
        assert_ne!(gateway.profile_revision, 17);
        assert!(copied.probe_observation.is_none());
        assert_eq!(copied.public_view().available, enabled);
        let public = serde_json::to_value(copied.public_view()).unwrap();
        assert_eq!(public["api_key_set"], true);
        assert!(public.get("api_key").is_none());
        assert!(!public.to_string().contains("synthetic-main-key"));
        assert_eq!(
            serde_json::to_value(&db.config_read().await.ai_gateway).unwrap(),
            original
        );
    }
}

#[tokio::test]
async fn rejects_incomplete_sources_and_conflicting_target_revisions_without_publishing() {
    let db = database(false).await;
    let current = load(&db).await.unwrap();
    let base_params = expected_from_db(&db).await;
    for field in 0..6 {
        let mut params = base_params.clone();
        match field {
            0 => params.expected_configuration_revision = "999".into(),
            1 => params.expected_connection_revision = "999".into(),
            2 => params.expected_profile_revision = "999".into(),
            3 => params.expected_profiles_revision = "999".into(),
            4 => params.expected_source_connection_revision = "999".into(),
            5 => params.expected_source_profile_revision = "999".into(),
            _ => unreachable!(),
        }
        assert!(reuse_ai_gateway(&db, &params).await.is_err());
    }
    db.config_context()
        .update::<_, DbErr, _>(|config| {
            config.ai_gateway.api_key = None;
            Ok(Some(()))
        })
        .await
        .unwrap();
    assert!(reuse_ai_gateway(&db, &base_params).await.is_err());
    assert_eq!(
        serde_json::to_value(&db.config_read().await.approval_gateway).unwrap(),
        serde_json::to_value(&current).unwrap()
    );
}

#[tokio::test]
async fn rejects_invalid_provider_url_without_changing_approval() {
    let db = database(false).await;
    let current = load(&db).await.unwrap();
    for bad_url in [
        "not-a-provider-url",
        "https://user:pass@example.test/v1",
        "https://example.test/v1?q=1",
        "https://example.test/v1#frag",
    ] {
        assert!(
            db.config_context()
                .update::<_, DbErr, _>(|config| {
                    config.ai_gateway.base_url = Some(bad_url.into());
                    Ok(Some(()))
                })
                .await
                .is_err()
        );
    }
    db.config_context()
        .update::<_, DbErr, _>(|config| {
            config.ai_gateway.base_url = Some("http://169.254.169.254/v1".into());
            Ok(Some(()))
        })
        .await
        .unwrap();
    let params = expected_from_db(&db).await;
    assert!(reuse_ai_gateway(&db, &params).await.is_err());
    assert_eq!(
        load(&db).await.unwrap().configuration_revision,
        current.configuration_revision
    );
}

#[tokio::test]
async fn resets_prompt_cache_for_the_independent_approval_connection() {
    let db = database(false).await;
    db.config_context()
        .update::<_, DbErr, _>(|config| {
            config.ai_gateway.apply_update(ModelProviderUpdate {
                wire_protocol: Some(WireProtocol::AnthropicMessages),
                output_limit_field: Some(OutputLimitField::MaxTokens),
                request_options: Some(serde_json::json!({
                    "thinking": {"type": "adaptive", "display": null}
                })),
                ..Default::default()
            });
            // Simulate a cache configuration validated after connecting the main gateway.
            config.ai_gateway.request_options["prompt_cache"] = serde_json::json!({
                "mode": "anthropic_explicit", "cache_history": true
            });
            Ok(Some(()))
        })
        .await
        .unwrap();
    let params = expected_from_db(&db).await;
    let (copied, _) = reuse_ai_gateway(&db, &params).await.unwrap();
    assert!(copied.gateway.request_options.get("prompt_cache").is_none());
    assert_eq!(
        copied.gateway.request_options["thinking"]["type"],
        "adaptive"
    );
    assert!(
        db.config_read()
            .await
            .ai_gateway
            .request_options
            .get("prompt_cache")
            .is_some()
    );
}

#[tokio::test]
async fn unchanged_copies_keep_approval_validation_but_changes_reject_late_probes() {
    let db = database(true).await;
    let (copied, _) = reuse_ai_gateway(&db, &expected_from_db(&db).await)
        .await
        .unwrap();
    assert!(
        save_probe_if_current(&db, &copied, observation(&copied))
            .await
            .unwrap()
    );
    let ready = load(&db).await.unwrap();
    assert!(ready.public_view().available);
    let (unchanged, _) = reuse_ai_gateway(&db, &expected_from_db(&db).await)
        .await
        .unwrap();
    assert_eq!(
        unchanged.configuration_revision,
        ready.configuration_revision
    );
    assert!(unchanged.public_view().available);
    db.config_context()
        .update::<_, DbErr, _>(|config| {
            config.ai_gateway.apply_update(ModelProviderUpdate {
                model: Some("new-main-model".into()),
                ..Default::default()
            });
            Ok(Some(()))
        })
        .await
        .unwrap();
    let (changed, _) = reuse_ai_gateway(&db, &expected_from_db(&db).await)
        .await
        .unwrap();
    assert!(changed.public_view().available);
    assert!(!changed.probe_observation.as_ref().unwrap().current);
    assert!(
        !save_probe_if_current(&db, &ready, observation(&ready))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn reads_the_source_after_preceding_writers_and_rejects_a_concurrent_target_copy() {
    let db = database(false).await;
    let initial_params = expected_from_db(&db).await;
    let context = db.config_context().clone();
    let guard = context.read().await;
    let writer = tokio::spawn({
        let context = context.clone();
        async move {
            context
                .update::<_, DbErr, _>(|config| {
                    config.ai_gateway.apply_update(ModelProviderUpdate {
                        exec_enabled: Some(true),
                        ..Default::default()
                    });
                    Ok(Some(()))
                })
                .await
                .unwrap()
        }
    });
    tokio::task::yield_now().await;
    let copy = tokio::spawn({
        let db = db.clone();
        let params = initial_params.clone();
        async move { reuse_ai_gateway(&db, &params).await.unwrap() }
    });
    tokio::task::yield_now().await;
    drop(guard);
    writer.await.unwrap();
    let (copied, _) = copy.await.unwrap();
    assert_eq!(copied.gateway.model.as_deref(), Some("main-model"));
    assert!(reuse_ai_gateway(&db, &initial_params).await.is_err());

    let latest_params = expected_from_db(&db).await;
    db.config_context()
        .update::<_, DbErr, _>(|config| {
            config.ai_gateway.apply_update(ModelProviderUpdate {
                model: Some("latest-model".into()),
                ..Default::default()
            });
            Ok(Some(()))
        })
        .await
        .unwrap();
    assert!(reuse_ai_gateway(&db, &latest_params).await.is_err());
}

#[tokio::test]
async fn copies_responses_contract_without_execution_tool_loading() {
    use desk_diagnose_core::model_profile::ReasoningContract;
    let db = database(false).await;
    db.config_context()
        .update::<_, DbErr, _>(|config| {
            let source = &mut config.ai_gateway;
            source.wire_protocol = Some(WireProtocol::OpenAiResponses);
            source.reasoning_contract = ReasoningContract::DeepseekResponses;
            source.output_limit_field = OutputLimitField::MaxOutputTokens;
            source.request_options = serde_json::json!({"reasoning":{"effort":"high"}});
            source.native_tool_loading = true;
            Ok(Some(()))
        })
        .await
        .unwrap();
    let params = expected_from_db(&db).await;
    let (approval_cfg, _) = reuse_ai_gateway(&db, &params).await.unwrap();
    let approval = approval_cfg.gateway;
    assert_eq!(
        approval.reasoning_contract,
        ReasoningContract::DeepseekResponses
    );
    assert_eq!(approval.request_options["reasoning"]["effort"], "high");
    assert!(!approval.native_tool_loading);
    assert!(db.config_read().await.ai_gateway.native_tool_loading);
}
