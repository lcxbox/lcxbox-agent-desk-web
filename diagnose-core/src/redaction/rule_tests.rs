use super::*;
use serde_json::{Value, json};

fn model(text: &str) -> String {
    redact_model_text(text, &custom::EMPTY).into_owned()
}

fn full(text: &str) -> Redacted {
    RegexRedactor::new().redact(text).unwrap()
}

/// Fake credentials are assembled at runtime so the source never carries a
/// literal that looks like a real platform token.
fn fake(prefix: &str, body: &str, repeat: usize) -> String {
    format!("{prefix}{}", body.repeat(repeat))
}

fn encode(value: &Value) -> Value {
    Value::String(value.to_string())
}

const PEM_BODY: &str = "MIIEpAIBAAKCAQEAsecretbodyline1\nQWxhZGRpbjpvcGVuc2VzYW1lline2==";

fn pem(kind: &str) -> String {
    format!("-----BEGIN {kind}PRIVATE KEY-----\n{PEM_BODY}\n-----END {kind}PRIVATE KEY-----")
}

#[test]
fn every_new_format_is_replaced_in_plain_text() {
    let github_pat = fake("github_pat_", "A1b2", 8);
    let cases = [
        ("aws_access_key", fake("AKIA", "ABCD", 4)),
        ("aws_access_key", fake("ASIA", "WXYZ", 4)),
        ("gcp_api_key", fake("AIza", "a", 35)),
        ("google_oauth_token", fake("ya29.", "a0B_", 8)),
        ("github_token", fake("ghp_", "Ab12", 9)),
        ("github_token", fake("gho_", "Ab12", 9)),
        ("github_token", github_pat),
        ("gitlab_token", fake("glpat-", "x1Y2", 6)),
        ("slack_token", fake("xoxb-", "1234-", 4)),
        ("api_key", fake("sk-proj-", "Ab1_", 8)),
        ("api_key", fake("sk-ant-", "api03-", 5)),
        ("stripe_key", fake("sk_live_", "a1B2", 6)),
        ("stripe_key", fake("rk_test_", "a1B2", 6)),
        ("manager_api_token", fake("ladm_", "0123456789abcdef", 2)),
        (
            "jwt",
            format!(
                "{}.{}.{}",
                fake("eyJ", "hbGciOi", 2),
                fake("eyJ", "zdWIiOi", 2),
                "sig_ABCDEFGH12"
            ),
        ),
    ];
    for (kind, secret) in cases {
        let text = format!("value [{secret}] end");
        let redacted = model(&text);
        assert_eq!(redacted, format!("value [<redacted:{kind}>] end"), "{kind}");
        assert!(full(&text).kinds.contains(&kind.to_string()), "{kind}");
    }
}

#[test]
fn http_credentials_keep_their_prefix() {
    assert_eq!(
        model("Authorization: Bearer abcdefgh.ijk-lmn"),
        "Authorization: Bearer <redacted:bearer>"
    );
    assert_eq!(
        model("Cookie: session=abc123; theme=dark\nnext line"),
        "Cookie: <redacted:cookie>\nnext line"
    );
    assert_eq!(
        model("clone https://deploy:hunter2pass@git.example.com/repo.git now"),
        "clone https://deploy:<redacted:url_password>@git.example.com/repo.git now"
    );
    // A URL without user information is not touched.
    let plain = "see https://example.com:8443/path?q=1";
    assert!(matches!(
        redact_model_text(plain, &custom::EMPTY),
        Cow::Borrowed(_)
    ));
}

#[test]
fn pem_blocks_fragments_and_legacy_headers_are_replaced() {
    for kind in ["", "RSA ", "EC ", "OPENSSH ", "ENCRYPTED "] {
        let text = format!("head\n{}\ntail", pem(kind));
        assert_eq!(model(&text), "head\n<redacted:private_key>\ntail");
    }
    // Truncated: only the BEGIN line and part of the body.
    let truncated =
        "key:\n-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEF\nAASCBKcwggSjAgEAAoIBAQC7";
    assert_eq!(model(truncated), "key:\n<redacted:private_key>");
    // Orphan tail: the BEGIN line was in another fragment.
    let tail = "MIIEvQIBADANBgkqhkiG9w0BAQEF\nAASCBKcwggSjAgEAAoIBAQC7\n-----END RSA PRIVATE KEY-----\nafter";
    assert_eq!(model(tail), "<redacted:private_key>\nafter");
    // Legacy encrypted key headers, complete and without END.
    let legacy = "-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,0123456789ABCDEF\n\nMIIEpAIBAAKCAQEAsecretbodyline1\nQWxhZGRpbjpvcGVuc2VzYW1l";
    for text in [
        format!("{legacy}\n-----END RSA PRIVATE KEY-----"),
        legacy.to_string(),
    ] {
        assert_eq!(model(&text), "<redacted:private_key>");
        let wrapped = json!({"before": "keep", "key": text, "after": 7}).to_string();
        let parsed: Value = serde_json::from_str(&model(&wrapped)).unwrap();
        assert_eq!(
            parsed,
            json!({"before":"keep","key":"<redacted:private_key>","after":7})
        );
    }
}

#[test]
fn escaped_multiline_pem_in_json_is_replaced_as_one_block() {
    let text = json!({"file": "id_rsa", "content": format!("{}\n", pem("OPENSSH ")), "size": 3})
        .to_string();
    assert!(text.contains("\\n"));
    let redacted = model(&text);
    assert!(!redacted.contains("secretbody"));
    let parsed: Value = serde_json::from_str(&redacted).unwrap();
    assert_eq!(parsed["content"], "<redacted:private_key>\n");
    assert_eq!(parsed["file"], "id_rsa");
    assert_eq!(parsed["size"], 3);
}

#[test]
fn base64_private_keys_are_replaced_but_public_certificates_are_not() {
    use base64::Engine;
    let encode = |text: &str| base64::engine::general_purpose::STANDARD.encode(text);
    for kind in ["", "RSA ", "EC ", "DSA ", "OPENSSH ", "ENCRYPTED "] {
        let value = encode(&pem(kind));
        let text = format!("client-key-data: {value}\nnext: 1");
        assert_eq!(
            model(&text),
            "client-key-data: <redacted:private_key>\nnext: 1",
            "{kind}"
        );
    }
    let certificate = encode("-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----");
    let text = format!("client-certificate-data: {certificate}");
    assert!(matches!(
        redact_model_text(&text, &custom::EMPTY),
        Cow::Borrowed(_)
    ));
}

#[test]
fn env_files_and_exports_hide_credential_variables() {
    let text = "export GITHUB_TOKEN=abc123def\nDB_PASSWORD=\"p@ss word\"\nSTRIPE_SECRET_KEY='xyz'\nAPP_NAME=demo\n  export AWS_ACCESS_KEY_ID=KEYID123";
    assert_eq!(
        model(text),
        "export GITHUB_TOKEN=<redacted:token>\nDB_PASSWORD=\"<redacted:password>\"\nSTRIPE_SECRET_KEY='<redacted:secret>'\nAPP_NAME=demo\n  export AWS_ACCESS_KEY_ID=<redacted:credential>"
    );
}

#[test]
fn credential_field_spellings_are_equivalent() {
    for name in [
        "api_key",
        "api-key",
        "apiKey",
        "x-api-key",
        "client_secret",
        "clientSecret",
        "aws_secret_access_key",
        "AWS_SECRET_ACCESS_KEY",
        "secret",
        "secret_key",
        "private_key",
        "access_token",
        "refreshToken",
        "github_token",
        "password",
        "passwd",
        "pwd",
        "db.password",
        "auth",
    ] {
        let value = "s3cr3t-value";
        for text in [
            format!("{name}={value}"),
            format!("{name}: {value}"),
            format!("{name} = \"{value}\""),
            json!({ name: value, "other": "keep" }).to_string(),
        ] {
            let redacted = model(&text);
            assert!(!redacted.contains(value), "{name}: {redacted}");
            assert!(redacted.contains("<redacted:"), "{name}: {redacted}");
        }
    }
}

#[test]
fn one_credential_is_replaced_at_every_encoding_level() {
    let level0 = json!({"note": "keep", "password": "hunter2"});
    let level1 = json!({"payload": encode(&level0), "id": 1});
    let level2 = json!({"outer": encode(&level1)});
    for value in [&level0, &level1, &level2] {
        let redacted = model(&value.to_string());
        assert!(!redacted.contains("hunter2"), "{redacted}");
        // Every layer still parses.
        let mut layer: Value = serde_json::from_str(&redacted).unwrap();
        while let Some(inner) = layer
            .as_object()
            .and_then(|object| object.values().find_map(Value::as_str))
            .filter(|inner| inner.starts_with('{'))
        {
            layer = serde_json::from_str(inner).unwrap();
        }
        assert_eq!(
            layer,
            json!({"note":"keep","password":"<redacted:password>"})
        );
    }
    assert_eq!(
        model("password=hunter2 user=a"),
        "password=<redacted:password> user=a"
    );
    assert_eq!(
        model("[db]\npassword = \"hunter2\"\n"),
        "[db]\npassword = \"<redacted:password>\"\n"
    );
}

#[test]
fn scalars_duplicates_names_and_awkward_values() {
    assert_eq!(
        model(r#"{"password":123456,"pin":7,"api_key":true,"secret":null}"#),
        r#"{"password":"<redacted:password>","pin":7,"api_key":"<redacted:api_key>","secret":null}"#
    );
    // Every occurrence of a duplicate member is processed.
    assert_eq!(
        model(r#"{"token_a":1,"password":"a","password":"b"}"#),
        r#"{"token_a":1,"password":"<redacted:password>","password":"<redacted:password>"}"#
    );
    // A member name that is itself a platform token.
    let token = fake("ghp_", "Zx98", 9);
    let text = format!(r#"{{"{token}":"value"}}"#);
    assert_eq!(model(&text), r#"{"<redacted:github_token>":"value"}"#);
    // Quotes, a trailing backslash and escapes inside the value.
    for value in [
        r#"he said \"hi\""#,
        r#"ends with \\"#,
        r#"a\\tail"#,
        r#"tab\there"#,
    ] {
        let text = format!(r#"{{"password":"{value}","ok":true}}"#);
        assert_eq!(
            model(&text),
            r#"{"password":"<redacted:password>","ok":true}"#,
            "{value}"
        );
    }
}

#[test]
fn structural_counterexamples_stay_unchanged_at_every_level() {
    for text in [
        r#"{"note":"password\":123, sample"}"#,
        r#"{"note":"password=","ok":true}"#,
        r##"{"password=":"# note"}"##,
    ] {
        let level0: Value = serde_json::from_str(text).unwrap();
        let level1 = json!({"wrapped": encode(&level0)});
        let level2 = json!({"wrapped": encode(&level1)});
        for encoded in [text.to_string(), level1.to_string(), level2.to_string()] {
            assert!(
                matches!(
                    redact_model_text(&encoded, &custom::EMPTY),
                    Cow::Borrowed(_)
                ),
                "{encoded}"
            );
            assert_eq!(full(&encoded).text, encoded);
        }
    }
}

#[test]
fn a_cookie_value_stays_within_its_json_string() {
    let text = r#"{"headers":"Cookie: sid=abc; theme=dark","status":200,"next":"keep"}"#;
    assert_eq!(
        model(text),
        r#"{"headers":"Cookie: <redacted:cookie>","status":200,"next":"keep"}"#
    );
}

#[test]
fn unmatched_bytes_of_a_pretty_json_file_are_preserved() {
    let text = "{\n    \"name\" : \"svc\",\n    \"db\": {\n        \"password\":   \"hunter2\",\n        \"url\": \"postgres://u:pw1@h/db\"\n    },\n    \"list\": [ 1 , 2.5e3 , \"\\u00e9\\/x\" ]\n}\n";
    let expected = text
        .replace("\"hunter2\"", "\"<redacted:password>\"")
        .replace("u:pw1@", "u:<redacted:url_password>@");
    assert_eq!(model(text), expected);
}

#[test]
fn a_json_value_followed_by_text_is_processed_in_two_parts() {
    let text = r#"{"ok":true,"api_key":"k1"}
[image omitted: password=hunter2]"#;
    assert_eq!(
        model(text),
        r#"{"ok":true,"api_key":"<redacted:api_key>"}
[image omitted: password=<redacted:password>]"#
    );
}

#[test]
fn json_embedded_in_plain_text_is_still_recognized() {
    assert_eq!(
        model(r#"2026-11-28 INFO login {"user":"a","password":"x1"}"#),
        r#"2026-11-28 INFO login {"user":"a","password":"<redacted:password>"}"#
    );
    assert_eq!(
        model("{\"api_key\":\"k1\"}\n{\"api_key\":\"k2\"}"),
        "{\"api_key\":\"<redacted:api_key>\"}\n{\"api_key\":\"<redacted:api_key>\"}"
    );
    assert_eq!(
        model(r#"    "password": "x1","#),
        r#"    "password": "<redacted:password>","#
    );
}

#[test]
fn object_reference_tokens_stay_distinct_but_manager_tokens_are_hidden() {
    let refs = r#"{"dirs":[{"object_kind":"directory","token":"d1"},{"object_kind":"directory","token":"d2"},{"token":"native-handle-0x1"},{"token":"native-handle-0x2"}]}"#;
    assert!(matches!(
        redact_model_text(refs, &custom::EMPTY),
        Cow::Borrowed(_)
    ));
    let manager = fake("ladm_", "a1b2c3d4", 4);
    assert_eq!(
        model(&format!(r#"{{"token":"{manager}"}}"#)),
        r#"{"token":"<redacted:manager_api_token>"}"#
    );
    assert_eq!(
        model(&format!("use {manager} to connect")),
        "use <redacted:manager_api_token> to connect"
    );
    // The full group still treats a bare `token` member as a credential.
    let redacted = full(r#"{"token":"d1","other":"x"}"#);
    assert_eq!(redacted.text, r#"{"token":"<redacted:token>","other":"x"}"#);
    assert_eq!(redacted.kinds, vec!["token".to_string()]);
}

#[test]
fn the_secrets_group_keeps_paths_and_server_ids() {
    let text =
        r#"{"path":"C:\\Users\\alice\\.ssh\\id_rsa","approval_id":"ap-1","session_id":"s-2"}"#;
    assert!(matches!(
        redact_model_text(text, &custom::EMPTY),
        Cow::Borrowed(_)
    ));
    let redacted = full(text).text;
    assert!(!redacted.contains("alice"));
    assert!(!redacted.contains("ap-1"));
}

#[test]
fn redaction_is_idempotent() {
    let samples = [
        format!(
            "Bearer abcdefghijkl Cookie: a=b\n{}\npassword=x token=y {}",
            pem("RSA "),
            fake("AKIA", "QWER", 4)
        ),
        r#"{"password":"x","nested":"{\"api_key\":\"y\"}","n":5,"secret":12}"#.to_string(),
        "export API_TOKEN='abc'\nurl=https://u:p@h/".to_string(),
    ];
    for sample in samples {
        let once = model(&sample);
        assert_ne!(once, sample);
        assert!(
            matches!(redact_model_text(&once, &custom::EMPTY), Cow::Borrowed(_)),
            "{once}"
        );
        let full_once = full(&sample);
        let again = full(&full_once.text);
        assert_eq!(again.text, full_once.text);
        assert!(again.kinds.is_empty(), "{:?}", again.kinds);
    }
}

#[test]
fn existing_callers_keep_their_behaviour() {
    for text in [
        r#"{"password":"a\\\\tail"}"#,
        r#"{"password":"<local-value>"}"#,
    ] {
        let redacted = full(text);
        assert_eq!(redacted.text, r#"{"password":"<redacted:password>"}"#);
        assert_eq!(redacted.kinds, vec!["password".to_string()]);
    }
    assert!(crate::ai_agent::memory_content::validate(&fake("note ghp_", "Ab12", 9)).is_err());
    assert!(crate::ai_agent::settings::contains_credentials("client_secret: abc").unwrap());
    assert!(!crate::ai_agent::settings::contains_credentials("Reply in English").unwrap());
}

#[test]
fn ordinary_identifiers_are_not_mistaken_for_credentials() {
    for text in [
        "max_tokens: 100",
        "the token was refreshed",
        "commit 3f786850e387550fdab836ed7e6dc881de23001b",
        "id 123e4567-e89b-12d3-a456-426614174000",
        "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQC7vbqajDhA user@host",
        "github.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl",
        r#"{"max_tokens":4096,"token_count":3,"tokens":[1,2]}"#,
    ] {
        assert!(
            matches!(redact_model_text(text, &custom::EMPTY), Cow::Borrowed(_)),
            "{text}"
        );
    }
}

/// A record split over lines is told apart from text that is not JSON, so a
/// streaming reader can hold the first and pass the second on.
#[test]
fn a_json_record_is_complete_incomplete_or_invalid() {
    assert_eq!(json_record("{\"password\":\n"), JsonRecord::Incomplete);
    assert_eq!(json_record("  [1,\n2"), JsonRecord::Incomplete);
    assert_eq!(json_record("{\"a\":\"b\\u00"), JsonRecord::Incomplete);
    let closed = "{\"password\":\n\"x\"}\n";
    assert_eq!(json_record(closed), JsonRecord::Complete(closed.len()));
    assert_eq!(json_record("{\"a\" 1}\n"), JsonRecord::Invalid);
    assert_eq!(json_record("{ build started\n"), JsonRecord::Invalid);
    assert_eq!(json_record("{\"a\":\"line\nbreak\"}"), JsonRecord::Invalid);
    assert_eq!(json_record("plain {\"a\":1}"), JsonRecord::Invalid);
    // The incomplete record is still redacted as plain text, as before.
    assert!(
        full("{\"password\":\"x")
            .text
            .contains("<redacted:password>")
    );
}

/// The skipper finds the closing bracket of a record across pieces, ignoring
/// brackets inside strings and escaped quotes.
#[test]
fn a_skipped_record_ends_at_its_matching_bracket() {
    let mut skip = JsonRecordSkip::default();
    assert_eq!(skip.feed(br#"{"a":["}","#), None);
    assert_eq!(skip.feed(br#"\"]"],"b":{"c":1}"#), None);
    assert_eq!(skip.feed(b"}\nnext line\n"), Some(1));
}

#[test]
fn private_key_lines_are_classified_one_at_a_time() {
    assert_eq!(
        private_key_line("key: -----BEGIN RSA PRIVATE KEY-----\n"),
        PrivateKeyLine::Begin
    );
    assert_eq!(
        private_key_line("MIIEowIBAAKCAQEA+/=\n"),
        PrivateKeyLine::Body
    );
    assert_eq!(
        private_key_line("Proc-Type: 4,ENCRYPTED"),
        PrivateKeyLine::Body
    );
    assert_eq!(private_key_line("\n"), PrivateKeyLine::Body);
    assert_eq!(
        private_key_line("-----END PRIVATE KEY-----\n"),
        PrivateKeyLine::End
    );
    assert_eq!(
        private_key_line("listening on :5173\n"),
        PrivateKeyLine::Other
    );
    assert_eq!(
        private_key_line("-----BEGIN PRIVATE KEY----- x -----END PRIVATE KEY-----"),
        PrivateKeyLine::Other
    );
}
