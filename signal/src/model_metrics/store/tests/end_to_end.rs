use desk_diagnose_core::{
    model_observability::{ConfigurationScope, DEFINITION_VERSION, Protocol},
    replay::SourceContextKey,
};

fn adapter(base_url: &str, protocol: WireProtocol) -> AdapterParts {
    fixture_adapter(base_url, protocol, None, false)
}

fn fixture_adapter(
    base_url: &str,
    protocol: WireProtocol,
    live: Option<&str>,
    native: bool,
) -> AdapterParts {
    let model = if live.is_some() {
        "deepseek-flash"
    } else {
        "metrics-model"
    };
    let config = crate::model_provider::ModelProviderConfig {
        wire_protocol: Some(protocol),
        reasoning_contract: if protocol == WireProtocol::OpenAiResponses {
            desk_diagnose_core::model_profile::ReasoningContract::DeepseekResponses
        } else {
            Default::default()
        },
        output_limit_field: if protocol == WireProtocol::OpenAiResponses {
            desk_diagnose_core::model_profile::OutputLimitField::MaxOutputTokens
        } else {
            desk_diagnose_core::model_profile::OutputLimitField::MaxTokens
        },
        model: Some(model.into()),
        base_url: Some(base_url.into()),
        api_key: Some(live.unwrap_or("fixture-secret").into()),
        native_tool_loading: native,
        request_options: if live.is_some() {
            flash_options(protocol)
        } else {
            json!({})
        },
        runtime_max_output_tokens: if live.is_some() { 256 } else { 4096 },
        max_context_bytes: Some(131_072),
        ..Default::default()
    };
    let source = SourceContextKey::derive_for_endpoint(
        protocol,
        &format!(
            "oss-singleton:1:{}:revision:{}",
            config.config_instance, config.connection_revision
        ),
        base_url,
        "oss-model:1",
        model,
    );
    AdapterParts {
        model: Box::new(crate::model_dial::SignalModelSeam::from_config(&config).unwrap()),
        policy: PinnedContextPolicy::window(source, config.profile_revision, 131_072).unwrap(),
        attribution: Attribution {
            provider_id: "local.agent.1".into(),
            model_id: "local.agent.1".into(),
            model_name: model.into(),
            configuration_revision: "1.1".into(),
            contract_revision: DEFINITION_VERSION.to_string(),
            purpose: Purpose::Agent,
            surface: Surface::Agent,
            origin: Origin::User,
            configuration_scope: ConfigurationScope::Local,
            protocol: match protocol {
                WireProtocol::OpenAiChatCompletions => Protocol::OpenAiChatCompletions,
                WireProtocol::AnthropicMessages => Protocol::AnthropicMessages,
                WireProtocol::OpenAiResponses => Protocol::OpenAiResponses,
            },
        },
    }
}

include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../signal-facade/tests/fixtures/model_metrics_end_to_end.rs"
));
include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../signal-facade/tests/fixtures/model_metrics_transport.rs"
));
