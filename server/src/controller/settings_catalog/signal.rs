//! Build metadata directly from the OSS file snapshot. Never query providers,
//! load user data, or expose object names, connection details or secret values.
use desk_signal::config::GlobalConfig;
use desk_utils::settings_catalog::{POLICY_FIELDS, SettingOrigin};

pub(super) fn append(config: &GlobalConfig, mut add: impl FnMut(&str, &str, SettingOrigin)) {
    use SettingOrigin::Required;
    let from_override = SettingOrigin::from_override;

    for &(group, keys) in POLICY_FIELDS {
        for &key in keys {
            // Empty collections remove these customizations. A mandatory budget
            // switch, including a null (disabled) goal limit, has no inheritance.
            let origin = match key {
                "agent_bundled_skills.disabled" => {
                    from_override(!config.agent_bundled_skills.disabled.is_empty())
                }
                "issue_connections.connections" => {
                    from_override(!config.issue_connections.connections.is_empty())
                }
                "redaction.rules" => from_override(!config.redaction.rules.is_empty()),
                _ => Required,
            };
            add(group, key, origin);
        }
    }
    for (group, keys) in [
        (
            "personalization",
            &[
                "agent_data_settings.automatic_memory_enabled",
                "agent_data_settings.model_history_search_enabled",
            ][..],
        ),
        (
            "controller",
            &[
                "preferences.adaptiveBitrateEnabled",
                "preferences.adaptiveQualityEnabled",
            ],
        ),
        ("signal-token", &["system.local_signaling_token"]),
        (
            "device-codes",
            &[
                "device_codes.length",
                "access_code_protection.policy.request_window_sec",
                "access_code_protection.policy.network_max_attempts",
                "access_code_protection.policy.backoff_enabled",
                "access_code_protection.policy.failure_window_sec",
                "access_code_protection.policy.max_failures",
                "access_code_protection.policy.lock_base_sec",
                "access_code_protection.policy.lock_max_sec",
            ],
        ),
        (
            "gateway",
            &[
                "ai_gateway.supports_image_input",
                "ai_gateway.response_format",
                "ai_gateway.exec_enabled",
                "ai_gateway.max_same_tool_calls_per_turn",
                "ai_gateway.max_steps_per_turn",
                "ai_gateway.exec_approval_timeout_secs",
                "ai_gateway.application_scope_default_uses",
            ],
        ),
        (
            "approval",
            &[
                "approval_gateway.enabled",
                "approval_trace.enabled",
                "approval_trace.retention_days",
                "approval_trace.max_trace_bytes",
                "approval_trace.storage_budget_bytes",
                "approval_runtime.format_retry_count",
            ],
        ),
        ("completion", &["terminal_completion.max_output_tokens"]),
        (
            "usage",
            &[
                "usage_retention.turn_days",
                "usage_retention.agent_session_days",
            ],
        ),
    ] {
        for key in keys {
            add(group, key, Required);
        }
    }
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

    for (group, prefix, model) in [
        ("gateway", "ai_gateway", &config.ai_gateway),
        (
            "approval",
            "approval_gateway",
            &config.approval_gateway.gateway,
        ),
    ] {
        // Connection/profile fields are required once configured. In particular
        // the approval model always starts with an explicit context budget.
        for field in [
            "wire_protocol",
            "model",
            "base_url",
            "reasoning_contract",
            "anthropic_prefix_binding",
            "output_limit_field",
            "runtime_max_output_tokens",
            "max_context_bytes",
        ] {
            add(group, &format!("{prefix}.{field}"), Required);
        }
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
    fn model_options_and_clearable_oss_values_track_presence_without_exposing_values() {
        let mut settings = Settings::default();
        let config = &mut settings.global_config;
        config.ai_gateway.api_key = Some("never-index-this-key".into());
        config.ai_gateway.request_options = json!({
            "enable_thinking": false,
            "thinking_budget": null,
            "reasoning_effort": "medium",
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
        assert!(customized(&settings).is_empty());
    }
}
