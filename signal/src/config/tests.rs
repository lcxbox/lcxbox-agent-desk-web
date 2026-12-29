use super::*;
use sea_orm::TransactionTrait;

#[test]
fn issue_connection_arrays_round_trip_credentials_and_detect_manual_withdrawal() {
    use desk_signal_facade::mcp_client::settings::{IssueConnectionUpdate, IssueConnectionsUpdate};
    let mut config = GlobalConfig::default();
    config.issue_connections = config
        .issue_connections
        .candidate(&IssueConnectionsUpdate {
            expected_revision: 0,
            connections: vec![IssueConnectionUpdate {
                platform: desk_agent_protocol::external_tools::IssuePlatform::Gitea,
                connection_ref: "forge".into(),
                name: "Internal forge".into(),
                enabled: true,
                instance_url: "https://forge.test".into(),
                mcp_url: "https://mcp.test/mcp".into(),
                allowed_actor_ids: vec!["1".into()],
                token: Some("synthetic-issue-secret".into()),
                extra_ca_pem: None,
            }],
        })
        .unwrap();
    config.initialize_metadata().unwrap();
    let document = toml::to_string(&config).unwrap();
    assert!(document.contains("[[issue_connections.connections]]"));
    let mut reopened: GlobalConfig = toml::from_str(&document).unwrap();
    reopened.initialize_metadata().unwrap();
    assert_eq!(reopened.issue_connections, config.issue_connections);
    assert!(reopened.issue_connections.connections[0].permits("1"));
    let mut value: toml::Value = toml::from_str(&document).unwrap();
    value["issue_connections"]["connections"][0]["enabled"] = toml::Value::Boolean(false);
    let mut edited: GlobalConfig = toml::from_str(&toml::to_string(&value).unwrap()).unwrap();
    edited.initialize_metadata().unwrap();
    assert_eq!(
        edited.issue_connections.revision,
        config.issue_connections.revision + 1
    );
    assert!(!edited.issue_connections.connections[0].permits("1"));
    assert!(edited.issue_connections.public().connections[0].has_token);
}

#[test]
fn the_first_start_generates_a_secret_key_that_stays_in_the_file() {
    let mut config = GlobalConfig::default();
    assert!(config.secret_store.secret_key().is_none());
    // Generating the key asks the caller to save the document.
    assert!(config.initialize_metadata().unwrap());
    let key = config.secret_store.secret_key().expect("generated key");
    let document = toml::to_string(&config).unwrap();
    let value: toml::Value = toml::from_str(&document).unwrap();
    assert_eq!(
        value[SECRET_STORE_SECTION]["key"].as_str(),
        Some(config.secret_store.key.as_str())
    );
    let mut reopened: GlobalConfig = toml::from_str(&document).unwrap();
    // A key already in the file is kept and needs no save.
    assert!(!reopened.initialize_metadata().unwrap());
    assert_eq!(reopened.secret_store.key, config.secret_store.key);
    assert_eq!(
        reopened.secret_store.secret_key().unwrap().to_base64(),
        key.to_base64()
    );
    // The key is neither a versioned settings section nor printed.
    assert!(!SECTION_NAMES.contains(&SECRET_STORE_SECTION));
    assert!(
        !reopened
            .metadata
            .fingerprints
            .keys()
            .any(|name| name.starts_with(SECRET_STORE_SECTION))
    );
    assert!(!format!("{:?}", reopened.secret_store).contains(&config.secret_store.key));
    // A malformed key refuses to load instead of disabling encryption.
    let mut broken = value.clone();
    broken[SECRET_STORE_SECTION]["key"] = toml::Value::String("not-a-key".into());
    assert!(toml::from_str::<GlobalConfig>(&toml::to_string(&broken).unwrap()).is_err());
}

#[tokio::test]
async fn agent_settings_and_limits_survive_runtime_database_recreation_in_the_original_config_file()
{
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("runtime.sqlite");
    let url = format!("sqlite://{}?mode=rwc", path.display());
    let db = test_support::Database::connect(url.clone()).await.unwrap();
    assert!(
        db.config_read()
            .await
            .agent_skill_settings
            .enable_remote_skill_fetch
    );
    db.config_context()
        .update::<_, DbErr, _>(|cfg| {
            cfg.agent_skill_settings.enable_remote_skill_fetch = false;
            Ok(Some(()))
        })
        .await
        .unwrap();
    let original = crate::agent_data_config::settings(&db).await;
    let saved = crate::agent_data_config::update_settings(
        &db,
        &desk_agent_protocol::ai_agent::user_instructions::AgentDataSettingsUpdate {
            expected_revision: original.revision,
            automatic_memory_enabled: original.automatic_memory_enabled,
            model_history_search_enabled: original.model_history_search_enabled,

            explanation_version: original.explanation_version,
        },
    )
    .await
    .unwrap();
    let original_policy = crate::agent_data_config::policy(&db).await;
    let mut policy = original_policy.clone();
    policy.limits.retrieval.query_chars = 512;
    policy.limits.retrieval.episode.query_ttl_ms = 60_000;
    policy.max_memory_records = 7;
    policy.limits.conversation.question_bytes = 131072;
    policy.limits.conversation.citations = 80;
    policy.limits.conversation.citation_bytes = 131072;
    policy.limits.conversation.citation_page_answers = 150;
    policy.limits.conversation.page_bytes = 1024 * 1024;
    policy.limits.retrieval.snippet_bytes = 2048;
    policy.limits.retrieval.episode.query_devices = 20000;
    policy.limits.retrieval.episode.query_cursors = 64;
    policy.limits.retrieval.episode.query_state_bytes = 2097152;
    policy.limits.retrieval.episode.query_seen_sources = 1000;
    policy.limits.retrieval.episode.query_delivered_calls = 64;
    policy.limits.retrieval.read_messages = 60;
    policy.limits.retrieval.episode.response_bytes = 128 * 1024;
    policy.limits.retrieval.episode.unused_projection_ttl_ms = 3_600_000;
    policy.limits.processing = desk_agent_protocol::ai_agent::limits::AgentProcessingLimits {
        status_coverage: 80,
        native_status_rows: 40,
        native_status_items: 60,
        native_status_model_items: 8,
        native_status_source_refs: 10,

        output_gc_interval_ms: 71,
        output_gc_actor_batch_size: 35,
        output_gc_batch_size: 129,
        native_retention_page_size: 3,
        history_capture_batch_size: 129,
        history_scan_page_size: 7,
        current_memory_page_size: 2,
    };
    let saved_policy = crate::agent_data_config::update_policy(
        &db,
        &desk_agent_protocol::ai_agent::user_instructions::AgentDataPolicyUpdate {
            expected_revision: original_policy.revision,
            policy,
        },
    )
    .await
    .unwrap()
    .policy;
    let file = path.with_extension("config.toml");
    let persisted: GlobalConfig = toml::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(persisted.agent_data_settings, saved);
    assert_eq!(persisted.agent_data_policy, saved_policy);
    db.close().await.unwrap();
    std::fs::remove_file(&path).unwrap();
    let rebuilt = test_support::Database::connect(url).await.unwrap();
    assert_eq!(
        crate::agent_data_config::policy(&rebuilt).await,
        saved_policy
    );
    assert_eq!(crate::agent_data_config::settings(&rebuilt).await, saved);
    assert!(
        !rebuilt
            .config_read()
            .await
            .agent_skill_settings
            .enable_remote_skill_fetch
    );
}

#[test]
fn native_loading_survives_reload_but_not_a_connection_or_profile_edit() {
    use desk_diagnose_core::model_profile::{OutputLimitField, ReasoningContract, WireProtocol};
    let mut config = GlobalConfig::default();
    config.ai_gateway.wire_protocol = Some(WireProtocol::OpenAiResponses);
    config.ai_gateway.model = Some("responses-model".into());
    config.ai_gateway.base_url = Some("https://api.example/v1".into());
    config.ai_gateway.api_key = Some("synthetic-key".into());
    config.ai_gateway.max_context_tokens = Some(131_072);
    config.ai_gateway.output_limit_field = OutputLimitField::MaxOutputTokens;
    config.ai_gateway.reasoning_contract = ReasoningContract::OpenaiResponses;
    config.ai_gateway.request_options = serde_json::json!({"reasoning":{"effort":"medium"}});
    config.ai_gateway.native_tool_loading = true;
    config.initialize_metadata().unwrap();
    let encoded = toml::to_string(&config).unwrap();
    let mut restored: GlobalConfig = toml::from_str(&encoded).unwrap();
    assert!(!restored.initialize_metadata().unwrap());
    assert!(restored.ai_gateway.native_tool_loading);
    assert_eq!(
        restored.ai_gateway.profile_revision,
        config.ai_gateway.profile_revision
    );
    assert_eq!(
        restored.ai_gateway.request_options,
        config.ai_gateway.request_options
    );
    for field in [
        "connection",
        "profile",
        "connection_revision",
        "profile_revision",
    ] {
        let mut edited: GlobalConfig = toml::from_str(&encoded).unwrap();
        match field {
            "connection" => {
                edited.ai_gateway.base_url = Some("https://different.example/v1".into())
            }
            "profile" => edited.ai_gateway.model = Some("different".into()),
            "connection_revision" => edited.ai_gateway.connection_revision += 1,
            "profile_revision" => edited.ai_gateway.profile_revision += 1,
            _ => unreachable!(),
        }
        assert!(edited.initialize_metadata().unwrap());
        assert!(!edited.ai_gateway.native_tool_loading);
    }
}

#[test]
fn gateways_persist_only_the_runtime_budget_and_edits_invalidate_their_probes() {
    let mut config = GlobalConfig::default();
    config.ai_gateway.runtime_max_output_tokens = 8192;
    config.approval_gateway.gateway.runtime_max_output_tokens = 128000;
    config.initialize_metadata().unwrap();
    let encoded = toml::to_string(&config).unwrap();
    assert!(!encoded.contains("probe_max_output_tokens"));
    let mut decoded: GlobalConfig = toml::from_str(&encoded).unwrap();
    assert_eq!(decoded.ai_gateway.runtime_max_output_tokens, 8192);
    assert_eq!(
        decoded.approval_gateway.gateway.runtime_max_output_tokens,
        128000
    );
    assert!(!decoded.initialize_metadata().unwrap());

    let edited = encoded.replace(
        "runtime_max_output_tokens = 128000",
        "runtime_max_output_tokens = 64000",
    );
    let mut decoded: GlobalConfig = toml::from_str(&edited).unwrap();
    assert!(decoded.initialize_metadata().unwrap());
    assert_eq!(
        decoded.ai_gateway.profile_revision,
        config.ai_gateway.profile_revision
    );
    assert_eq!(
        decoded.approval_gateway.gateway.profile_revision,
        config.approval_gateway.gateway.profile_revision + 1
    );
    assert_eq!(
        decoded.approval_gateway.configuration_revision,
        config.approval_gateway.configuration_revision + 1
    );
    assert_eq!(
        decoded.approval_gateway.gateway.connection_revision,
        config.approval_gateway.gateway.connection_revision
    );
}

#[test]
fn document_preserves_null_options_disabled_limits_and_decimal_revisions() {
    let mut config = GlobalConfig::default();
    config.ai_gateway.wire_protocol =
        Some(desk_diagnose_core::model_profile::WireProtocol::AnthropicMessages);
    config.ai_gateway.model = Some("claude-test".into());
    config.ai_gateway.base_url = Some("https://api.anthropic.example".into());
    config.ai_gateway.max_context_tokens = Some(131_072);
    config.ai_gateway.request_options =
        serde_json::json!({"thinking": {"type": "adaptive", "display": null}});
    config.ai_gateway.api_key = Some("synthetic-model-key".into());
    config.approval_gateway.gateway.wire_protocol =
        Some(desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions);
    config.approval_gateway.gateway.model = Some("review-model".into());
    config.approval_gateway.gateway.base_url = Some("https://api.review.example/v1".into());
    config.approval_gateway.gateway.api_key = Some("synthetic-review-key".into());
    config.goal_budget_policy.limits.model_tokens = None;
    config.goal_budget_policy.limits.active_time_ms = None;
    config.goal_budget_policy.limits.deadline_ms = None;
    config.subagent_policy.revision = u64::MAX;
    config.initialize_metadata().unwrap();
    let encoded = toml::to_string(&config).unwrap();
    assert!(encoded.contains("request_options_json"));
    assert!(encoded.contains("activeTimeMs = \"disabled\""));
    assert!(encoded.contains("deadlineMs = \"disabled\""));
    assert!(encoded.contains(&format!("revision = \"{}\"", u64::MAX)));
    let decoded: GlobalConfig = toml::from_str(&encoded).unwrap();
    assert_eq!(
        decoded.ai_gateway.request_options,
        config.ai_gateway.request_options
    );
    assert_eq!(decoded.ai_gateway.api_key, config.ai_gateway.api_key);
    assert_eq!(
        decoded.approval_gateway.gateway.api_key,
        config.approval_gateway.gateway.api_key
    );
    assert_eq!(decoded.goal_budget_policy.limits.model_tokens, None);
    assert_eq!(decoded.subagent_policy.revision, u64::MAX);
    assert!(!format!("{decoded:?}").contains("synthetic-model-key"));
}

#[test]
fn missing_fields_use_business_defaults_and_invalid_fields_are_rejected() {
    let empty: GlobalConfig = toml::from_str("").unwrap();
    assert_eq!(empty.ai_gateway.runtime_max_output_tokens, 65_536);
    assert_eq!(
        empty.approval_gateway.gateway.runtime_max_output_tokens,
        65_536
    );
    assert_eq!(empty.context_management.summary_max_output_tokens, 16_384);
    assert_eq!(
        empty.goal_budget_policy.limits,
        desk_diagnose_core::goal_budget::initial().limits
    );
    assert_eq!(empty.model_metrics, MetricsSettings::defaults(false));
    for document in [
        "[ai_gateway]\nunexpected = true",
        "[ai_gateway]\nconnection_revision = 1",
        "[ai_gateway]\nrequest_options_json = '[]'",
        "[ai_gateway]\nrequest_options_json = '{broken secret}'",
        "[ai_gateway]\nprobe_max_output_tokens = 512",
        "[approval_gateway.gateway]\nprobe_max_output_tokens = 512",
        "[goal_budget_policy.limits]\nmodelTokens = 0",
        "[goal_budget_policy.limits]\nmodelTokens = 'unknown'",
    ] {
        assert!(toml::from_str::<GlobalConfig>(document).is_err());
    }
}

#[test]
fn file_edits_change_only_relevant_revisions_and_format_changes_do_not() {
    let mut original = GlobalConfig::default();
    original.ai_gateway.wire_protocol =
        Some(desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions);
    original.ai_gateway.model = Some("format-test-model".into());
    original.ai_gateway.base_url = Some("https://api.example/v1".into());
    original.ai_gateway.max_context_tokens = Some(131_072);
    original.initialize_metadata().unwrap();
    let encoded = toml::to_string(&original).unwrap();
    let mut decoded: GlobalConfig = toml::from_str(&(encoded + "\n# formatting only\n")).unwrap();
    assert!(!decoded.initialize_metadata().unwrap());
    decoded.ai_gateway.api_key = Some("new-synthetic-key".into());
    assert!(decoded.initialize_metadata().unwrap());
    assert_eq!(
        decoded.ai_gateway.connection_revision,
        original.ai_gateway.connection_revision + 1
    );
    assert_eq!(
        decoded.ai_gateway.profile_revision,
        original.ai_gateway.profile_revision
    );
    assert_eq!(decoded.web_search.revision, original.web_search.revision);
    let previous_instance = decoded.metadata.instance.clone();
    decoded.metadata = Metadata::default();
    decoded.initialize_metadata().unwrap();
    assert_ne!(decoded.metadata.instance, previous_instance);
}

#[tokio::test]
async fn immediate_transaction_reserves_the_sqlite_writer_until_rollback() {
    use sea_orm::{ConnectionTrait, SqliteTransactionMode, TransactionOptions};

    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("settings.db");
    let url = crate::db::path_to_sqlite_url(&file);
    let db = test_support::Database::connect(url.clone()).await.unwrap();
    let mut options = sea_orm::ConnectOptions::new(url);
    options.max_connections(1);
    let other = sea_orm::Database::connect(options).await.unwrap();
    other
        .execute_unprepared("PRAGMA busy_timeout = 0")
        .await
        .unwrap();
    other
        .execute_unprepared("CREATE TABLE probe (id INTEGER)")
        .await
        .unwrap();

    let txn = db
        .begin_with_options(TransactionOptions {
            sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
            ..Default::default()
        })
        .await
        .unwrap();
    let insert = "INSERT INTO probe VALUES (1)";
    let error = other.execute_unprepared(insert).await.unwrap_err();
    assert!(error.to_string().contains("database is locked"), "{error}");
    txn.rollback().await.unwrap();
    assert_eq!(
        other
            .execute_unprepared(insert)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
}

#[tokio::test]
async fn transaction_reuses_its_snapshot_when_a_configuration_writer_is_waiting() {
    let db = test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    let txn = db.begin().await.unwrap();
    let first = txn.config_read().await;
    let writer_context = db.config_context().clone();
    let writer = tokio::spawn(async move {
        writer_context
            .update::<_, DbErr, _>(|config| {
                config.usage_retention.turn_days = 7;
                Ok(Some(()))
            })
            .await
    });
    tokio::task::yield_now().await;
    assert!(!writer.is_finished());
    let second = txn.config_read().await;
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(second.usage_retention.turn_days, 30);
    drop(first);
    drop(second);
    txn.commit().await.unwrap();
    writer.await.unwrap().unwrap();
    assert_eq!(db.config_read().await.usage_retention.turn_days, 7);
}

#[tokio::test]
async fn policy_compare_and_swap_preserves_other_sections() {
    let db = test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    let initial = crate::subagent_policy::read(&db).await.unwrap();
    let request = desk_agent_protocol::ai_agent::subagent_policy::UpdateSubAgentPolicy {
        expected_revision: initial.revision,
        limits: desk_agent_protocol::ai_agent::subagent_policy::SubAgentLimits {
            max_subagents_per_root: 8,
            activation_model_calls: 45,
            activation_tool_calls: 60,
        },
    };
    let (first, second) = tokio::join!(
        crate::subagent_policy::update(&db, &request),
        crate::subagent_policy::update(&db, &request)
    );
    assert_ne!(first.is_ok(), second.is_ok());
    crate::usage_retention::save(
        &db,
        UsageRetentionConfig {
            turn_days: 7,
            agent_session_days: 14,
        },
    )
    .await
    .unwrap();
    let saved = db.config_read().await;
    assert_eq!(saved.subagent_policy.limits.max_subagents_per_root, 8);
    assert_eq!(saved.subagent_policy.limits.activation_model_calls, 45);
    assert_eq!(saved.subagent_policy.limits.activation_tool_calls, 60);
    assert_eq!(saved.usage_retention.turn_days, 7);
}

#[tokio::test]
async fn automation_limit_is_file_owned_bounded_and_revisioned() {
    use desk_agent_protocol::ai_agent::automation_policy::UpdateAutomationPolicy;
    let db = test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    let initial = crate::automation_policy::read(&db).await;
    assert_eq!(initial.max_auto_turns_per_chain, 100);
    let update = |expected_revision, max_auto_turns_per_chain| UpdateAutomationPolicy {
        expected_revision,
        max_auto_turns_per_chain,
        auto_trigger_enabled: None,
    };
    for invalid in [0, 501] {
        assert!(matches!(
            crate::automation_policy::update(&db, &update(initial.revision, invalid)).await,
            Err(crate::automation_policy::WriteError::Invalid)
        ));
    }
    let at_max = crate::automation_policy::update(&db, &update(initial.revision, 500))
        .await
        .unwrap();
    assert_eq!(at_max.max_auto_turns_per_chain, 500);
    let saved = crate::automation_policy::update(&db, &update(at_max.revision, 8))
        .await
        .unwrap();
    assert_eq!(saved.revision, initial.revision + 2);
    assert!(matches!(
        crate::automation_policy::update(&db, &update(initial.revision, 9)).await,
        Err(crate::automation_policy::WriteError::Conflict)
    ));
    assert_eq!(
        crate::automation_policy::max_auto_turns_per_chain(&db).await,
        8
    );
    let config: GlobalConfig = (**db.config_read().await).clone();
    let encoded = toml::to_string(&config).unwrap();
    assert!(encoded.contains("[automation_policy]"));
    assert!(encoded.contains("maxAutoTurnsPerChain = 8"));
}

#[tokio::test]
async fn auto_trigger_switch_is_file_owned_and_survives_restarts() {
    use crate::automation_policy::{auto_trigger_enabled, read, update};
    use desk_agent_protocol::ai_agent::automation_policy::UpdateAutomationPolicy;
    // A file without the key reads as on.
    let empty: GlobalConfig =
        toml::from_str("[automation_policy]\nmaxAutoTurnsPerChain = 20").unwrap();
    assert!(empty.automation_policy.auto_trigger_enabled);

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("signal.sqlite");
    let url = format!("sqlite://{}?mode=rwc", path.display());
    let file = path.with_extension("config.toml");
    let db = test_support::Database::connect(&url).await.unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    assert!(auto_trigger_enabled(&db).await);

    let off = update(
        &db,
        &UpdateAutomationPolicy {
            expected_revision: 0,
            max_auto_turns_per_chain: 20,
            auto_trigger_enabled: Some(false),
        },
    )
    .await
    .unwrap();
    assert!(!off.auto_trigger_enabled);
    let document = std::fs::read_to_string(&file).unwrap();
    assert!(
        document.contains("autoTriggerEnabled = false"),
        "{document}"
    );

    // A restart and a rebuilt runtime database keep the switch.
    db.close().await.unwrap();
    std::fs::remove_file(&path).unwrap();
    let db = test_support::Database::connect(&url).await.unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    assert_eq!(read(&db).await, off);
    assert!(!auto_trigger_enabled(&db).await);

    // An older client that omits the switch keeps the stored value.
    let older: UpdateAutomationPolicy = serde_json::from_value(serde_json::json!({
        "expectedRevision": off.revision,
        "maxAutoTurnsPerChain": 7
    }))
    .unwrap();
    let kept = update(&db, &older).await.unwrap();
    assert_eq!(kept.max_auto_turns_per_chain, 7);
    assert!(!kept.auto_trigger_enabled);
    db.close().await.unwrap();
    let db = test_support::Database::connect(&url).await.unwrap();
    assert!(!auto_trigger_enabled(&db).await);
    assert!(
        std::fs::read_to_string(&file)
            .unwrap()
            .contains("autoTriggerEnabled = false")
    );
}

#[tokio::test]
async fn web_page_read_limit_is_file_owned_bounded_and_revisioned() {
    use desk_agent_protocol::ai_agent::web_research_policy::UpdateWebResearchPolicy;
    let db = test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    assert_eq!(
        crate::web_research_policy::max_fetch_bytes(&db).await,
        128 * 1024
    );
    let initial = crate::web_research_policy::read(&db).await;
    let update = |expected_revision, max_fetch_bytes| UpdateWebResearchPolicy {
        expected_revision,
        max_fetch_bytes,
    };
    assert!(matches!(
        crate::web_research_policy::update(&db, &update(initial.revision, 1)).await,
        Err(crate::web_research_policy::WriteError::Invalid)
    ));
    crate::web_research_policy::update(&db, &update(initial.revision, 512 * 1024))
        .await
        .unwrap();
    assert!(matches!(
        crate::web_research_policy::update(&db, &update(initial.revision, 256 * 1024)).await,
        Err(crate::web_research_policy::WriteError::Conflict)
    ));
    assert_eq!(
        crate::web_research_policy::max_fetch_bytes(&db).await,
        512 * 1024
    );
    let config: GlobalConfig = (**db.config_read().await).clone();
    let encoded = toml::to_string(&config).unwrap();
    assert!(encoded.contains("[web_research_policy]"));
    assert!(encoded.contains("maxFetchBytes = 524288"));
}

struct FailingFile;
#[async_trait]
impl ConfigPersistence for FailingFile {
    async fn persist(&self, _: &GlobalConfig) -> Result<std::io::Result<()>, DbErr> {
        Err(DbErr::Custom("test write failed before replacement".into()))
    }
}

#[tokio::test]
async fn write_failure_does_not_publish_candidate_configuration() {
    let mut initial = GlobalConfig::default();
    initial.initialize_metadata().unwrap();
    let context = ConfigContext::new(initial, Arc::new(FailingFile)).unwrap();
    assert!(
        context
            .update::<_, DbErr, _>(|config| {
                config.usage_retention.turn_days = 7;
                Ok(Some(()))
            })
            .await
            .is_err()
    );
    assert_eq!(context.read().await.usage_retention.turn_days, 30);
}

#[test]
fn stopped_file_edits_preserve_the_existing_prompt_cache_reset_rules() {
    let mut config = GlobalConfig::default();
    config.ai_gateway.wire_protocol =
        Some(desk_diagnose_core::model_profile::WireProtocol::AnthropicMessages);
    config.ai_gateway.model = Some("initial-model".into());
    config.ai_gateway.base_url = Some("https://api.anthropic.example".into());
    config.ai_gateway.max_context_tokens = Some(131_072);
    config.ai_gateway.request_options =
        serde_json::json!({"prompt_cache": {"mode": "anthropic_explicit", "cache_history": true}});
    config.initialize_metadata().unwrap();
    let original_profile = config.ai_gateway.profile_revision;
    config.ai_gateway.model = Some("edited-model".into());
    config.initialize_metadata().unwrap();
    assert_eq!(
        config.ai_gateway.request_options["prompt_cache"]["cache_history"],
        false
    );
    assert_eq!(config.ai_gateway.profile_revision, original_profile + 1);
    config.ai_gateway.api_key = Some("synthetic-key".into());
    config.initialize_metadata().unwrap();
    assert!(
        config
            .ai_gateway
            .request_options
            .get("prompt_cache")
            .is_none()
    );
}

#[tokio::test]
async fn rebuilding_runtime_databases_preserves_the_file_and_rebuilding_metadata_expires_probes() {
    use sea_orm::{ConnectionTrait, EntityTrait};
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("signal.sqlite");
    let url = format!("sqlite://{}?mode=rwc", path.display());
    let db = test_support::Database::connect(&url).await.unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::model_provider::save(
        &db,
        ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            base_url: Some("https://model.example/v1".into()),
            model: Some("persisted-model".into()),
            api_key: Some("synthetic-restart-key".into()),
            max_context_tokens: Some(131_072),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let original = crate::model_provider::load(&db).await.unwrap();
    crate::terminal_completion_config::update(
        &db,
        &desk_signal_facade::terminal_completion::UpdateTerminalCompletionRequest {
            expected_revision: 0,
            max_output_tokens: 32768,
        },
    )
    .await
    .unwrap();
    crate::context_management_config::update(
        &db,
        &desk_signal_facade::context_management::UpdateContextManagementRequest {
            compression_history_target_percent: 50,
            compression_trigger_percent: 80,
            expected_revision: 0,
            summary_max_output_tokens: 128000,
        },
    )
    .await
    .unwrap();
    let observation = crate::model_provider::ModelProbeObservation {
        connection_revision: original.connection_revision,
        profile_revision: original.profile_revision,
        tested_at: desk_agent_data_store::datetime::utc_now(),
        reasoning_observed: false,
        reasoning_tokens: None,
        stop_reason: Some("stop".into()),
        validated_capabilities: serde_json::json!({"text": true}),
        current: true,
    };
    assert!(
        crate::model_provider::save_probe_observation_if_current(
            &db,
            &original.config_instance,
            observation.clone()
        )
        .await
        .unwrap()
    );
    let old_seam = crate::model_dial::SignalModelSeam::from_config(&original).unwrap();
    db.close().await.unwrap();
    let file = path.with_extension("config.toml");
    let mut global: GlobalConfig =
        toml::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    global.metadata = Metadata::default();
    std::fs::write(&file, toml::to_string(&global).unwrap()).unwrap();
    let db = test_support::Database::connect(&url).await.unwrap();
    assert!(
        !crate::model_provider::load(&db)
            .await
            .unwrap()
            .probe_observation
            .unwrap()
            .current
    );
    assert!(
        !crate::model_provider::save_probe_observation_if_current(
            &db,
            &original.config_instance,
            observation
        )
        .await
        .unwrap()
    );
    assert!(old_seam.validate_current_on(&db).await.is_err());
    assert_eq!(
        crate::entity::model_probe_observation::Entity::find()
            .all(&db)
            .await
            .unwrap()
            .len(),
        1
    );
    db.close().await.unwrap();
    std::fs::remove_file(&path).unwrap();
    let db = test_support::Database::connect(&url).await.unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    assert_eq!(
        crate::terminal_completion_config::read(&db)
            .await
            .unwrap()
            .max_output_tokens,
        32768
    );
    assert_eq!(
        crate::context_management_config::read(&db)
            .await
            .unwrap()
            .summary_max_output_tokens,
        128000
    );
    assert_eq!(
        crate::model_provider::load(&db)
            .await
            .unwrap()
            .api_key
            .as_deref(),
        Some("synthetic-restart-key")
    );
    let metrics = crate::model_metrics::store::Store::new(db.clone(), false, "rebuild".into());
    crate::model_metrics::runtime::create_schema(&db)
        .await
        .unwrap();
    metrics.initialize_settings(1000).await.unwrap();
    let columns = db
        .query_all_raw(sea_orm::Statement::from_string(
            db.get_database_backend(),
            "PRAGMA table_info(model_metric_state)".to_owned(),
        ))
        .await
        .unwrap();
    assert!(columns.iter().all(|column| !matches!(
        column.try_get::<String>("", "name").unwrap().as_str(),
        "settings_json" | "revision"
    )));
    assert_eq!(
        metrics.load_settings().await.unwrap(),
        db.config_read().await.model_metrics
    );
}

#[test]
fn auxiliary_output_policies_round_trip_and_manual_edits_advance_revisions() {
    let mut config = GlobalConfig::default();
    config.context_management.summary_max_output_tokens = 32768;
    config.context_management.compression_history_target_percent = 73;
    config.terminal_completion.max_output_tokens = 128000;
    config.initialize_metadata().unwrap();
    let document = toml::to_string(&config).unwrap();
    let mut reopened: GlobalConfig = toml::from_str(&document).unwrap();
    assert_eq!(reopened.context_management.summary_max_output_tokens, 32768);
    assert_eq!(
        reopened
            .context_management
            .compression_history_target_percent,
        73
    );
    assert_eq!(reopened.terminal_completion.max_output_tokens, 128000);
    assert!(!reopened.initialize_metadata().unwrap());
    let changed = document.replace("max_output_tokens = 128000", "max_output_tokens = 64000");
    let mut edited: GlobalConfig = toml::from_str(&changed).unwrap();
    assert!(edited.initialize_metadata().unwrap());
    assert_eq!(
        edited.terminal_completion.revision,
        config.terminal_completion.revision + 1
    );
    for value in ["0", "-1", "1.5", "4294967296"] {
        assert!(
            toml::from_str::<GlobalConfig>(&format!(
                "[terminal_completion]\nmax_output_tokens = {value}"
            ))
            .is_err()
        );
    }
}

#[tokio::test]
async fn failed_policy_save_keeps_the_live_policy_and_revision() {
    let mut initial = GlobalConfig::default();
    initial.initialize_metadata().unwrap();
    let context = ConfigContext::new(initial.clone(), Arc::new(FailingFile)).unwrap();
    let db = connection::DatabaseConnection::new(
        sea_orm::Database::connect("sqlite::memory:").await.unwrap(),
        context.clone(),
    );
    let mut policy = initial.agent_data_policy.clone();
    policy.limits.retrieval.relevance_hits = 100;
    let request = desk_agent_protocol::ai_agent::user_instructions::AgentDataPolicyUpdate {
        expected_revision: policy.revision,
        policy,
    };
    assert!(matches!(
        crate::agent_data_config::update_policy(&db, &request).await,
        Err(crate::agent_data_config::WriteError::Backend(_))
    ));
    assert_eq!(
        context.read().await.agent_data_policy,
        initial.agent_data_policy
    );
}

#[test]
fn file_policy_errors_name_the_field_and_small_read_budgets_remain_valid() {
    let mut config = GlobalConfig::default();
    config.agent_data_policy.limits.retrieval.episode.read_bytes = 1;
    assert!(config.validate().is_ok());
    config
        .agent_data_policy
        .limits
        .retrieval
        .episode
        .response_bytes = 4;
    assert!(
        config
            .validate()
            .unwrap_err()
            .to_string()
            .contains("limits.retrieval.episode.response_bytes")
    );
    config
        .agent_data_policy
        .limits
        .retrieval
        .episode
        .response_bytes = 32768;
    config.agent_data_policy.history_retention_days = 0;
    assert!(
        config
            .validate()
            .unwrap_err()
            .to_string()
            .contains("history_retention_days")
    );
}

#[tokio::test]
async fn redaction_rules_are_file_owned_revisioned_and_survive_restarts() {
    use crate::redaction_rules_config::{WriteError, read, update};
    use desk_signal_facade::redaction_rules::{
        RedactionMatchType, RedactionRuleDto, UpdateRedactionRulesRequest,
    };
    let rule = |value: &str| RedactionRuleDto {
        kind: "acme_token".into(),
        match_type: RedactionMatchType::Pattern,
        value: value.into(),
    };
    let request = |expected_revision, rules| UpdateRedactionRulesRequest {
        expected_revision,
        rules,
    };
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("signal.sqlite");
    let url = format!("sqlite://{}?mode=rwc", path.display());
    let file = path.with_extension("config.toml");
    let db = test_support::Database::connect(&url).await.unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    assert_eq!(read(&db).await.revision, 0);

    // An invalid set leaves the file and the live rules unchanged.
    let before = std::fs::read_to_string(&file).unwrap();
    let Err(WriteError::Invalid(error)) = update(&db, &request(0, vec![rule("a")])).await else {
        panic!("expected an invalid rule");
    };
    assert_eq!(error.index, Some(0));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), before);

    let saved = update(&db, &request(0, vec![rule("acme_[a-z0-9]{16}")]))
        .await
        .unwrap();
    assert_eq!(
        (
            saved.revision,
            db.config_read().await.redaction_compiled.revision()
        ),
        (1, 1)
    );
    assert!(matches!(
        update(&db, &request(0, vec![])).await,
        Err(WriteError::Conflict)
    ));
    let document = std::fs::read_to_string(&file).unwrap();
    assert!(document.contains("[[redaction.rules]]"), "{document}");
    assert!(document.contains("pattern = \"acme_[a-z0-9]{16}\""));
    // Other sections still save; their validation never runs these rules.
    crate::terminal_completion_config::update(
        &db,
        &desk_signal_facade::terminal_completion::UpdateTerminalCompletionRequest {
            expected_revision: 0,
            max_output_tokens: 32768,
        },
    )
    .await
    .unwrap();
    assert_eq!(db.config_read().await.redaction_compiled.revision(), 1);

    // A restart and a rebuilt runtime database keep the file-owned rules.
    db.close().await.unwrap();
    std::fs::remove_file(&path).unwrap();
    let db = test_support::Database::connect(&url).await.unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    assert_eq!(read(&db).await, saved);
    assert_eq!(db.config_read().await.redaction_compiled.revision(), 1);

    // Clearing is a new revision and stays empty after a restart.
    let cleared = update(&db, &request(1, vec![])).await.unwrap();
    assert_eq!((cleared.revision, cleared.rules.len()), (2, 0));
    assert!(db.config_read().await.redaction_compiled.is_empty());
    db.close().await.unwrap();
    let db = test_support::Database::connect(&url).await.unwrap();
    assert_eq!(read(&db).await, cleared);
    assert!(db.config_read().await.redaction_compiled.is_empty());
}

#[test]
fn redaction_section_defaults_to_empty_and_file_edits_advance_its_revision() {
    let mut config = GlobalConfig::default();
    config.initialize_metadata().unwrap();
    let mut table: toml::Table = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
    // A document written before the section existed loads as empty rules.
    table.remove("redaction");
    let mut reopened: GlobalConfig = toml::from_str(&toml::to_string(&table).unwrap()).unwrap();
    assert!(reopened.redaction.rules.is_empty());
    reopened.initialize_metadata().unwrap();
    assert_eq!(reopened.redaction.revision, 0);

    // A stopped-service edit is coordinated like any other section.
    let section = |pattern: &str| {
        toml::from_str::<toml::Value>(&format!(
            "revision = \"0\"\n[[rules]]\nkind = \"acme_token\"\npattern = '{pattern}'\n"
        ))
        .unwrap()
    };
    table.insert("redaction".into(), section("acme_[a-z0-9]{16}"));
    let mut edited: GlobalConfig = toml::from_str(&toml::to_string(&table).unwrap()).unwrap();
    assert!(edited.initialize_metadata().unwrap());
    assert_eq!(edited.redaction.revision, 1);
    assert_eq!(edited.redaction_compiled.revision(), 1);
    assert!(!edited.redaction_compiled.is_empty());

    // An invalid rule refuses the whole document.
    table.insert("redaction".into(), section("a"));
    assert!(toml::from_str::<GlobalConfig>(&toml::to_string(&table).unwrap()).is_err());
}

struct PausedPersistence {
    entered: tokio::sync::Notify,
    resume: tokio::sync::Notify,
    written: std::sync::atomic::AtomicU32,
}

#[async_trait]
impl ConfigPersistence for PausedPersistence {
    async fn persist(&self, config: &GlobalConfig) -> Result<std::io::Result<()>, DbErr> {
        self.entered.notify_one();
        self.resume.notified().await;
        self.written.store(
            config.usage_retention.turn_days,
            std::sync::atomic::Ordering::SeqCst,
        );
        Ok(Err(std::io::Error::other("directory sync failed")))
    }
}

#[tokio::test]
async fn detached_commit_publishes_replaced_file_even_when_directory_sync_fails() {
    let mut initial = GlobalConfig::default();
    initial.initialize_metadata().unwrap();
    let file = Arc::new(PausedPersistence {
        entered: tokio::sync::Notify::new(),
        resume: tokio::sync::Notify::new(),
        written: std::sync::atomic::AtomicU32::new(0),
    });
    let context = ConfigContext::new(initial, file.clone()).unwrap();
    for days in [7, 8] {
        let target = context.clone();
        let request = tokio::spawn(async move {
            target
                .update::<_, DbErr, _>(|config| {
                    config.usage_retention.turn_days = days;
                    Ok(Some(()))
                })
                .await
        });
        file.entered.notified().await;
        if days == 7 {
            request.abort();
            assert!(request.await.unwrap_err().is_cancelled());
            file.resume.notify_one();
        } else {
            file.resume.notify_one();
            assert!(
                request
                    .await
                    .unwrap()
                    .unwrap_err()
                    .to_string()
                    .contains("applied")
            );
        }
        assert_eq!(context.read().await.usage_retention.turn_days, days);
        assert_eq!(file.written.load(std::sync::atomic::Ordering::SeqCst), days);
    }
}

#[test]
fn gateway_profiles_toml_roundtrip_strict_decoding_and_stopped_edit_unbinding() {
    use desk_diagnose_core::model_profile::{OutputLimitField, WireProtocol};
    let profile_id = uuid::Uuid::new_v4().to_string();
    let approval_id = uuid::Uuid::new_v4().to_string();
    let mut config = GlobalConfig::default();
    config.ai_gateway.wire_protocol = Some(WireProtocol::OpenAiChatCompletions);
    config.ai_gateway.model = Some("m1".into());
    config.ai_gateway.base_url = Some("https://main.example/v1".into());
    config.ai_gateway.api_key = Some("sk-main".into());
    config.ai_gateway.max_context_tokens = Some(131_072);
    config.ai_gateway_profiles.active_profile_id = Some(profile_id.clone());
    config
        .ai_gateway_profiles
        .profiles
        .push(crate::gateway_profiles::SavedMainGatewayProfile {
            id: profile_id.clone(),
            name: "Main A".into(),
            wire_protocol: WireProtocol::OpenAiChatCompletions,
            model: "m1".into(),
            supports_image_input: true,
            base_url: "https://main.example/v1".into(),
            api_key: Some("sk-main".into()),
            reasoning_contract: Default::default(),
            anthropic_prefix_binding: false,
            profile_schema_version: desk_diagnose_core::model_profile::MODEL_PROFILE_SCHEMA_VERSION,
            request_options: serde_json::json!({"reasoning_effort": "medium"}),
            output_limit_field: OutputLimitField::MaxTokens,
            runtime_max_output_tokens: 4096,
            max_context_tokens: 131_072,
            response_format: crate::model_provider::ResponseFormatMode::JsonObject,
        });
    config.approval_gateway_profiles.active_profile_id = Some(approval_id.clone());
    config.approval_gateway_profiles.profiles.push(
        crate::gateway_profiles::SavedApprovalGatewayProfile {
            id: approval_id.clone(),
            name: "Approval A".into(),
            wire_protocol: WireProtocol::OpenAiResponses,
            model: "a1".into(),
            base_url: "https://approval.example/v1".into(),
            api_key: Some("sk-app".into()),
            reasoning_contract: Default::default(),
            anthropic_prefix_binding: false,
            profile_schema_version: desk_diagnose_core::model_profile::MODEL_PROFILE_SCHEMA_VERSION,
            request_options: serde_json::json!({}),
            output_limit_field: OutputLimitField::MaxOutputTokens,
            runtime_max_output_tokens: 2048,
            max_context_tokens: 131_072,
        },
    );
    config.initialize_metadata().unwrap();
    let encoded = toml::to_string(&config).unwrap();
    let mut decoded: GlobalConfig = toml::from_str(&encoded).unwrap();
    assert!(!decoded.initialize_metadata().unwrap());
    assert_eq!(decoded.ai_gateway_profiles.profiles.len(), 1);
    assert_eq!(decoded.approval_gateway_profiles.profiles.len(), 1);

    // Stopped edit to ai_gateway.model changes the endpoint-model binding and clears active_profile_id.
    let mut table: toml::Table = toml::from_str(&encoded).unwrap();
    table["ai_gateway"]
        .as_table_mut()
        .unwrap()
        .insert("model".into(), toml::Value::String("m2".into()));
    let mut edited: GlobalConfig = toml::from_str(&toml::to_string(&table).unwrap()).unwrap();
    assert!(edited.initialize_metadata().unwrap());
    assert_eq!(edited.ai_gateway_profiles.active_profile_id, None);
    assert_eq!(edited.ai_gateway_profiles.revision, 2);
    let reencoded = toml::to_string(&edited).unwrap();
    let mut second_boot: GlobalConfig = toml::from_str(&reencoded).unwrap();
    assert!(!second_boot.initialize_metadata().unwrap());

    // Strict decoding rejections: raw request_options in profile section, dual-write, unknown field, invalid UUID, leading zero.
    let mut bad_raw_table: toml::Table = toml::from_str(&encoded).unwrap();
    let p0 = bad_raw_table["ai_gateway_profiles"]["profiles"]
        .as_array_mut()
        .unwrap()[0]
        .as_table_mut()
        .unwrap();
    p0.remove("request_options_json");
    p0.insert(
        "request_options".into(),
        toml::Value::Table(toml::Table::new()),
    );
    assert!(toml::from_str::<GlobalConfig>(&toml::to_string(&bad_raw_table).unwrap()).is_err());

    let mut bad_dual_table: toml::Table = toml::from_str(&encoded).unwrap();
    bad_dual_table["ai_gateway_profiles"]["profiles"]
        .as_array_mut()
        .unwrap()[0]
        .as_table_mut()
        .unwrap()
        .insert(
            "request_options".into(),
            toml::Value::Table(toml::Table::new()),
        );
    assert!(toml::from_str::<GlobalConfig>(&toml::to_string(&bad_dual_table).unwrap()).is_err());

    let mut bad_unknown_table: toml::Table = toml::from_str(&encoded).unwrap();
    bad_unknown_table["ai_gateway_profiles"]["profiles"]
        .as_array_mut()
        .unwrap()[0]
        .as_table_mut()
        .unwrap()
        .insert("extra_key".into(), toml::Value::Boolean(true));
    assert!(toml::from_str::<GlobalConfig>(&toml::to_string(&bad_unknown_table).unwrap()).is_err());

    let mut bad_rev_table: toml::Table = toml::from_str(&encoded).unwrap();
    bad_rev_table["ai_gateway_profiles"]
        .as_table_mut()
        .unwrap()
        .insert("revision".into(), toml::Value::String("01".into()));
    assert!(toml::from_str::<GlobalConfig>(&toml::to_string(&bad_rev_table).unwrap()).is_err());

    let bad_uuid = encoded.replace(&profile_id, "not-a-uuid");
    assert!(toml::from_str::<GlobalConfig>(&bad_uuid).is_err());
}

#[test]
fn u64_max_in_non_gateway_section_is_preserved_while_profile_revision_overflow_fails_closed() {
    let mut config = GlobalConfig::default();
    config.agent_skill_settings.revision = u64::MAX;
    config.initialize_metadata().unwrap();
    let encoded = toml::to_string(&config).unwrap();
    let mut reopened: GlobalConfig = toml::from_str(&encoded).unwrap();
    assert!(!reopened.initialize_metadata().unwrap());
    assert_eq!(reopened.agent_skill_settings.revision, u64::MAX);

    let mut overflow = GlobalConfig::default();
    overflow.ai_gateway.connection_revision = i64::MAX;
    let err = overflow
        .ai_gateway
        .try_apply_update(crate::model_provider::ModelProviderUpdate {
            model: Some("next".into()),
            base_url: Some("https://api.example/v1".into()),
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            api_key: Some("sk-next".into()),
            ..Default::default()
        })
        .unwrap_err();
    assert!(err.contains("overflow"));
}

#[test]
fn configuration_layer_is_isolated_from_connection_and_profile_revisions_while_response_format_bumps_profile()
 {
    let mut base = GlobalConfig::default();
    base.ai_gateway.wire_protocol =
        Some(desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions);
    base.ai_gateway.model = Some("m".into());
    base.ai_gateway.base_url = Some("https://api.example/v1".into());
    base.ai_gateway.api_key = Some("sk-1".into());
    base.ai_gateway.max_context_tokens = Some(131_072);
    base.initialize_metadata().unwrap();

    let mut next_cfg = base.ai_gateway.clone();
    next_cfg
        .try_apply_update(crate::model_provider::ModelProviderUpdate {
            exec_enabled: Some(!base.ai_gateway.exec_enabled),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        next_cfg.connection_revision,
        base.ai_gateway.connection_revision
    );
    assert_eq!(next_cfg.profile_revision, base.ai_gateway.profile_revision);
    assert_eq!(
        next_cfg.configuration_revision,
        base.ai_gateway.configuration_revision + 1
    );

    let mut next_fmt = base.ai_gateway.clone();
    next_fmt
        .try_apply_update(crate::model_provider::ModelProviderUpdate {
            response_format: Some(crate::model_provider::ResponseFormatMode::JsonSchema),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        next_fmt.connection_revision,
        base.ai_gateway.connection_revision
    );
    assert_eq!(
        next_fmt.profile_revision,
        base.ai_gateway.profile_revision + 1
    );
}

#[test]
fn speech_gateway_toml_round_trips_and_manual_edits_bump_matching_revisions() {
    let mut config = GlobalConfig::default();
    config.speech_gateway.enabled = true;
    config.speech_gateway.asr_enabled = true;
    config.speech_gateway.tts_enabled = true;
    config.speech_gateway.speech_wire_protocol =
        Some(desk_agent_protocol::speech::SpeechWireProtocol::DeepseekSpeechV1);
    config.speech_gateway.base_url = Some("https://api.example.com/v1".into());
    config.speech_gateway.api_key = Some("synthetic-speech-key".into());
    config.speech_gateway.voice = Some("voice-a".into());
    config.speech_gateway.request_timeout_ms = 20_000;
    config.initialize_metadata().unwrap();

    let encoded = toml::to_string(&config).unwrap();
    assert!(encoded.contains("[speech_gateway]"));
    assert!(encoded.contains("connection_revision = \"1\""));
    assert!(encoded.contains("configuration_revision = \"1\""));

    let mut reopened: GlobalConfig = toml::from_str(&encoded).unwrap();
    assert!(!reopened.initialize_metadata().unwrap());
    assert_eq!(reopened.speech_gateway, config.speech_gateway);
    assert!(!format!("{:?}", reopened.speech_gateway).contains("synthetic-speech-key"));

    // Editing a non-connection field bumps only configuration_revision.
    let edited_cfg = encoded.replace("request_timeout_ms = 20000", "request_timeout_ms = 25000");
    let mut reopened_cfg: GlobalConfig = toml::from_str(&edited_cfg).unwrap();
    assert!(reopened_cfg.initialize_metadata().unwrap());
    assert_eq!(reopened_cfg.speech_gateway.connection_revision, 1);
    assert_eq!(reopened_cfg.speech_gateway.configuration_revision, 2);

    // Editing a connection field bumps both connection_revision and configuration_revision.
    let edited_conn = encoded.replace(
        "base_url = \"https://api.example.com/v1\"",
        "base_url = \"https://api2.example.com/v1\"",
    );
    let mut reopened_conn: GlobalConfig = toml::from_str(&edited_conn).unwrap();
    assert!(reopened_conn.initialize_metadata().unwrap());
    assert_eq!(reopened_conn.speech_gateway.connection_revision, 2);
    assert_eq!(reopened_conn.speech_gateway.configuration_revision, 2);

    // Missing [speech_gateway] in an older config file defaults cleanly without bumping.
    let mut legacy_value: toml::Value = toml::from_str(&encoded).unwrap();
    legacy_value
        .as_table_mut()
        .unwrap()
        .remove("speech_gateway");
    if let Some(meta) = legacy_value
        .get_mut("oss_config_metadata")
        .and_then(toml::Value::as_table_mut)
    {
        for map_key in ["fingerprints", "revisions"] {
            if let Some(m) = meta.get_mut(map_key).and_then(toml::Value::as_table_mut) {
                m.remove("speech_gateway.connection");
                m.remove("speech_gateway.configuration");
            }
        }
    }
    let mut legacy: GlobalConfig =
        toml::from_str(&toml::to_string(&legacy_value).unwrap()).unwrap();
    // Adding missing section metadata asks to save once, while revisions stay at default 1.
    assert!(legacy.initialize_metadata().unwrap());
    assert_eq!(legacy.speech_gateway, SpeechGatewayConfig::default());
    assert_eq!(legacy.speech_gateway.connection_revision, 1);
    assert_eq!(legacy.speech_gateway.configuration_revision, 1);
    assert!(!legacy.initialize_metadata().unwrap());
}
