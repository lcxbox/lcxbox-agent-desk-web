//! Current document encoding: decimal revisions, explicit disabled limits and JSON options.

use super::{GlobalConfig, Metadata, SECRET_STORE_SECTION, SECTION_NAMES, invalid};
use sea_orm::DbErr;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

fn value<T: Serialize>(source: &T) -> Result<Value, DbErr> {
    serde_json::to_value(source).map_err(|_| invalid("encoding"))
}

fn raw(config: &GlobalConfig) -> Result<Map<String, Value>, DbErr> {
    Ok(Map::from_iter([
        ("device_codes".into(), value(&config.device_codes)?),
        (
            "access_code_protection".into(),
            value(&config.access_code_protection)?,
        ),
        ("ai_gateway".into(), value(&config.ai_gateway)?),
        (
            "ai_gateway_profiles".into(),
            value(&config.ai_gateway_profiles)?,
        ),
        ("approval_gateway".into(), value(&config.approval_gateway)?),
        (
            "approval_gateway_profiles".into(),
            value(&config.approval_gateway_profiles)?,
        ),
        ("approval_trace".into(), value(&config.approval_trace)?),
        ("approval_runtime".into(), value(&config.approval_runtime)?),
        ("speech_gateway".into(), value(&config.speech_gateway)?),
        ("web_search".into(), value(&config.web_search)?),
        (
            "issue_connections".into(),
            value(&config.issue_connections)?,
        ),
        (
            "context_management".into(),
            value(&config.context_management)?,
        ),
        (
            "agent_data_policy".into(),
            value(&config.agent_data_policy)?,
        ),
        (
            "agent_data_settings".into(),
            value(&config.agent_data_settings)?,
        ),
        (
            "agent_user_instructions".into(),
            value(&config.agent_user_instructions)?,
        ),
        (
            "agent_bundled_skills".into(),
            value(&config.agent_bundled_skills)?,
        ),
        (
            "agent_skill_settings".into(),
            value(&config.agent_skill_settings)?,
        ),
        ("subagent_policy".into(), value(&config.subagent_policy)?),
        (
            "automation_policy".into(),
            value(&config.automation_policy)?,
        ),
        (
            "web_research_policy".into(),
            value(&config.web_research_policy)?,
        ),
        (
            "terminal_completion".into(),
            value(&config.terminal_completion)?,
        ),
        (
            "goal_budget_policy".into(),
            value(&config.goal_budget_policy)?,
        ),
        (
            "schedule_budget_policy".into(),
            value(&config.schedule_budget_policy)?,
        ),
        ("usage_retention".into(), value(&config.usage_retention)?),
        ("model_metrics".into(), value(&config.model_metrics)?),
        ("redaction".into(), value(&config.redaction)?),
        (SECRET_STORE_SECTION.into(), value(&config.secret_store)?),
        ("oss_config_metadata".into(), value(&config.metadata)?),
    ]))
}

fn encode_fields(value: &mut Value, path: &str, keep_null: bool) {
    if let Value::Array(items) = value {
        for item in items {
            encode_fields(item, path, keep_null);
        }
        return;
    }
    let Value::Object(map) = value else {
        return;
    };
    if let Some(options) = map.remove("request_options") {
        map.insert(
            "request_options_json".into(),
            Value::String(options.to_string()),
        );
    }
    for (key, child) in map.iter_mut() {
        if key == "revision" || key.ends_with("_revision") {
            if child.is_number() {
                *child = Value::String(child.to_string());
            }
        } else if path.ends_with("goal_budget_policy.limits") && child.is_null() {
            *child = Value::String("disabled".into());
        } else {
            encode_fields(child, &format!("{path}.{key}"), keep_null);
        }
    }
    if !keep_null {
        map.retain(|_, value| !value.is_null());
    }
}

fn decode_fields(value: &mut Value, path: &str) -> Result<(), DbErr> {
    if let Value::Array(items) = value {
        for item in items {
            decode_fields(item, path)?;
        }
        return Ok(());
    }
    let Value::Object(map) = value else {
        return Ok(());
    };
    if map.contains_key("request_options")
        && (map.contains_key("request_options_json")
            || path.starts_with("ai_gateway_profiles")
            || path.starts_with("approval_gateway_profiles"))
    {
        return Err(invalid(&format!("{path}.request_options")));
    }
    if let Some(options) = map.remove("request_options_json") {
        let options: Value = serde_json::from_str(options.as_str().ok_or_else(|| invalid(path))?)
            .map_err(|_| invalid(&format!("{path}.request_options_json")))?;
        if !options.is_object() {
            return Err(invalid(&format!("{path}.request_options_json")));
        }
        map.insert("request_options".into(), options);
    }
    for (key, child) in map.iter_mut() {
        let field = format!("{path}.{key}");
        if (key == "revision" || key.ends_with("_revision"))
            && !matches!(
                path,
                "model_metrics" | "approval_trace" | "approval_runtime"
            )
        {
            let text = child.as_str().ok_or_else(|| invalid(&field))?;
            let number = text.parse::<u64>().map_err(|_| invalid(&field))?;
            if text != number.to_string() {
                return Err(invalid(&field));
            }
            if matches!(path, "ai_gateway_profiles" | "approval_gateway_profiles") && number < 1 {
                return Err(invalid(&field));
            }
            *child = Value::Number(number.into());
        } else if path.ends_with("goal_budget_policy.limits") && child.as_str() == Some("disabled")
        {
            *child = Value::Null;
        } else if key != "request_options" && path != "oss_config_metadata" {
            decode_fields(child, &field)?;
        }
    }
    Ok(())
}

fn merge(defaults: &mut Value, provided: Value, path: &str) -> Result<(), DbErr> {
    if let (Value::Object(expected), Value::Object(provided)) = (&mut *defaults, &provided) {
        for (key, incoming) in provided {
            let field = format!("{path}.{key}");
            if path == "oss_config_metadata.fingerprints" || path == "oss_config_metadata.revisions"
            {
                expected.insert(key.clone(), incoming.clone());
                continue;
            }
            let target = expected.get_mut(key).ok_or_else(|| invalid(&field))?;
            merge(target, incoming.clone(), &field)?;
        }
    } else {
        *defaults = provided;
    }
    Ok(())
}

fn decode<T: DeserializeOwned>(mut encoded: Value, path: &str) -> Result<T, DbErr> {
    decode_fields(&mut encoded, path)?;
    serde_json::from_value(encoded).map_err(|_| invalid(path))
}

impl Serialize for GlobalConfig {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut sections = raw(self).map_err(serde::ser::Error::custom)?;
        for (path, section) in &mut sections {
            if path != "oss_config_metadata" {
                encode_fields(section, path, false);
            }
        }
        sections.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for GlobalConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let provided = Map::<String, Value>::deserialize(deserializer)?;
        let mut defaults = raw(&GlobalConfig::default()).map_err(serde::de::Error::custom)?;
        // Keep null defaults in the merge skeleton, so optional fields remain known.
        for (path, section) in &mut defaults {
            if path == "oss_config_metadata" {
                continue;
            }
            encode_fields(section, path, true);
        }
        for name in SECTION_NAMES.into_iter().chain([SECRET_STORE_SECTION]) {
            if let Some(section) = provided.get(name) {
                merge(
                    defaults.get_mut(name).expect("known section"),
                    section.clone(),
                    name,
                )
                .map_err(serde::de::Error::custom)?;
            }
        }
        let mut take = |name: &str| defaults.remove(name).expect("known section");
        let mut config = Self {
            access_code_protection: decode(
                take("access_code_protection"),
                "access_code_protection",
            )
            .map_err(serde::de::Error::custom)?,
            device_codes: decode(take("device_codes"), "device_codes")
                .map_err(serde::de::Error::custom)?,
            ai_gateway: decode(take("ai_gateway"), "ai_gateway")
                .map_err(serde::de::Error::custom)?,
            ai_gateway_profiles: decode(take("ai_gateway_profiles"), "ai_gateway_profiles")
                .map_err(serde::de::Error::custom)?,
            approval_gateway: decode(take("approval_gateway"), "approval_gateway")
                .map_err(serde::de::Error::custom)?,
            approval_gateway_profiles: decode(
                take("approval_gateway_profiles"),
                "approval_gateway_profiles",
            )
            .map_err(serde::de::Error::custom)?,
            approval_trace: decode(take("approval_trace"), "approval_trace")
                .map_err(serde::de::Error::custom)?,
            approval_runtime: decode(take("approval_runtime"), "approval_runtime")
                .map_err(serde::de::Error::custom)?,
            speech_gateway: decode(take("speech_gateway"), "speech_gateway")
                .map_err(serde::de::Error::custom)?,
            web_search: decode(take("web_search"), "web_search")
                .map_err(serde::de::Error::custom)?,
            issue_connections: decode(take("issue_connections"), "issue_connections")
                .map_err(serde::de::Error::custom)?,
            agent_data_policy: decode(take("agent_data_policy"), "agent_data_policy")
                .map_err(serde::de::Error::custom)?,
            agent_data_settings: decode(take("agent_data_settings"), "agent_data_settings")
                .map_err(serde::de::Error::custom)?,
            agent_user_instructions: decode(
                take("agent_user_instructions"),
                "agent_user_instructions",
            )
            .map_err(serde::de::Error::custom)?,
            agent_bundled_skills: decode(take("agent_bundled_skills"), "agent_bundled_skills")
                .map_err(serde::de::Error::custom)?,
            agent_skill_settings: decode(take("agent_skill_settings"), "agent_skill_settings")
                .map_err(serde::de::Error::custom)?,
            context_management: decode(take("context_management"), "context_management")
                .map_err(serde::de::Error::custom)?,
            terminal_completion: decode(take("terminal_completion"), "terminal_completion")
                .map_err(serde::de::Error::custom)?,
            subagent_policy: decode(take("subagent_policy"), "subagent_policy")
                .map_err(serde::de::Error::custom)?,
            automation_policy: decode(take("automation_policy"), "automation_policy")
                .map_err(serde::de::Error::custom)?,
            web_research_policy: decode(take("web_research_policy"), "web_research_policy")
                .map_err(serde::de::Error::custom)?,
            goal_budget_policy: decode(take("goal_budget_policy"), "goal_budget_policy")
                .map_err(serde::de::Error::custom)?,
            schedule_budget_policy: decode(
                take("schedule_budget_policy"),
                "schedule_budget_policy",
            )
            .map_err(serde::de::Error::custom)?,
            usage_retention: decode(take("usage_retention"), "usage_retention")
                .map_err(serde::de::Error::custom)?,
            model_metrics: decode(take("model_metrics"), "model_metrics")
                .map_err(serde::de::Error::custom)?,
            redaction: decode(take("redaction"), "redaction").map_err(serde::de::Error::custom)?,
            redaction_compiled: desk_diagnose_core::redaction::CustomRules::none(),
            secret_store: decode(take(SECRET_STORE_SECTION), SECRET_STORE_SECTION)
                .map_err(serde::de::Error::custom)?,
            metadata: serde_json::from_value::<Metadata>(take("oss_config_metadata"))
                .map_err(|_| serde::de::Error::custom("invalid OSS configuration metadata"))?,
        };
        config.validate().map_err(serde::de::Error::custom)?;
        // The rules are compiled here once; other sections never validate them.
        config.redaction_compiled = std::sync::Arc::new(
            config
                .redaction
                .compile()
                .map_err(|_| serde::de::Error::custom(invalid("redaction")))?,
        );
        Ok(config)
    }
}

pub(super) fn validate_gateway(
    config: &crate::model_provider::ModelProviderConfig,
    completion_max_output_tokens: Option<u32>,
    is_approval: bool,
) -> Result<(), DbErr> {
    crate::gateway_profiles::validate_active_gateway(
        config,
        completion_max_output_tokens,
        is_approval,
    )?;
    Ok(())
}

pub(super) fn business_values(config: &GlobalConfig) -> Result<BTreeMap<String, Value>, DbErr> {
    let mut values = BTreeMap::new();
    for (name, gateway) in [
        ("ai_gateway", &config.ai_gateway),
        ("approval_gateway", &config.approval_gateway.gateway),
    ] {
        let raw = value(gateway)?;
        let select = |fields: &[&str]| {
            Value::Object(
                fields
                    .iter()
                    .map(|key| ((*key).into(), raw[*key].clone()))
                    .collect(),
            )
        };
        values.insert(
            format!("{name}.connection"),
            select(&["wire_protocol", "base_url", "api_key"]),
        );
        values.insert(
            format!("{name}.profile"),
            select(&[
                "model",
                "supports_image_input",
                "profile_schema_version",
                "reasoning_contract",
                "anthropic_prefix_binding",
                "request_options",
                "output_limit_field",
                "runtime_max_output_tokens",
                "max_context_tokens",
                "response_format",
            ]),
        );
    }
    values.insert(
        "ai_gateway.configuration".into(),
        serde_json::json!({
            "connection": values["ai_gateway.connection"],
            "profile": values["ai_gateway.profile"],
            "native_tool_loading": config.ai_gateway.native_tool_loading,
            "exec_enabled": config.ai_gateway.exec_enabled,
            "max_same_tool_calls_per_turn": config.ai_gateway.max_same_tool_calls_per_turn,
            "max_steps_per_turn": config.ai_gateway.max_steps_per_turn,
            "exec_approval_timeout_secs": config.ai_gateway.exec_approval_timeout_secs,
            "application_scope_default_uses": config.ai_gateway.application_scope_default_uses,
        }),
    );
    values.insert(
        "approval_gateway.configuration".into(),
        serde_json::json!({
            "enabled": config.approval_gateway.enabled,
            "connection": values["approval_gateway.connection"],
            "profile": values["approval_gateway.profile"],
        }),
    );
    let speech_raw = value(&config.speech_gateway)?;
    values.insert(
        "speech_gateway.connection".into(),
        serde_json::json!({
            "speech_wire_protocol": speech_raw["speech_wire_protocol"],
            "base_url": speech_raw["base_url"],
            "api_key": speech_raw["api_key"],
        }),
    );
    values.insert(
        "speech_gateway.configuration".into(),
        serde_json::json!({
            "enabled": config.speech_gateway.enabled,
            "asr_enabled": config.speech_gateway.asr_enabled,
            "tts_enabled": config.speech_gateway.tts_enabled,
            "connection": values["speech_gateway.connection"],
            "voice": config.speech_gateway.voice,
            "request_timeout_ms": config.speech_gateway.request_timeout_ms,
        }),
    );
    for (name, mut section) in raw(config)? {
        if matches!(
            name.as_str(),
            "ai_gateway"
                | "approval_gateway"
                | "speech_gateway"
                | "oss_config_metadata"
                | "usage_retention"
                | SECRET_STORE_SECTION
        ) {
            continue;
        }
        section
            .as_object_mut()
            .ok_or_else(|| invalid(&name))?
            .remove("revision");
        values.insert(name, section);
    }
    Ok(values)
}

pub(super) fn revision(config: &GlobalConfig, key: &str) -> String {
    match key {
        "ai_gateway.connection" => config.ai_gateway.connection_revision.to_string(),
        "ai_gateway.profile" => config.ai_gateway.profile_revision.to_string(),
        "ai_gateway.configuration" => config.ai_gateway.configuration_revision.to_string(),
        "ai_gateway_profiles" => config.ai_gateway_profiles.revision.to_string(),
        "approval_gateway.connection" => config
            .approval_gateway
            .gateway
            .connection_revision
            .to_string(),
        "approval_gateway.profile" => config.approval_gateway.gateway.profile_revision.to_string(),
        "approval_gateway.configuration" => {
            config.approval_gateway.configuration_revision.to_string()
        }
        "approval_gateway_profiles" => config.approval_gateway_profiles.revision.to_string(),
        "speech_gateway.connection" => config.speech_gateway.connection_revision.to_string(),
        "speech_gateway.configuration" => config.speech_gateway.configuration_revision.to_string(),
        "web_search" => config.web_search.revision.to_string(),
        "issue_connections" => config.issue_connections.revision.to_string(),
        "context_management" => config.context_management.revision.to_string(),
        "agent_data_policy" => config.agent_data_policy.revision.to_string(),
        "agent_data_settings" => config.agent_data_settings.revision.to_string(),
        "agent_user_instructions" => config.agent_user_instructions.revision.to_string(),
        "agent_bundled_skills" => config.agent_bundled_skills.revision.to_string(),
        "agent_skill_settings" => config.agent_skill_settings.revision.to_string(),
        "device_codes" => config.device_codes.revision.to_string(),
        "access_code_protection" => config.access_code_protection.revision.to_string(),
        "terminal_completion" => config.terminal_completion.revision.to_string(),
        "subagent_policy" => config.subagent_policy.revision.to_string(),
        "automation_policy" => config.automation_policy.revision.to_string(),
        "web_research_policy" => config.web_research_policy.revision.to_string(),
        "goal_budget_policy" => config.goal_budget_policy.revision.to_string(),
        "schedule_budget_policy" => config.schedule_budget_policy.revision.to_string(),
        "model_metrics" => config.model_metrics.revision.clone(),
        "approval_trace" => config.approval_trace.revision.clone(),
        "approval_runtime" => config.approval_runtime.revision.clone(),
        "redaction" => config.redaction.revision.to_string(),
        _ => unreachable!("known versioned section"),
    }
}

pub(super) fn advance_revision(
    config: &mut GlobalConfig,
    key: &str,
    previous: &str,
) -> Result<(), DbErr> {
    if key.starts_with("ai_gateway.")
        || key.starts_with("approval_gateway.")
        || key.starts_with("speech_gateway.")
    {
        let prev =
            crate::gateway_profiles::parse_canonical_i64(previous).map_err(|_| invalid(key))?;
        let next = prev.checked_add(1).ok_or_else(|| invalid(key))?;
        match key {
            "ai_gateway.connection" => config.ai_gateway.connection_revision = next,
            "ai_gateway.profile" => config.ai_gateway.profile_revision = next,
            "ai_gateway.configuration" => config.ai_gateway.configuration_revision = next,
            "approval_gateway.connection" => {
                config.approval_gateway.gateway.connection_revision = next
            }
            "approval_gateway.profile" => config.approval_gateway.gateway.profile_revision = next,
            "approval_gateway.configuration" => {
                config.approval_gateway.configuration_revision = next
            }
            "speech_gateway.connection" => config.speech_gateway.connection_revision = next,
            "speech_gateway.configuration" => config.speech_gateway.configuration_revision = next,
            _ => unreachable!("known gateway revision"),
        }
    } else if matches!(key, "ai_gateway_profiles" | "approval_gateway_profiles") {
        let prev =
            crate::gateway_profiles::parse_canonical_u64(previous).map_err(|_| invalid(key))?;
        let next = prev.checked_add(1).ok_or_else(|| invalid(key))?;
        match key {
            "ai_gateway_profiles" => config.ai_gateway_profiles.revision = next,
            "approval_gateway_profiles" => config.approval_gateway_profiles.revision = next,
            _ => unreachable!("known gateway profiles revision"),
        }
    } else if key == "approval_runtime" {
        config.approval_runtime.revision = previous
            .parse::<u64>()
            .map_err(|_| invalid(key))?
            .checked_add(1)
            .ok_or_else(|| invalid(key))?
            .to_string();
    } else if key == "approval_trace" {
        config.approval_trace.revision = previous
            .parse::<u64>()
            .map_err(|_| invalid(key))?
            .checked_add(1)
            .ok_or_else(|| invalid(key))?
            .to_string();
    } else if key == "model_metrics" {
        config.model_metrics.revision = previous
            .parse::<i64>()
            .map_err(|_| invalid(key))?
            .checked_add(1)
            .ok_or_else(|| invalid(key))?
            .to_string();
    } else {
        let next = previous
            .parse::<u64>()
            .map_err(|_| invalid(key))?
            .checked_add(1)
            .ok_or_else(|| invalid(key))?;
        match key {
            "web_search" => config.web_search.revision = next,
            "issue_connections" => config.issue_connections.revision = next,
            "context_management" => config.context_management.revision = next,
            "agent_data_policy" => config.agent_data_policy.revision = next,
            "agent_data_settings" => config.agent_data_settings.revision = next,
            "agent_user_instructions" => config.agent_user_instructions.revision = next,
            "agent_bundled_skills" => config.agent_bundled_skills.revision = next,
            "agent_skill_settings" => config.agent_skill_settings.revision = next,
            "device_codes" => config.device_codes.revision = next,
            "access_code_protection" => config.access_code_protection.revision = next,
            "terminal_completion" => config.terminal_completion.revision = next,
            "subagent_policy" => config.subagent_policy.revision = next,
            "automation_policy" => config.automation_policy.revision = next,
            "web_research_policy" => config.web_research_policy.revision = next,
            "goal_budget_policy" => config.goal_budget_policy.revision = next,
            "schedule_budget_policy" => config.schedule_budget_policy.revision = next,
            "redaction" => config.redaction.revision = next,
            _ => unreachable!("known policy revision"),
        }
    }
    Ok(())
}
