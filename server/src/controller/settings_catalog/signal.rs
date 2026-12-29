//! Build metadata directly from the OSS file snapshot. Never query providers,
//! load user data, or expose object names, connection details or secret values.
use desk_signal::config::GlobalConfig;
use desk_utils::settings_catalog::{POLICY_FIELDS, SettingOrigin, field_origin};

pub(super) fn append(config: &GlobalConfig, mut add: impl FnMut(&str, &str, SettingOrigin)) {
    let defaults = &super::DEFAULTS.global_config;
    let from_override = SettingOrigin::from_override;
    let fixed = SettingOrigin::from_difference;
    // Only the numeric, nested data limits need a dynamic path lookup. Never
    // serialize connection profiles, instructions, redaction rules or credentials.
    static DEFAULT_DATA: std::sync::LazyLock<serde_json::Value> = std::sync::LazyLock::new(|| {
        serde_json::json!(super::DEFAULTS.global_config.agent_data_policy)
    });
    let data = serde_json::json!(config.agent_data_policy);

    // The catalog uses Rust field names even for camelCase wire DTOs.
    macro_rules! policy {
        ($key:expr, $($section:ident.$field:ident $(.$leaf:ident)?),+ $(,)?) => {
            match $key {
                $(concat!(stringify!($section), ".", stringify!($field) $(, ".", stringify!($leaf))?) =>
                    fixed(config.$section.$field$(.$leaf)? != defaults.$section.$field$(.$leaf)?),)+
                _ => unreachable!("unmapped OSS policy field {}", $key),
            }
        };
    }
    for &(group, keys) in POLICY_FIELDS {
        for &key in keys {
            let origin = match key {
                "agent_bundled_skills.disabled" => {
                    from_override(!config.agent_bundled_skills.disabled.is_empty())
                }
                "issue_connections.connections" => {
                    from_override(!config.issue_connections.connections.is_empty())
                }
                "redaction.rules" => from_override(!config.redaction.rules.is_empty()),
                _ if group == "agent-data" => field_origin(
                    &data,
                    &DEFAULT_DATA,
                    key.trim_start_matches("agent_data_policy."),
                ),
                _ => policy!(
                    key,
                    model_metrics.enabled,
                    model_metrics.detail_days,
                    model_metrics.five_minute_days,
                    model_metrics.hourly_days,
                    model_metrics.mutable_days,
                    model_metrics.detail_row_budget,
                    model_metrics.event_row_budget,
                    model_metrics.compact_row_budget,
                    model_metrics.rollup_row_budget,
                    model_metrics.series_per_bucket,
                    context_management.summary_max_output_tokens,
                    context_management.compression_history_target_percent,
                    context_management.compression_trigger_percent,
                    schedule_budget_policy.maximum.max_runs_per_utc_day,
                    schedule_budget_policy.maximum.max_calls_per_run,
                    schedule_budget_policy.maximum.max_model_tokens_per_run,
                    schedule_budget_policy.maximum.max_runtime_seconds,
                    subagent_policy.limits.max_subagents_per_root,
                    subagent_policy.limits.activation_model_calls,
                    subagent_policy.limits.activation_tool_calls,
                    goal_budget_policy.limits.active_time_ms,
                    goal_budget_policy.limits.deadline_ms,
                    goal_budget_policy.limits.model_tokens,
                    goal_budget_policy.limits.model_calls,
                    goal_budget_policy.limits.tool_calls,
                    goal_budget_policy.limits.slices,
                    goal_budget_policy.limits.stalled_slices,
                    goal_budget_policy.device_unavailable_max_ms,
                    goal_budget_policy.owner_question_timeout_ms,
                    web_research_policy.max_fetch_bytes,
                    web_search.provider,
                    agent_skill_settings.enable_remote_skill_fetch,
                    automation_policy.auto_trigger_enabled,
                    automation_policy.max_auto_turns_per_chain,
                ),
            };
            add(group, key, origin);
        }
    }
    macro_rules! fields {
        ($group:literal, $section:ident $(.$child:ident)?, $($field:ident),+ $(,)?) => {{
            let current = &config.$section$(.$child)?;
            let initial = &defaults.$section$(.$child)?;
            let prefix = concat!(stringify!($section) $(, ".", stringify!($child))?);
            $(add($group, &format!("{}.{}", prefix, stringify!($field)),
                fixed(current.$field != initial.$field));)+
        }};
    }
    fields!(
        "personalization",
        agent_data_settings,
        automatic_memory_enabled,
        model_history_search_enabled
    );
    for key in [
        "preferences.adaptiveBitrateEnabled",
        "preferences.adaptiveQualityEnabled",
    ] {
        add("controller", key, SettingOrigin::Required);
    }
    add(
        "signal-token",
        "system.local_signaling_token",
        SettingOrigin::Required,
    );
    fields!("device-codes", device_codes, length);
    fields!(
        "device-codes",
        access_code_protection.policy,
        request_window_sec,
        network_max_attempts,
        backoff_enabled,
        failure_window_sec,
        max_failures,
        lock_base_sec,
        lock_max_sec
    );
    fields!(
        "gateway",
        ai_gateway,
        supports_image_input,
        response_format,
        exec_enabled,
        max_same_tool_calls_per_turn,
        max_steps_per_turn,
        exec_approval_timeout_secs,
        application_scope_default_uses
    );
    fields!("approval", approval_gateway, enabled);
    fields!(
        "approval",
        approval_trace,
        enabled,
        retention_days,
        max_trace_bytes,
        storage_budget_bytes
    );
    fields!("approval", approval_runtime, format_retry_count);
    fields!(
        "gateway",
        speech_gateway,
        enabled,
        asr_enabled,
        tts_enabled,
        request_timeout_ms
    );
    for (field, present) in [
        (
            "speech_wire_protocol",
            config.speech_gateway.speech_wire_protocol.is_some(),
        ),
        (
            "base_url",
            config
                .speech_gateway
                .base_url
                .as_deref()
                .is_some_and(|v| !v.trim().is_empty()),
        ),
        (
            "voice",
            config
                .speech_gateway
                .voice
                .as_deref()
                .is_some_and(|v| !v.trim().is_empty()),
        ),
        ("api_key", config.speech_gateway.api_key_set()),
    ] {
        add(
            "gateway",
            &format!("speech_gateway.{field}"),
            from_override(present),
        );
    }
    fields!("completion", terminal_completion, max_output_tokens);
    fields!("usage", usage_retention, turn_days, agent_session_days);
    add(
        "personalization",
        "agent_user_instructions.content",
        from_override(!config.agent_user_instructions.content.is_empty()),
    );
    add(
        "search",
        "web_search.api_key",
        from_override(config.web_search.public().has_api_key),
    );

    add(
        "gateway",
        "ai_gateway.native_tool_loading",
        fixed(config.ai_gateway.native_tool_loading),
    );
    add(
        "gateway",
        "ai_gateway_profiles.profiles",
        from_override(!config.ai_gateway_profiles.profiles.is_empty()),
    );
    add(
        "approval",
        "approval_gateway_profiles.profiles",
        from_override(!config.approval_gateway_profiles.profiles.is_empty()),
    );
    for (group, prefix, model, initial) in [
        (
            "gateway",
            "ai_gateway",
            &config.ai_gateway,
            &defaults.ai_gateway,
        ),
        (
            "approval",
            "approval_gateway",
            &config.approval_gateway.gateway,
            &defaults.approval_gateway.gateway,
        ),
    ] {
        for (field, present) in [
            ("wire_protocol", model.wire_protocol.is_some()),
            (
                "model",
                model.model.as_deref().is_some_and(|v| !v.is_empty()),
            ),
            (
                "base_url",
                model.base_url.as_deref().is_some_and(|v| !v.is_empty()),
            ),
        ] {
            add(group, &format!("{prefix}.{field}"), from_override(present));
        }
        for (field, changed) in [
            (
                "reasoning_contract",
                model.reasoning_contract != initial.reasoning_contract,
            ),
            (
                "anthropic_prefix_binding",
                model.anthropic_prefix_binding != initial.anthropic_prefix_binding,
            ),
            (
                "output_limit_field",
                model.output_limit_field != initial.output_limit_field,
            ),
            (
                "runtime_max_output_tokens",
                model.runtime_max_output_tokens != initial.runtime_max_output_tokens,
            ),
        ] {
            add(group, &format!("{prefix}.{field}"), fixed(changed));
        }
        // The approval model has a fixed context budget. The main model can
        // leave the context budget unset.
        add(
            group,
            &format!("{prefix}.max_context_tokens"),
            match initial.max_context_tokens {
                Some(_) => fixed(model.max_context_tokens != initial.max_context_tokens),
                None => from_override(model.max_context_tokens.is_some()),
            },
        );
        add(
            group,
            &format!("{prefix}.api_key"),
            from_override(model.api_key_set()),
        );
        // The profile is a replacement document. Project only known option names
        // so arbitrary JSON keys cannot enter the searchable catalog.
        let mut custom = false;
        for field in [
            "thinking",
            "reasoning_effort",
            "reasoning",
            "enable_thinking",
            "thinking_budget",
            "prompt_cache",
            "output_config",
            "context_management",
        ] {
            let present = model
                .request_options
                .get(field)
                .is_some_and(|v| !v.is_null());
            custom |= present;
            add(
                group,
                &format!("{prefix}.request_options.{field}"),
                from_override(present),
            );
        }
        add(
            group,
            &format!("{prefix}.request_options"),
            from_override(custom),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Settings, StartupMode, build_catalog};
    use desk_signal::config::SECTION_NAMES;
    use desk_utils::settings_catalog::{CatalogQuery, CatalogView};
    use serde_json::json;
    use std::collections::BTreeSet;

    fn customized(settings: &Settings) -> BTreeSet<String> {
        build_catalog(settings)
            .filtered(&CatalogQuery {
                view: Some(CatalogView::Customized),
            })
            .entries
            .into_iter()
            .filter(|entry| entry.scope == "signal")
            .map(|entry| entry.key)
            .collect()
    }

    #[test]
    fn all_oss_business_sections_have_metadata_without_default_overrides() {
        let settings = Settings::default();
        let catalog = build_catalog(&settings);
        let keys = catalog
            .entries
            .iter()
            .filter(|e| e.scope == "signal")
            .map(|e| e.key.as_str())
            .collect::<BTreeSet<_>>();
        for section in SECTION_NAMES {
            let prefix = format!("{section}.");
            assert_eq!(
                keys.iter().any(|key| key.starts_with(&prefix)),
                section != "oss_config_metadata",
                "{section}"
            );
        }
        assert!(!keys.contains("access_code_protection.policy.user_max_attempts"));
        assert!(customized(&settings).is_empty());
    }

    #[test]
    fn ordinary_oss_settings_compare_individual_fields_and_ignore_revisions() {
        let mut s = Settings::default();
        let c = &mut s.global_config;
        c.agent_data_policy.revision += 1;
        c.ai_gateway.connection_revision += 1;
        c.ai_gateway.configuration_revision += 1;
        c.ai_gateway_profiles.revision += 1;
        c.approval_gateway.configuration_revision += 1;
        c.approval_gateway_profiles.revision += 1;
        c.speech_gateway.connection_revision += 1;
        c.speech_gateway.configuration_revision += 1;
        c.automation_policy.revision += 1;
        c.agent_data_settings.explanation_version += 1;
        assert!(customized(&s).is_empty());
        let c = &mut s.global_config;
        c.agent_data_policy.limits.retrieval.episode.query_ttl_ms += 10;
        c.access_code_protection.policy.network_max_attempts += 1;
        c.agent_data_settings.automatic_memory_enabled = false;
        c.ai_gateway.exec_enabled = false;
        c.ai_gateway.model = Some("private-model-name".into());
        c.approval_gateway.gateway.max_context_tokens = Some(65536);
        c.speech_gateway.base_url = Some("   ".into());
        c.speech_gateway.voice = Some("   ".into());
        c.speech_gateway.api_key = Some("synthetic-speech-catalog-secret".into());
        c.automation_policy.auto_trigger_enabled = false;
        c.context_management.summary_max_output_tokens += 1;
        c.goal_budget_policy.limits.model_calls = None;
        c.goal_budget_policy.limits.active_time_ms = Some(3600000);
        c.model_metrics.hourly_days += 1;
        c.schedule_budget_policy.maximum.max_calls_per_run += 1;
        c.subagent_policy.limits.activation_model_calls += 1;
        c.terminal_completion.max_output_tokens += 1;
        c.usage_retention.turn_days += 1;
        let expected = [
            "agent_data_policy.limits.retrieval.episode.query_ttl_ms",
            "access_code_protection.policy.network_max_attempts",
            "agent_data_settings.automatic_memory_enabled",
            "ai_gateway.exec_enabled",
            "ai_gateway.model",
            "approval_gateway.max_context_tokens",
            "speech_gateway.api_key",
            "automation_policy.auto_trigger_enabled",
            "context_management.summary_max_output_tokens",
            "goal_budget_policy.limits.model_calls",
            "goal_budget_policy.limits.active_time_ms",
            "model_metrics.hourly_days",
            "schedule_budget_policy.maximum.max_calls_per_run",
            "subagent_policy.limits.activation_model_calls",
            "terminal_completion.max_output_tokens",
            "usage_retention.turn_days",
        ]
        .map(String::from)
        .into_iter()
        .collect();
        assert_eq!(customized(&s), expected);
        assert!(
            !serde_json::to_string(&build_catalog(&s))
                .unwrap()
                .contains("private-model-name")
        );
        s.args.startup_mode = StartupMode::DeskServer;
        assert!(customized(&s).is_empty());
        s.args.startup_mode = StartupMode::ServiceDaemon;
        s.global_config = Default::default();
        assert!(customized(&s).is_empty());
    }

    #[test]
    fn model_options_and_clearable_oss_values_track_presence_without_exposing_values() {
        let mut settings = Settings::default();
        let config = &mut settings.global_config;
        config.ai_gateway.api_key = Some("never-index-this-key".into());
        config.ai_gateway.native_tool_loading = true;
        config.ai_gateway.request_options = json!({
            "enable_thinking": false,
            "thinking_budget": null,
            "reasoning_effort": "medium",
            "reasoning": {"effort":"high"},
            "never-index-this-name": "never-index-this-value",
        });
        config.approval_gateway.gateway.request_options = json!({
            "thinking_budget": 1000,
            "enable_thinking": true
        });
        config.agent_user_instructions.content = "never-index-this-instruction".into();
        config
            .agent_bundled_skills
            .disabled
            .push("never-index-this-skill".into());
        let expected = [
            "ai_gateway.api_key",
            "ai_gateway.request_options",
            "ai_gateway.request_options.enable_thinking",
            "ai_gateway.request_options.reasoning_effort",
            "ai_gateway.request_options.reasoning",
            "ai_gateway.native_tool_loading",
            "approval_gateway.request_options",
            "approval_gateway.request_options.thinking_budget",
            "approval_gateway.request_options.enable_thinking",
            "agent_user_instructions.content",
            "agent_bundled_skills.disabled",
        ]
        .map(String::from)
        .into_iter()
        .collect::<BTreeSet<_>>();
        let before = serde_json::to_string(&config.ai_gateway).unwrap();
        for mode in [
            StartupMode::Default,
            StartupMode::Signaling,
            StartupMode::ServiceDaemon,
        ] {
            settings.args.startup_mode = mode;
            assert_eq!(customized(&settings), expected);
            let document = serde_json::to_string(&build_catalog(&settings)).unwrap();
            assert!(!document.contains("never-index-this"));
        }
        assert_eq!(
            serde_json::to_string(&settings.global_config.ai_gateway).unwrap(),
            before
        );
        settings.args.startup_mode = StartupMode::DeskServer;
        assert!(customized(&settings).is_empty());

        settings.args.startup_mode = StartupMode::Default;
        let config = &mut settings.global_config;
        config.ai_gateway.api_key = None;
        config.ai_gateway.request_options = json!({"enable_thinking": null});
        config.approval_gateway.gateway.request_options = json!({});
        config.agent_user_instructions.content.clear();
        config.agent_bundled_skills.disabled.clear();
        assert_eq!(
            customized(&settings),
            BTreeSet::from([String::from("ai_gateway.native_tool_loading")])
        );
        settings.global_config.ai_gateway.native_tool_loading = false;
        assert!(customized(&settings).is_empty());
    }

    #[test]
    fn saved_gateway_profiles_expose_read_only_presence_without_secrets() {
        use desk_diagnose_core::model_profile::{OutputLimitField, WireProtocol};
        use desk_signal::gateway_profiles::{SavedApprovalGatewayProfile, SavedMainGatewayProfile};
        use desk_utils::settings_catalog::SettingAccess;

        let mut settings = Settings::default();
        settings
            .global_config
            .ai_gateway_profiles
            .profiles
            .push(SavedMainGatewayProfile {
                id: uuid::Uuid::new_v4().to_string(),
                name: "never-leak-main-name".into(),
                wire_protocol: WireProtocol::OpenAiChatCompletions,
                model: "never-leak-main-model".into(),
                base_url: "https://never-leak-main.example/v1".into(),
                output_limit_field: OutputLimitField::MaxTokens,
                max_context_tokens: 131_072,
                api_key: Some("never-leak-main-profile-key".into()),
                supports_image_input: false,
                reasoning_contract: Default::default(),
                anthropic_prefix_binding: false,
                profile_schema_version: 2,
                request_options: json!({}),
                runtime_max_output_tokens: 4096,
                response_format: Default::default(),
            });
        settings
            .global_config
            .approval_gateway_profiles
            .profiles
            .push(SavedApprovalGatewayProfile {
                id: uuid::Uuid::new_v4().to_string(),
                name: "never-leak-approval-name".into(),
                wire_protocol: WireProtocol::AnthropicMessages,
                model: "never-leak-approval-model".into(),
                base_url: "https://never-leak-approval.example".into(),
                output_limit_field: OutputLimitField::MaxTokens,
                max_context_tokens: 131_072,
                api_key: Some("never-leak-approval-profile-key".into()),
                reasoning_contract: Default::default(),
                anthropic_prefix_binding: false,
                profile_schema_version: 2,
                request_options: json!({}),
                runtime_max_output_tokens: 4096,
            });
        let catalog = build_catalog(&settings);
        for key in [
            "ai_gateway_profiles.profiles",
            "approval_gateway_profiles.profiles",
        ] {
            let entry = catalog
                .entries
                .iter()
                .find(|entry| entry.key == key)
                .unwrap_or_else(|| panic!("missing {key}"));
            assert_eq!(entry.access, SettingAccess::ReadOnly);
            assert_eq!(
                entry.origin,
                Some(desk_utils::settings_catalog::SettingOrigin::Overridden)
            );
        }
        let serialized = serde_json::to_string(&catalog).unwrap();
        assert!(!serialized.contains("never-leak"));
    }
}
