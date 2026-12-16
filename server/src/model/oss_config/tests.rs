use super::*;
use crate::model::settings::{Args, Settings};
use desk_signal::config::{ConfigConnection, SECTION_NAMES};

#[tokio::test]
async fn issue_credentials_and_revocations_survive_file_reload_and_runtime_database_rebuild() {
    use desk_signal::config::connection::DatabaseConnection;
    use desk_signal::issue_connections;
    use desk_signal_facade::mcp_client::settings::{IssueConnectionUpdate, IssueConnectionsUpdate};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("selected-profile.toml");
    let mut initial = Settings::for_test_config(&path);
    initial.global_config.initialize_metadata().unwrap();
    initial.save().unwrap();
    let configuration = context(Arc::new(SharedSettings::from(initial)))
        .await
        .unwrap();
    let db = DatabaseConnection::new(
        sea_orm::Database::connect("sqlite::memory:").await.unwrap(),
        configuration,
    );
    let mut request = IssueConnectionsUpdate {
        expected_revision: 0,
        connections: vec![IssueConnectionUpdate {
            platform: desk_agent_protocol::external_tools::IssuePlatform::Gitea,
            connection_ref: "forge".into(),
            name: "Internal Gitea".into(),
            enabled: true,
            instance_url: "https://forge.invalid".into(),
            mcp_url: "https://mcp.invalid/mcp".into(),
            allowed_actor_ids: vec!["1".into()],
            token: Some("synthetic-issue-secret".into()),
            extra_ca_pem: None,
        }],
    };
    let saved = issue_connections::update(&db, &request).await.unwrap();
    assert_eq!(saved.revision, 1);
    assert!(saved.connections[0].permits("1"));
    assert!(!format!("{saved:?}").contains("synthetic-issue-secret"));
    assert!(matches!(
        issue_connections::update(&db, &request).await,
        Err(issue_connections::WriteError::Conflict)
    ));
    drop(db);

    let reloaded = Settings::load_readonly(&Args {
        config_file_path: Some(path.clone()),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(reloaded.global_config.issue_connections, saved);
    let restarted = context(Arc::new(SharedSettings::from(reloaded)))
        .await
        .unwrap();
    let rebuilt = DatabaseConnection::new(
        sea_orm::Database::connect("sqlite::memory:").await.unwrap(),
        restarted,
    );
    assert_eq!(issue_connections::read(&rebuilt).await.unwrap(), saved);
    request.expected_revision = 1;
    request.connections[0].enabled = false;
    request.connections[0].token = None;
    let disabled = issue_connections::update(&rebuilt, &request).await.unwrap();
    assert!(!disabled.connections[0].permits("1"));
    assert!(disabled.public().connections[0].has_token);
    drop(rebuilt);
    let reloaded = Settings::load_readonly(&Args {
        config_file_path: Some(path),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(reloaded.global_config.issue_connections, disabled);
    assert!(!reloaded.global_config.issue_connections.connections[0].permits("1"));
}

#[tokio::test]
async fn reused_approval_credentials_survive_reload_and_runtime_database_rebuild() {
    use desk_signal::approval_model_provider::{self, ApprovalModelReuseParams};
    use desk_signal::config::connection::DatabaseConnection;
    use sea_orm::ConnectionTrait;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("selected-profile.toml");
    let mut initial = Settings::for_test_config(&path);
    initial.global_config.initialize_metadata().unwrap();
    initial.save().unwrap();
    let configuration = context(Arc::new(SharedSettings::from(initial)))
        .await
        .unwrap();
    configuration
        .update::<_, DbErr, _>(|config| {
            config
                .ai_gateway
                .apply_update(desk_signal::model_provider::ModelProviderUpdate {
                    wire_protocol: Some(
                        desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
                    ),
                    model: Some("saved-main-model".into()),
                    base_url: Some("https://example.test/v1".into()),
                    api_key: Some("synthetic-main-key".into()),
                    request_options: Some(serde_json::json!({"reasoning_effort": "high"})),
                    runtime_max_output_tokens: Some(8192),
                    max_context_bytes: Some(262_144),
                    ..Default::default()
                });
            Ok(Some(()))
        })
        .await
        .unwrap();
    let db = DatabaseConnection::new(
        sea_orm::Database::connect("sqlite::memory:").await.unwrap(),
        configuration,
    );
    let schema = sea_orm::Schema::new(db.get_database_backend());
    db.execute(
        &schema.create_table_from_entity(
            desk_signal::entity::approval_model_probe_observation::Entity,
        ),
    )
    .await
    .unwrap();
    db.execute(
        &schema.create_table_from_entity(desk_signal::entity::model_probe_observation::Entity),
    )
    .await
    .unwrap();
    let (current, current_profiles) = approval_model_provider::load_snapshot(&db).await.unwrap();
    let main_gateway = desk_signal::model_provider::load(&db).await.unwrap();
    approval_model_provider::reuse_ai_gateway(
        &db,
        &ApprovalModelReuseParams {
            expected_configuration_revision: current.configuration_revision.to_string(),
            expected_connection_revision: current.gateway.connection_revision.to_string(),
            expected_profile_revision: current.gateway.profile_revision.to_string(),
            expected_profiles_revision: current_profiles.revision.to_string(),
            expected_source_connection_revision: main_gateway.connection_revision.to_string(),
            expected_source_profile_revision: main_gateway.profile_revision.to_string(),
        },
    )
    .await
    .unwrap();

    assert!(
        !std::fs::read_to_string(&path)
            .unwrap()
            .contains("probe_max_output_tokens")
    );
    let reloaded = Settings::load_readonly(&Args {
        config_file_path: Some(path),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        reloaded
            .global_config
            .approval_gateway
            .gateway
            .api_key
            .as_deref(),
        Some("synthetic-main-key")
    );
    // Reuse copies credentials only; the approval gateway keeps its default enabled state.
    assert!(reloaded.global_config.approval_gateway.enabled);
    assert_eq!(
        reloaded
            .global_config
            .approval_gateway
            .gateway
            .runtime_max_output_tokens,
        8192
    );
    let restarted = context(Arc::new(SharedSettings::from(reloaded)))
        .await
        .unwrap();
    let rebuilt = DatabaseConnection::new(
        sea_orm::Database::connect("sqlite::memory:").await.unwrap(),
        restarted,
    );
    rebuilt
        .execute(&schema.create_table_from_entity(
            desk_signal::entity::approval_model_probe_observation::Entity,
        ))
        .await
        .unwrap();
    let copied = approval_model_provider::load(&rebuilt).await.unwrap();
    assert_eq!(copied.gateway.model.as_deref(), Some("saved-main-model"));
    assert_eq!(
        copied.gateway.request_options,
        serde_json::json!({"reasoning_effort": "high"})
    );
    assert_eq!(copied.gateway.max_context_bytes, Some(262_144));
    assert_eq!(copied.gateway.runtime_max_output_tokens, 8192);
    assert!(copied.probe_observation.is_none());
    rebuilt
        .config_context()
        .update::<_, DbErr, _>(|config| {
            config
                .ai_gateway
                .apply_update(desk_signal::model_provider::ModelProviderUpdate {
                    model: Some("later-main-model".into()),
                    api_key: Some("synthetic-later-key".into()),
                    ..Default::default()
                });
            Ok(Some(()))
        })
        .await
        .unwrap();
    let independent = approval_model_provider::load(&rebuilt).await.unwrap();
    assert_eq!(independent.gateway.model, copied.gateway.model);
    assert_eq!(independent.gateway.api_key, copied.gateway.api_key);
}

#[tokio::test]
async fn file_updates_and_host_updates_preserve_the_complete_profile_across_database_rebuilds() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("selected-profile.toml");
    let mut initial = Settings::for_test_config(&path);
    initial.global_config.initialize_metadata().unwrap();
    initial.save().unwrap();
    let settings = Arc::new(SharedSettings::from(initial));
    let configuration = context(settings.clone()).await.unwrap();
    configuration
        .update::<_, DbErr, _>(|config| {
            config.ai_gateway.model = Some("main-model".into());
            config.ai_gateway.base_url = Some("https://main.example/v1".into());
            config.ai_gateway.api_key = Some("synthetic-main-secret".into());
            config.ai_gateway.wire_protocol =
                Some(desk_diagnose_core::model_profile::WireProtocol::AnthropicMessages);
            config.ai_gateway.max_context_bytes = Some(131_072);
            config.ai_gateway.request_options =
                serde_json::json!({"thinking": {"type": "adaptive", "display": null}});
            config.approval_gateway.enabled = true;
            config.approval_gateway.gateway.wire_protocol =
                Some(desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions);
            config.approval_gateway.gateway.model = Some("approval-model".into());
            config.approval_gateway.gateway.base_url = Some("https://approval.example/v1".into());
            config.approval_gateway.gateway.api_key = Some("synthetic-approval-secret".into());
            config.approval_gateway.gateway.max_context_bytes = Some(131_072);
            config.web_search = config
                .web_search
                .candidate(&desk_signal_facade::web_search::SearchConfigUpdate {
                    expected_revision: config.web_search.revision,
                    provider: desk_signal_facade::web_search::SearchProvider::Brave,
                    api_key: Some("synthetic-search-secret".into()),
                })
                .unwrap();
            config.context_management.strategy =
                desk_diagnose_core::model_context::ContextManagementStrategy::Window;
            config.subagent_policy.limits.max_subagents_per_root = 8;
            config.subagent_policy.limits.activation_model_calls = 45;
            config.goal_budget_policy.limits.model_tokens = None;
            config.schedule_budget_policy.maximum.max_calls_per_run = 12;
            config.usage_retention.turn_days = 7;
            config.model_metrics.detail_row_budget = 200_000;
            config.model_metrics.compact_row_budget = 200_000;
            Ok(Some(()))
        })
        .await
        .unwrap();
    {
        let mut live = settings.write().await;
        let mut host_update = live.clone();
        host_update.log.log_level = "debug".into();
        host_update.system.locale = Some("zh-CN".into());
        host_update.save().unwrap();
        *live = host_update;
    }
    let encoded = std::fs::read_to_string(&path).unwrap();
    let document: toml::Value = toml::from_str(&encoded).unwrap();
    for section in SECTION_NAMES {
        assert!(document.get(section).is_some(), "missing {section}");
    }
    let args = Args {
        config_file_path: Some(path),
        ..Default::default()
    };
    let reloaded = Settings::new(&args).unwrap();
    assert_eq!(reloaded.log.log_level, "debug");
    let global = &reloaded.global_config;
    assert_eq!(global.ai_gateway.model.as_deref(), Some("main-model"));
    assert_eq!(
        global.ai_gateway.request_options["thinking"]["display"],
        serde_json::Value::Null
    );
    assert_eq!(
        global.approval_gateway.gateway.model.as_deref(),
        Some("approval-model")
    );
    assert!(global.web_search.public().has_api_key);
    assert_eq!(
        global.context_management.strategy,
        desk_diagnose_core::model_context::ContextManagementStrategy::Window
    );
    assert_eq!(global.subagent_policy.limits.max_subagents_per_root, 8);
    assert_eq!(global.subagent_policy.limits.activation_model_calls, 45);
    assert!(global.goal_budget_policy.limits.model_tokens.is_none());
    assert_eq!(global.schedule_budget_policy.maximum.max_calls_per_run, 12);
    assert_eq!(global.usage_retention.turn_days, 7);
    assert_eq!(global.model_metrics.detail_row_budget, 200_000);
    let worker: Settings =
        serde_json::from_str(&serde_json::to_string(&reloaded).unwrap()).unwrap();
    assert_eq!(
        worker.global_config.ai_gateway.api_key,
        global.ai_gateway.api_key
    );
    assert_eq!(worker.global_config.model_metrics, global.model_metrics);
    assert!(!format!("{worker:?}").contains("synthetic-main-secret"));
    let restarted = context(Arc::new(SharedSettings::from(reloaded)))
        .await
        .unwrap();
    // Fresh runtime databases do not initialize or replace the persisted config.
    let db = desk_signal::config::connection::DatabaseConnection::new(
        sea_orm::Database::connect("sqlite::memory:").await.unwrap(),
        restarted,
    );
    use sea_orm::ConnectionTrait;
    let schema = sea_orm::Schema::new(db.get_database_backend());
    db.execute(
        &schema.create_table_from_entity(desk_signal::entity::model_probe_observation::Entity),
    )
    .await
    .unwrap();
    assert_eq!(
        db.config_read().await.ai_gateway.api_key.as_deref(),
        Some("synthetic-main-secret")
    );
    assert_eq!(db.config_read().await.usage_retention.turn_days, 7);
}

#[tokio::test]
async fn unrelated_host_and_global_saves_do_not_overwrite_each_other() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.toml");
    let mut initial = Settings::for_test_config(&path);
    initial.global_config.initialize_metadata().unwrap();
    initial.save().unwrap();
    let settings = Arc::new(SharedSettings::from(initial));
    let configuration = context(settings.clone()).await.unwrap();
    let global = configuration.update::<_, DbErr, _>(|config| {
        config.usage_retention.turn_days = 7;
        Ok(Some(()))
    });
    let coordinator =
        crate::model::settings_coordinator::SettingsCoordinator::from_settings(settings).await;
    let host = coordinator.commit(|candidate| {
        candidate.log.log_level = "trace".into();
        Ok(())
    });
    let (result, committed) = tokio::join!(global, host);
    committed.unwrap();
    result.unwrap();
    let reloaded = Settings::load_readonly(&Args {
        config_file_path: Some(path),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(reloaded.log.log_level, "trace");
    assert_eq!(reloaded.global_config.usage_retention.turn_days, 7);
}

#[tokio::test]
async fn dropping_a_write_while_host_is_busy_keeps_both_snapshots_in_sync() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.toml");
    let mut initial = Settings::for_test_config(&path);
    initial.global_config.initialize_metadata().unwrap();
    initial.save().unwrap();
    let host = Arc::new(SharedSettings::from(initial));
    let context = context(host.clone()).await.unwrap();
    let busy = host.read().await;
    let (entered, ready) = tokio::sync::oneshot::channel();
    let owner = context.clone();
    let request = tokio::spawn(async move {
        owner
            .update::<_, DbErr, _>(|config| {
                config.usage_retention.turn_days = 17;
                entered.send(()).unwrap();
                Ok(Some(()))
            })
            .await
    });
    ready.await.unwrap();
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    drop(busy);
    let signal = tokio::time::timeout(std::time::Duration::from_secs(5), context.read())
        .await
        .unwrap();
    let live = host.read().await;
    assert_eq!(signal.usage_retention.turn_days, 17);
    assert_eq!(live.global_config.usage_retention.turn_days, 17);
    let disk = Settings::load_readonly(&live.args).unwrap();
    assert_eq!(disk.global_config.usage_retention.turn_days, 17);
}

#[tokio::test]
async fn multiple_gateway_profiles_persist_across_reload_and_failed_file_write_keeps_memory_intact()
{
    use desk_diagnose_core::model_profile::{OutputLimitField, WireProtocol};
    use desk_signal::config::connection::DatabaseConnection;
    use desk_signal::gateway_profiles::{SavedApprovalGatewayProfile, SavedMainGatewayProfile};
    use sea_orm::ConnectionTrait;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("profiles-multi.toml");
    let mut initial = Settings::for_test_config(&path);
    initial.global_config.initialize_metadata().unwrap();
    initial.save().unwrap();
    let settings = Arc::new(SharedSettings::from(initial));
    let ctx = context(settings.clone()).await.unwrap();

    let main_id_1 = uuid::Uuid::new_v4().to_string();
    let main_id_2 = uuid::Uuid::new_v4().to_string();
    let app_id_1 = uuid::Uuid::new_v4().to_string();
    ctx.update::<_, DbErr, _>(|cfg| {
        cfg.ai_gateway.wire_protocol = Some(WireProtocol::OpenAiResponses);
        cfg.ai_gateway.model = Some("m-resp".into());
        cfg.ai_gateway.supports_image_input = true;
        cfg.ai_gateway.base_url = Some("https://resp.example/v1".into());
        cfg.ai_gateway.api_key = Some("sk-resp".into());
        cfg.ai_gateway.reasoning_contract =
            desk_diagnose_core::model_profile::ReasoningContract::OpenaiResponses;
        cfg.ai_gateway.request_options = serde_json::json!({"reasoning": {"effort": "high"}});
        cfg.ai_gateway.output_limit_field = OutputLimitField::MaxOutputTokens;
        cfg.ai_gateway.runtime_max_output_tokens = 8192;
        cfg.ai_gateway.response_format =
            desk_signal::model_provider::ResponseFormatMode::JsonSchema;
        cfg.ai_gateway.max_context_bytes = Some(131_072);
        cfg.ai_gateway_profiles.active_profile_id = Some(main_id_2.clone());
        cfg.ai_gateway_profiles.revision = 2;
        cfg.ai_gateway_profiles.profiles = vec![
            SavedMainGatewayProfile {
                id: main_id_1.clone(),
                name: "Chat Backup".into(),
                wire_protocol: WireProtocol::OpenAiChatCompletions,
                model: "m-chat".into(),
                supports_image_input: false,
                base_url: "https://chat.example/v1".into(),
                api_key: Some("sk-chat".into()),
                reasoning_contract: Default::default(),
                anthropic_prefix_binding: false,
                profile_schema_version:
                    desk_diagnose_core::model_profile::MODEL_PROFILE_SCHEMA_VERSION,
                request_options: serde_json::json!({}),
                output_limit_field: OutputLimitField::MaxTokens,
                runtime_max_output_tokens: 4096,
                max_context_bytes: 131_072,
                response_format: desk_signal::model_provider::ResponseFormatMode::JsonObject,
            },
            SavedMainGatewayProfile {
                id: main_id_2.clone(),
                name: "Responses Primary".into(),
                wire_protocol: WireProtocol::OpenAiResponses,
                model: "m-resp".into(),
                supports_image_input: true,
                base_url: "https://resp.example/v1".into(),
                api_key: Some("sk-resp".into()),
                reasoning_contract:
                    desk_diagnose_core::model_profile::ReasoningContract::OpenaiResponses,
                anthropic_prefix_binding: false,
                profile_schema_version:
                    desk_diagnose_core::model_profile::MODEL_PROFILE_SCHEMA_VERSION,
                request_options: serde_json::json!({"reasoning": {"effort": "high"}}),
                output_limit_field: OutputLimitField::MaxOutputTokens,
                runtime_max_output_tokens: 8192,
                max_context_bytes: 131_072,
                response_format: desk_signal::model_provider::ResponseFormatMode::JsonSchema,
            },
        ];
        cfg.approval_gateway.gateway.wire_protocol = Some(WireProtocol::AnthropicMessages);
        cfg.approval_gateway.gateway.model = Some("claude-rev".into());
        cfg.approval_gateway.gateway.base_url = Some("https://anthropic.example/v1".into());
        cfg.approval_gateway.gateway.api_key = Some("sk-anth".into());
        cfg.approval_gateway.gateway.max_context_bytes = Some(131_072);
        cfg.approval_gateway_profiles.active_profile_id = Some(app_id_1.clone());
        cfg.approval_gateway_profiles.revision = 1;
        cfg.approval_gateway_profiles.profiles = vec![SavedApprovalGatewayProfile {
            id: app_id_1.clone(),
            name: "Anthropic Reviewer".into(),
            wire_protocol: WireProtocol::AnthropicMessages,
            model: "claude-rev".into(),
            base_url: "https://anthropic.example/v1".into(),
            api_key: Some("sk-anth".into()),
            reasoning_contract: Default::default(),
            anthropic_prefix_binding: false,
            profile_schema_version: desk_diagnose_core::model_profile::MODEL_PROFILE_SCHEMA_VERSION,
            request_options: serde_json::json!({}),
            output_limit_field: OutputLimitField::MaxTokens,
            runtime_max_output_tokens: 4096,
            max_context_bytes: 131_072,
        }];
        Ok(Some(()))
    })
    .await
    .unwrap();

    // Point SettingsStore at a path whose parent is a regular file so persist fails cleanly before publishing.
    {
        let mut guard = settings.write().await;
        let saved_global = guard.global_config.clone();
        let mut broken = Settings::for_test_config(&path.join("impossible.toml"));
        broken.global_config = saved_global;
        *guard = broken;
    }
    let failed = ctx
        .update::<_, DbErr, _>(|cfg| {
            cfg.ai_gateway_profiles.active_profile_id = Some(main_id_1.clone());
            Ok(Some(()))
        })
        .await;
    assert!(failed.is_err());
    // In-memory state must remain untouched when file write fails before swap.
    assert_eq!(
        ctx.read()
            .await
            .ai_gateway_profiles
            .active_profile_id
            .as_deref(),
        Some(main_id_2.as_str())
    );

    // Restore valid path and verify full restart + SQLite rebuild preserves both profile lists and active bindings.
    {
        let mut guard = settings.write().await;
        let saved_global = guard.global_config.clone();
        let mut restored = Settings::for_test_config(&path);
        restored.global_config = saved_global;
        *guard = restored;
    }
    let reloaded = Settings::new(&Args {
        config_file_path: Some(path),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(reloaded.global_config.ai_gateway_profiles.profiles.len(), 2);
    assert_eq!(
        reloaded
            .global_config
            .ai_gateway_profiles
            .active_profile_id
            .as_deref(),
        Some(main_id_2.as_str())
    );
    assert_eq!(
        reloaded
            .global_config
            .approval_gateway_profiles
            .profiles
            .len(),
        1
    );
    let rebuilt_ctx = context(Arc::new(SharedSettings::from(reloaded)))
        .await
        .unwrap();
    let db = DatabaseConnection::new(
        sea_orm::Database::connect("sqlite::memory:").await.unwrap(),
        rebuilt_ctx,
    );
    let schema = sea_orm::Schema::new(db.get_database_backend());
    db.execute(
        &schema.create_table_from_entity(desk_signal::entity::model_probe_observation::Entity),
    )
    .await
    .unwrap();
    let (active, profiles) = desk_signal::model_provider::load_snapshot(&db)
        .await
        .unwrap();
    assert_eq!(active.model.as_deref(), Some("m-resp"));
    assert_eq!(profiles.profiles.len(), 2);
    assert_eq!(profiles.revision, 2);
}
