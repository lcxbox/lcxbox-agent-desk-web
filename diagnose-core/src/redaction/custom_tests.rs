use std::sync::Arc;

use serde_json::{Value, json};

use super::*;
use custom::{MAX_PATTERN_CHARS, MAX_RULES};

fn pattern(kind: &str, source: &str) -> CustomRule {
    CustomRule {
        kind: kind.into(),
        matcher: CustomMatcher::Pattern(source.into()),
    }
}

fn field(kind: &str, name: &str) -> CustomRule {
    CustomRule {
        kind: kind.into(),
        matcher: CustomMatcher::Field(name.into()),
    }
}

fn rules(list: &[CustomRule]) -> CustomRules {
    CustomRules::compile(1, list).unwrap()
}

fn acme() -> CustomRules {
    rules(&[
        pattern("acme_token", "acme_[A-Za-z0-9]{32}"),
        field("acme_key", "x-acme-key"),
    ])
}

fn model(text: &str, custom: &CustomRules) -> String {
    redact_model_text(text, custom).into_owned()
}

fn acme_token() -> String {
    format!("acme_{}", "Ab12".repeat(8))
}

fn reject(list: &[CustomRule]) -> RuleError {
    CustomRules::compile(1, list).unwrap_err()
}

#[test]
fn compile_accepts_valid_rules_and_reports_the_failing_rule() {
    let set = acme();
    assert_eq!(set.revision(), 1);
    assert!(!set.is_empty());
    assert!(CustomRules::compile(2, &[]).unwrap().is_empty());

    let many = vec![field("k", "f"); MAX_RULES + 1];
    assert_eq!(
        reject(&many),
        RuleError {
            index: None,
            reason: RuleErrorReason::TooManyRules
        }
    );
    let at = |index, reason| RuleError {
        index: Some(index),
        reason,
    };
    let ok = pattern("ok", "acme_[a-z]{16}");
    for (rule, reason) in [
        (
            pattern("p", &"a".repeat(MAX_PATTERN_CHARS + 1)),
            RuleErrorReason::PatternTooLong,
        ),
        (pattern("p", "acme_("), RuleErrorReason::InvalidPattern),
        (
            pattern("p", r"\w{1000}\w{1000}"),
            RuleErrorReason::PatternTooLarge,
        ),
        (pattern("p", r"\b"), RuleErrorReason::PatternTooShort),
        (pattern("p", "."), RuleErrorReason::PatternTooShort),
        (pattern("p", "a?"), RuleErrorReason::PatternTooShort),
        (pattern("p", "[a-z]{12}"), RuleErrorReason::PatternTooShort),
        (pattern("Bad", "[a-z]{16}"), RuleErrorReason::InvalidKind),
        (pattern("", "[a-z]{16}"), RuleErrorReason::InvalidKind),
        (
            pattern(&"k".repeat(33), "[a-z]{16}"),
            RuleErrorReason::InvalidKind,
        ),
        (
            pattern(&format!("ghp_{}", "a".repeat(20)), "[a-z]{16}"),
            RuleErrorReason::KindMatchesBuiltin,
        ),
        (field("k", "bad name"), RuleErrorReason::InvalidField),
        (field("k", "---"), RuleErrorReason::InvalidField),
        (field("k", &"a".repeat(129)), RuleErrorReason::InvalidField),
        (field("k", "Redacted"), RuleErrorReason::ReservedField),
        (field("k", "se-cret"), RuleErrorReason::ReservedField),
    ] {
        assert_eq!(
            reject(&[ok.clone(), rule.clone()]),
            at(1, reason),
            "{rule:?}"
        );
    }
    assert_eq!(
        reject(&[field("a", "x-acme-key"), field("b", "X_Acme_Key")]),
        at(1, RuleErrorReason::DuplicateField)
    );
}

#[test]
fn format_rules_replace_plain_text_json_values_member_names_and_nested_json() {
    let set = acme();
    let token = acme_token();
    assert_eq!(
        model(&format!("use {token} now"), &set),
        "use <redacted:acme_token> now"
    );
    let value = json!({"note": format!("key {token}"), "keep": "x"}).to_string();
    let parsed: Value = serde_json::from_str(&model(&value, &set)).unwrap();
    assert_eq!(
        parsed,
        json!({"note":"key <redacted:acme_token>","keep":"x"})
    );
    let member = json!({ token.clone(): "v" }).to_string();
    assert_eq!(model(&member, &set), r#"{"<redacted:acme_token>":"v"}"#);
    let nested = json!({"outer": json!({"inner": token}).to_string()}).to_string();
    let redacted = model(&nested, &set);
    assert!(!redacted.contains(&token));
    let outer: Value = serde_json::from_str(&redacted).unwrap();
    let inner: Value = serde_json::from_str(outer["outer"].as_str().unwrap()).unwrap();
    assert_eq!(inner["inner"], "<redacted:acme_token>");
    // Escapes inside the decoded value grow the encoded text; it stays valid.
    let escaped = rules(&[pattern("quoted", r#"[A"]{16,}"#)]);
    let text = json!({"v": format!("{}\"", "A".repeat(16))}).to_string();
    let wrapped = json!({"w": json!({"x": text}).to_string()}).to_string();
    let out = model(&wrapped, &escaped);
    assert!(out.contains("<redacted:quoted>"));
    serde_json::from_str::<Value>(&out).unwrap();
}

#[test]
fn field_rules_match_every_spelling_and_long_enough_scalars() {
    let set = acme();
    for name in ["x-acme-key", "X_Acme_Key", "xAcmeKey"] {
        for text in [
            format!("{name}=12345678"),
            format!("{name}: 12345678"),
            json!({ name: "12345678" }).to_string(),
            json!({ name: 12345678 }).to_string(),
        ] {
            let out = model(&text, &set);
            assert!(!out.contains("12345678"), "{out}");
            assert!(out.contains("<redacted:acme_key>"), "{out}");
        }
    }
    // Short values, booleans, empty strings and null are sent as they are.
    for value in [
        json!("1234567"),
        json!(1234567),
        json!(true),
        json!(""),
        json!(null),
    ] {
        let text = json!({ "x-acme-key": value }).to_string();
        assert_eq!(model(&text, &set), text);
    }
    assert_eq!(model("x-acme-key=1234567", &set), "x-acme-key=1234567");
    // Objects recurse; suffixes are not fields.
    let text = json!({"x-acme-key": {"note": "x-acme-key=abcdefgh"}, "my-x-acme-key": "abcdefgh"})
        .to_string();
    let parsed: Value = serde_json::from_str(&model(&text, &set)).unwrap();
    assert_eq!(
        parsed,
        json!({"x-acme-key": {"note": "x-acme-key=<redacted:acme_key>"}, "my-x-acme-key": "abcdefgh"})
    );
    // A cursor field still returns the short server alias the model echoes.
    let cursor = rules(&[field("cursor", "cursor")]);
    let page = json!({"cursor": "c1", "has_more": true}).to_string();
    assert_eq!(model(&page, &cursor), page);
}

#[test]
fn a_value_around_a_placeholder_is_replaced_as_a_whole() {
    let set = acme();
    let github = format!("ghp_{}", "Zx98".repeat(9));
    let token = acme_token();
    for (text, kind) in [
        (format!("password=pre-{github}-tail end"), "password"),
        (format!("x-acme-key=pre-{github}-tail end"), "acme_key"),
        (format!("x-acme-key=a{github}b{token}c end"), "acme_key"),
    ] {
        assert_eq!(
            model(&text, &set),
            format!("{}=<redacted:{kind}> end", text.split('=').next().unwrap())
        );
    }
    // The built-in rules alone also hide the prefix and the tail.
    assert_eq!(
        model(&format!("password=pre-{github}-tail"), &custom::EMPTY),
        "password=<redacted:password>"
    );
    assert_eq!(
        RegexRedactor::new()
            .redact(&format!("api_key={github}-x"))
            .unwrap()
            .text,
        "api_key=<redacted:api_key>"
    );
    // A value that is exactly a placeholder is kept.
    assert_eq!(
        model("password=<redacted:password>", &set),
        "password=<redacted:password>"
    );
    // Custom formats never narrow a built-in field value.
    assert_eq!(
        model(&format!("password={token}tail"), &set),
        "password=<redacted:password>"
    );
}

#[test]
fn existing_placeholders_are_never_rewritten() {
    let set = rules(&[
        pattern("broad", "<redacted:[a-z_]{8,}>"),
        pattern("partial", "redacted:api_key>"),
    ]);
    let text = "a <redacted:api_key> b <redacted:private_key> c";
    assert!(matches!(redact_model_text(text, &set), Cow::Borrowed(_)));
    // Custom placeholders pass the built-in rules unchanged.
    let once = model(&format!("{} x-acme-key=abcdefghij", acme_token()), &acme());
    assert!(matches!(
        redact_model_text(&once, &custom::EMPTY),
        Cow::Borrowed(_)
    ));
    assert!(matches!(
        redact_model_text(&once, &acme()),
        Cow::Borrowed(_)
    ));
}

#[test]
fn overlapping_rules_take_the_earliest_start_then_the_earlier_rule() {
    let set = rules(&[
        pattern("first", "[a-z]{16}"),
        pattern("second", "[a-z]{20}"),
        pattern("third", "[0-9a-z]{16}"),
    ]);
    assert_eq!(model(&"a".repeat(20), &set), "<redacted:first>aaaa");
    assert_eq!(
        model(&format!("0{}", "a".repeat(20)), &set),
        "<redacted:third>aaaaa"
    );
    // Rules match between placeholders, never across one.
    assert_eq!(
        model(
            &format!("{}<redacted:x>{}", "a".repeat(10), "a".repeat(10)),
            &set
        ),
        format!("{}<redacted:x>{}", "a".repeat(10), "a".repeat(10))
    );
}

#[test]
fn many_overlapping_rules_over_large_text_finish() {
    let list = (0..MAX_RULES)
        .map(|index| pattern(&format!("r{index}"), &format!("[a-z<>:]{{{}}}", 16 + index)))
        .collect::<Vec<_>>();
    let set = rules(&list);
    let chunk = format!("{}<redacted:api_key> ", "q".repeat(40));
    let text = chunk.repeat(400_000 / chunk.len());
    let started = std::time::Instant::now();
    let out = model(&text, &set);
    assert!(started.elapsed() < std::time::Duration::from_secs(30));
    assert_eq!(
        out.matches("<redacted:api_key>").count(),
        text.matches("<redacted:api_key>").count()
    );
    assert!(out.contains("<redacted:r0>"));
    assert!(!out.contains(&"q".repeat(16)));
}

#[test]
fn installation_only_moves_forward() {
    let slot = custom::CustomRulesSlot::new();
    assert_eq!(slot.revision(), None);
    assert!(slot.current().is_empty());
    assert!(slot.install(Arc::new(CustomRules::compile(5, &[]).unwrap())));
    assert!(!slot.install(Arc::new(
        CustomRules::compile(4, &[field("k", "kk")]).unwrap()
    )));
    assert!(!slot.install(Arc::new(
        CustomRules::compile(5, &[field("k", "kk")]).unwrap()
    )));
    assert_eq!(slot.revision(), Some(5));
    assert!(slot.current().is_empty());
    assert!(slot.install(Arc::new(
        CustomRules::compile(6, &[field("k", "kk")]).unwrap()
    )));
    assert!(!slot.current().is_empty());
    assert!(slot.install(Arc::new(CustomRules::compile(7, &[]).unwrap())));
    assert_eq!(slot.revision(), Some(7));
    assert!(slot.current().is_empty());
}

#[test]
fn the_full_group_and_the_installed_default_ignore_request_rules() {
    let token = acme_token();
    let text = format!("x-acme-key=abcdefghij {token}");
    assert_eq!(RegexRedactor::new().redact(&text).unwrap().text, text);
    assert_eq!(model(&text, &custom::EMPTY), text);
}

#[test]
fn a_request_projects_with_its_own_snapshot() {
    use crate::chat::{ChatMessage, ChatRole, ToolSpec};
    let token = acme_token();
    let mut request = crate::seam::ModelRequest::text_only(
        vec![
            ChatMessage::text("u1", ChatRole::User, format!("use {token}")),
            ChatMessage::text("a1", ChatRole::Assistant, format!("saw {token}")),
        ],
        crate::prompt::ResponseFormatSpec::None,
    );
    request.tools.push(ToolSpec {
        name: "t".into(),
        description: format!("tool {token}"),
        parameters_schema: json!({"type":"object","description": format!("schema {token}")}),
    });
    let builtin = crate::ui_model_ids::project_request(&request);
    assert!(builtin.messages[0].text.contains(&token));
    request.custom_redaction = Arc::new(acme());
    let projected = crate::ui_model_ids::project_request(&request);
    assert_eq!(projected.messages[0].text, "use <redacted:acme_token>");
    // Assistant replay stays verbatim.
    assert!(projected.messages[1].text.contains(&token));
    assert!(
        projected.tools[0]
            .description
            .starts_with("tool <redacted:acme_token>")
    );
    assert_eq!(
        projected.tools[0].parameters_schema["description"],
        "schema <redacted:acme_token>"
    );
    // A clone keeps the same snapshot.
    assert!(Arc::ptr_eq(
        &projected.custom_redaction,
        &request.custom_redaction
    ));
}

#[test]
fn a_request_puts_its_known_secrets_back_before_the_rules() {
    use crate::chat::{ChatMessage, ChatRole};
    use crate::redaction::KnownSecrets;
    let reference = "abcdefghijklmnop";
    let value = "owner-entered-pa\"ss";
    let candidate = format!(
        "review <candidate_json>{}</candidate_json> {value}",
        serde_json::json!({"command": format!("curl -u u:{value} x")})
    );
    let mut request = crate::seam::ModelRequest::text_only(
        vec![
            ChatMessage::text(
                "u1",
                ChatRole::User,
                format!("use {value} and password=abc"),
            ),
            ChatMessage::text("a1", ChatRole::Assistant, format!("saw {value}")),
            ChatMessage::text(
                "t1",
                ChatRole::Tool,
                format!(r#"{{"out":{}}}"#, serde_json::json!(value)),
            ),
            ChatMessage::text("r1", ChatRole::User, candidate),
        ],
        crate::prompt::ResponseFormatSpec::None,
    );
    let unprotected = crate::ui_model_ids::project_request(&request);
    assert!(unprotected.messages[0].text.contains(value));
    request.known_secrets = Arc::new(KnownSecrets::new([(
        reference.to_owned(),
        value.to_owned(),
    )]));
    let placeholder = format!("<secret:{reference}>");
    for use_case in [
        crate::model_profile::ModelUseCase::Agent,
        crate::model_profile::ModelUseCase::Approval,
    ] {
        request.use_case = use_case;
        let projected = crate::ui_model_ids::project_request(&request);
        assert_eq!(
            projected.messages[0].text,
            format!("use {placeholder} and password=<redacted:password>")
        );
        // Assistant replay stays verbatim.
        assert!(projected.messages[1].text.contains(value));
        // The JSON-escaped form is found too.
        assert_eq!(
            projected.messages[2].text,
            format!(r#"{{"out":"{placeholder}"}}"#)
        );
        assert!(!projected.messages[3].text.contains("pa\\\"ss"));
        assert!(!projected.messages[3].text.contains(value));
        assert_eq!(projected.messages[3].text.matches(&placeholder).count(), 2);
        assert!(Arc::ptr_eq(
            &projected.known_secrets,
            &request.known_secrets
        ));
    }
}
