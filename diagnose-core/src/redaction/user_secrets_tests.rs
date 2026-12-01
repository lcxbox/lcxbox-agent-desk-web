use std::sync::Arc;

use super::custom::{CustomMatcher, CustomRule, CustomRules};
use super::user_secrets::*;
use super::{KnownSecrets, redact_model_egress, redact_model_text};

const REF_A: &str = "abcdefghijklmnop";
const REF_B: &str = "qrstuvwxyz234567";

fn refs(count: usize) -> Vec<String> {
    (0..count)
        .map(|index| format!("{}{}", "a".repeat(15), char::from(b'a' + index as u8)))
        .collect()
}

fn convert(parts: &[&str], inputs: &[&str]) -> Result<(UserSecrets, Vec<String>), ExtractError> {
    let inputs: Vec<String> = inputs.iter().map(|value| (*value).to_owned()).collect();
    let secrets = extract_user_secrets(parts, &inputs, &CustomRules::none())?;
    let rendered = secrets.render(&refs(secrets.slots.len())).unwrap();
    Ok((secrets, rendered))
}

fn acme() -> CustomRules {
    CustomRules::compile(
        1,
        &[
            CustomRule {
                kind: "acme_token".into(),
                matcher: CustomMatcher::Pattern("acme_[0-9a-f]{32}".into()),
            },
            CustomRule {
                kind: "acme_key".into(),
                matcher: CustomMatcher::Field("X_Acme_Key".into()),
            },
        ],
    )
    .unwrap()
}

#[test]
fn the_placeholder_grammar_accepts_only_sixteen_base32_characters() {
    assert!(is_secret_ref(REF_A));
    assert!(is_secret_ref(REF_B));
    assert!(!is_secret_ref("abcdefghijklmno"));
    assert!(!is_secret_ref("abcdefghijklmnopq"));
    assert!(!is_secret_ref("abcdefghijklmno1"));
    assert!(!is_secret_ref("Abcdefghijklmnop"));
    let text = format!("a <secret:{REF_A}> b <secret:in1> <secret:{REF_B}>");
    assert_eq!(secret_refs(&text), [REF_A, REF_B]);
}

#[test]
fn rules_never_rewrite_a_secret_placeholder() {
    let placeholder = secret_placeholder(REF_A);
    for text in [
        placeholder.clone(),
        format!("password={placeholder}"),
        format!("api_key: \"{placeholder}\""),
        format!("Authorization: Bearer {placeholder}"),
        format!("export DB_PASSWORD={placeholder}"),
        format!(r#"{{"password":"{placeholder}","token":"{placeholder}"}}"#),
        format!("secret:{placeholder}"),
    ] {
        assert_eq!(redact_model_text(&text, &CustomRules::none()), text);
        assert_eq!(redact_model_text(&text, &acme()), text);
    }
    // The prefix word of the placeholder is not a `secret:` assignment, even
    // where text only names the syntax.
    for text in [
        format!("use {placeholder} now"),
        "A <secret:REF> placeholder and <secret:in1>".to_owned(),
    ] {
        assert_eq!(redact_model_text(&text, &CustomRules::none()), text);
    }
    // Server prompts that explain the placeholders reach the model intact.
    for prompt in [
        crate::approval_review::APPROVAL_REVIEW_SYSTEM_PROMPT.to_owned(),
        crate::ai_agent::build_ai_agent_system_message(None).text,
    ] {
        assert!(prompt.contains("<secret:REF>"));
        assert_eq!(redact_model_text(&prompt, &CustomRules::none()), prompt);
    }
}

#[test]
fn inserted_values_map_to_slots_and_markers_must_match_inputs() {
    let (secrets, rendered) = convert(
        &["login with <secret:in1> then <secret:in2> and <secret:in1>"],
        &["hunter2", "pa ss\"word"],
    )
    .unwrap();
    assert_eq!(secrets.slots.len(), 2);
    assert_eq!(secrets.slots[0].kind, "password");
    assert_eq!(secrets.slots[0].value, "hunter2");
    assert_eq!(secrets.slots[1].value, "pa ss\"word");
    let [a, b] = [&refs(2)[0], &refs(2)[1]];
    assert_eq!(
        rendered,
        [format!(
            "login with <secret:{a}> then <secret:{b}> and <secret:{a}>"
        )]
    );
    assert_eq!(
        convert(&["<secret:in2>"], &["x"]).unwrap_err(),
        ExtractError::UnknownInput
    );
    assert_eq!(
        convert(&["<secret:in1>"], &["x", "y"]).unwrap_err(),
        ExtractError::UnreferencedInput
    );
    assert_eq!(
        convert(&["<secret:in1>"], &[""]).unwrap_err(),
        ExtractError::InvalidValue
    );
    assert_eq!(
        convert(&["<secret:in1>"], &["a\0b"]).unwrap_err(),
        ExtractError::InvalidValue
    );
    let long = "x".repeat(MAX_SECRET_VALUE_BYTES + 1);
    assert_eq!(
        convert(&["<secret:in1>"], &[long.as_str()]).unwrap_err(),
        ExtractError::InvalidValue
    );
    // Identical inserted values share one slot.
    let (secrets, _) = convert(&["<secret:in1> <secret:in2>"], &["same", "same"]).unwrap();
    assert_eq!(secrets.slots.len(), 1);
}

#[test]
fn recognized_and_custom_credentials_become_slots() {
    let key = format!("sk-proj-{}", "A".repeat(24));
    let token = format!("acme_{}", "0".repeat(32));
    let text =
        format!("use {key} and {key}, token {token}, x-acme-key=abcdefghij, password=hunter2");
    let secrets = extract_user_secrets(&[&text], &[], &acme()).unwrap();
    let kinds: Vec<_> = secrets
        .slots
        .iter()
        .map(|slot| (slot.kind.as_str(), slot.value.as_str()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("api_key", key.as_str()),
            ("acme_token", token.as_str()),
            ("acme_key", "abcdefghij"),
            ("password", "hunter2"),
        ]
    );
    let rendered = secrets.render(&refs(4)).unwrap();
    let r = refs(4);
    assert_eq!(
        rendered[0],
        format!(
            "use <secret:{}> and <secret:{}>, token <secret:{}>, x-acme-key=<secret:{}>, password=<secret:{}>",
            r[0], r[0], r[1], r[2], r[3]
        )
    );
    assert!(secrets.render(&refs(3)).is_none());
}

#[test]
fn a_contained_hit_takes_the_larger_range_and_a_crossing_is_refused() {
    // `Bearer <jwt>`: the JWT format hit lies inside the bearer value.
    let jwt = format!(
        "eyJ{}.{}.{}",
        "a".repeat(10),
        "b".repeat(10),
        "c".repeat(10)
    );
    let (secrets, rendered) = convert(&[&format!("Authorization: Bearer {jwt}~x")], &[]).unwrap();
    assert_eq!(secrets.slots.len(), 1);
    assert_eq!(secrets.slots[0].value, format!("{jwt}~x"));
    assert_eq!(
        rendered[0],
        format!("Authorization: Bearer <secret:{}>", refs(1)[0])
    );
    // An inserted value repeated in a recognized value crosses its boundary.
    assert_eq!(
        convert(
            &["password=abcd1234efgh ijk <secret:in1>"],
            &["1234efgh ijk"]
        )
        .unwrap_err(),
        ExtractError::OverlappingSecrets
    );
}

#[test]
fn existing_placeholders_and_markers_are_never_part_of_a_value() {
    let existing = secret_placeholder(REF_A);
    let text = format!("password={existing} token={existing} keep <redacted:api_key>");
    let (secrets, rendered) = convert(&[&text], &[]).unwrap();
    assert!(secrets.slots.is_empty());
    assert_eq!(rendered[0], text);
    let (secrets, rendered) = convert(&["password=<secret:in1>"], &["s3cret-value"]).unwrap();
    assert_eq!(secrets.slots.len(), 1);
    assert_eq!(rendered[0], format!("password=<secret:{}>", refs(1)[0]));
}

#[test]
fn nested_json_takes_the_value_as_written() {
    let text = r#"{"config":"{\"password\":\"hun\\\"ter2\"}","api_key":"alpha beta"}"#;
    let (secrets, rendered) = convert(&[text], &[]).unwrap();
    let values: Vec<_> = secrets
        .slots
        .iter()
        .map(|slot| slot.value.as_str())
        .collect();
    // The inner value is taken from the outer escaped text as it appears.
    assert_eq!(values, [r#"hun\\\"ter2"#, "alpha beta"]);
    let r = refs(2);
    assert_eq!(
        rendered[0],
        format!(
            r#"{{"config":"{{\"password\":\"<secret:{}>\"}}","api_key":"<secret:{}>"}}"#,
            r[0], r[1]
        )
    );
    let parsed: serde_json::Value = serde_json::from_str(&rendered[0]).unwrap();
    assert!(parsed["config"].as_str().unwrap().contains("<secret:"));
    // A scalar member value of a credential field is one hit.
    let (secrets, _) = convert(&[r#"{"password": 12345678}"#], &[]).unwrap();
    assert_eq!(secrets.slots[0].value, "12345678");
}

#[test]
fn values_repeat_under_one_reference_across_the_whole_input() {
    // An inserted value pasted again elsewhere in the same input.
    let (secrets, rendered) = convert(
        &["use <secret:in1> and also hunter2hunter2 here"],
        &["hunter2hunter2"],
    )
    .unwrap();
    assert_eq!(secrets.slots.len(), 1);
    assert!(!rendered[0].contains("hunter2hunter2"));
    assert_eq!(rendered[0].matches(&refs(1)[0]).count(), 2);
    // A recognized value repeated in another answer of the same submission.
    let (secrets, rendered) =
        convert(&["password=Sup3rSecret!", "it is Sup3rSecret! again"], &[]).unwrap();
    assert_eq!(secrets.slots.len(), 1);
    assert!(rendered.iter().all(|part| !part.contains("Sup3rSecret!")));
    // A short inserted value is only replaced where it was inserted.
    let (_, rendered) = convert(&["<secret:in1> and abc"], &["abc"]).unwrap();
    assert!(rendered[0].ends_with(" and abc"));
}

#[test]
fn more_than_sixteen_secrets_are_refused() {
    let inputs: Vec<String> = (0..17).map(|index| format!("value-{index}")).collect();
    let text: String = (1..=17)
        .map(|index| format!("<secret:in{index}> "))
        .collect();
    assert_eq!(
        extract_user_secrets(&[&text], &inputs, &CustomRules::none()).unwrap_err(),
        ExtractError::TooManySecrets
    );
    let text: String = (0..17)
        .map(|index| format!("password=value{index} "))
        .collect();
    assert_eq!(
        extract_user_secrets(&[&text], &[], &CustomRules::none()).unwrap_err(),
        ExtractError::TooManySecrets
    );
}

#[test]
fn plain_text_without_secrets_is_unchanged() {
    let (secrets, rendered) = convert(&["CPU at 98%", ""], &[]).unwrap();
    assert!(secrets.slots.is_empty());
    assert_eq!(rendered, ["CPU at 98%", ""]);
}

#[test]
fn debug_output_never_prints_values() {
    let (secrets, _) = convert(&["<secret:in1>"], &["very-private-value"]).unwrap();
    assert!(!format!("{secrets:?}").contains("very-private-value"));
    let known = KnownSecrets::new([(REF_A.to_owned(), "very-private-value".to_owned())]);
    let debug = format!("{known:?}");
    assert!(debug.contains(REF_A) && !debug.contains("very-private-value"));
}

#[test]
fn known_values_of_eight_bytes_or_more_are_put_back_as_placeholders() {
    let known = KnownSecrets::new([
        (REF_A.to_owned(), "quote\"d-secret".to_owned()),
        (REF_B.to_owned(), "short".to_owned()),
        ("not-a-ref".to_owned(), "ignored-value".to_owned()),
    ]);
    assert!(known.contains(REF_A) && known.contains(REF_B) && !known.contains("not-a-ref"));
    let text = r#"out: quote"d-secret / json {"v":"quote\"d-secret"} short ignored-value"#;
    let replaced = known.replace(text);
    assert_eq!(
        replaced,
        format!(r#"out: <secret:{REF_A}> / json {{"v":"<secret:{REF_A}>"}} short ignored-value"#)
    );
    // Existing placeholders stay intact, and built-in rules run afterwards.
    let egress = redact_model_egress(
        "quote\"d-secret password=hunter22",
        &CustomRules::none(),
        &known,
    );
    assert_eq!(
        egress,
        format!("<secret:{REF_A}> password=<redacted:password>")
    );
    assert_eq!(
        redact_model_egress("nothing here", &CustomRules::none(), &Arc::new(known)),
        "nothing here"
    );
}

#[test]
fn credential_checks_cover_placeholders_markers_and_recognized_values() {
    let none = CustomRules::none();
    assert!(contains_credentials("run <secret:in1>", &none));
    assert!(contains_credentials(&secret_placeholder(REF_A), &none));
    assert!(contains_credentials("password=hunter2", &none));
    assert!(contains_credentials(
        &format!("acme_{}", "f".repeat(32)),
        &acme()
    ));
    assert!(!contains_credentials("Write a daily report", &none));
    assert!(!contains_credentials("already <redacted:api_key>", &none));
}
