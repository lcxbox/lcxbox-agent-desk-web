use super::*;

#[test]
fn normalized_base_url_normalizes_case_default_ports_and_trailing_slashes() {
    let a = NormalizedBaseUrl::parse("HTTPS://API.OpenAI.COM:443/v1///").unwrap();
    let b = NormalizedBaseUrl::parse("https://api.openai.com/v1").unwrap();
    assert_eq!(a, b);
    assert_eq!(a.as_str(), "https://api.openai.com/v1");
    assert_eq!(
        a.endpoint("chat/completions"),
        "https://api.openai.com/v1/chat/completions"
    );

    let c = NormalizedBaseUrl::parse("http://LOCALHOST:80/").unwrap();
    assert_eq!(c.as_str(), "http://localhost");
    assert!(!c.scheme_is_tls());
    assert_eq!(c.endpoint("v1/messages"), "http://localhost/v1/messages");

    let d = NormalizedBaseUrl::parse("http://127.0.0.1:11434/").unwrap();
    assert_eq!(d.as_str(), "http://127.0.0.1:11434");
}

#[test]
fn normalized_base_url_rejects_userinfo_query_fragment_and_bad_schemes() {
    for bad in [
        "",
        "   ",
        "ftp://example.com/v1",
        "https://user:pass@example.com/v1",
        "https://user@example.com/v1",
        "https://@example.com/v1",
        "https://example.com/v1?api_key=leak",
        "https://example.com/v1?",
        "https://example.com/v1#frag",
        "https://example.com/v1#",
        "not-a-url",
        &format!("https://example.com/{}", "a".repeat(MAX_BASE_URL_BYTES)),
    ] {
        assert!(
            NormalizedBaseUrl::parse(bad).is_err(),
            "expected rejection for {bad}"
        );
    }
}

#[test]
fn api_key_input_rejects_unknown_fields_on_empty_struct_variants() {
    assert!(matches!(
        serde_json::from_value::<ApiKeyInput>(serde_json::json!({ "mode": "empty" })).unwrap(),
        ApiKeyInput::Empty {}
    ));
    assert!(matches!(
        serde_json::from_value::<ApiKeyInput>(serde_json::json!({ "mode": "copy_from_active" }))
            .unwrap(),
        ApiKeyInput::CopyFromActive {}
    ));
    for bad in [
        serde_json::json!({ "mode": "empty", "value": "secret" }),
        serde_json::json!({ "mode": "empty", "extra": 1 }),
        serde_json::json!({ "mode": "copy_from_active", "profile_id": "id" }),
        serde_json::json!({ "mode": "copy_from_active", "value": "secret" }),
        serde_json::json!({ "mode": "set", "value": "k", "extra": true }),
        serde_json::json!({ "mode": "copy_from_profile", "profile_id": "id", "extra": true }),
    ] {
        assert!(
            serde_json::from_value::<ApiKeyInput>(bad.clone()).is_err(),
            "expected unknown field rejection for {bad}"
        );
    }
}

#[test]
fn canonical_decimal_parsers_and_serde_enforce_format_and_u64_i64_range() {
    assert_eq!(parse_canonical_i64("1").unwrap(), 1);
    assert_eq!(
        parse_canonical_i64("9007199254740993").unwrap(),
        9_007_199_254_740_993
    );
    assert_eq!(
        parse_canonical_u64(&u64::MAX.to_string()).unwrap(),
        u64::MAX
    );
    for bad in ["", "0", "01", "+1", "-1", " 1", "1 ", "abc"] {
        assert!(parse_canonical_i64(bad).is_err(), "bad i64: {bad}");
        assert!(parse_canonical_u64(bad).is_err(), "bad u64: {bad}");
    }
}

#[test]
fn four_layer_transition_allows_cache_history_toggle_and_tracks_response_format() {
    let mut active = ModelProviderConfig {
        wire_protocol: Some(WireProtocol::AnthropicMessages),
        model: Some("claude-sonnet".into()),
        base_url: Some("https://api.anthropic.com".into()),
        api_key: Some("synthetic-key".into()),
        max_context_tokens: Some(131_072),
        request_options: serde_json::json!({
            "prompt_cache": { "mode": "anthropic_explicit", "cache_history": false }
        }),
        native_tool_loading: true,
        ..Default::default()
    };

    // Toggling only cache_history = true must not trigger reset_history.
    let res = active
        .try_apply_update(crate::model_provider::ModelProviderUpdate {
            request_options: Some(serde_json::json!({
                "prompt_cache": { "mode": "anthropic_explicit", "cache_history": true }
            })),
            ..Default::default()
        })
        .unwrap();
    assert!(!res.connection_changed);
    assert!(!res.history_binding_changed);
    assert!(res.profile_changed);
    assert!(res.configuration_changed);
    assert_eq!(
        active.request_options["prompt_cache"]["cache_history"],
        true
    );
    assert_eq!(active.connection_revision, 1);
    assert_eq!(active.profile_revision, 2);
    assert_eq!(active.configuration_revision, 2);
    assert!(!active.native_tool_loading);

    // Changing response_format advances profile_revision and configuration_revision.
    let res = active
        .try_apply_update(crate::model_provider::ModelProviderUpdate {
            response_format: Some(ResponseFormatMode::JsonSchema),
            ..Default::default()
        })
        .unwrap();
    assert!(!res.connection_changed);
    assert!(res.profile_changed);
    assert!(res.configuration_changed);
    assert_eq!(active.profile_revision, 3);
    assert_eq!(active.configuration_revision, 3);

    // Changing only exec_enabled advances configuration_revision alone.
    let res = active
        .try_apply_update(crate::model_provider::ModelProviderUpdate {
            exec_enabled: Some(false),
            ..Default::default()
        })
        .unwrap();
    assert!(!res.connection_changed);
    assert!(!res.profile_changed);
    assert!(res.configuration_changed);
    assert_eq!(active.connection_revision, 1);
    assert_eq!(active.profile_revision, 3);
    assert_eq!(active.configuration_revision, 4);

    // Changing model resets cache_history back to false.
    let res = active
        .try_apply_update(crate::model_provider::ModelProviderUpdate {
            model: Some("claude-opus".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(!res.connection_changed);
    assert!(res.history_binding_changed);
    assert!(res.profile_changed);
    assert_eq!(
        active.request_options["prompt_cache"]["cache_history"],
        false
    );
}
