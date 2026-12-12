//! Model-agnostic secret redaction shared by both runtimes (security model §9).
//!
//! Before any free text reaches an external model — collected evidence on the
//! edge, or browser-supplied terminal context on the manager — it is scrubbed
//! for credentials and other secrets. Redaction is **server-authoritative** and
//! lives here so the thin edge and the central orchestrator scrub with the exact
//! same pattern set and can never drift: a secret caught on one runtime is caught
//! on the other.
//!
//! Redaction is **fail-closed**: the [`Redactor`] trait returns a `Result`, so a
//! caller that cannot run redaction refuses to send to the model rather than
//! falling back to raw text. Evidence-snapshot walking (which depends on the
//! edge's concrete output types) stays in `server` and consumes this trait.
//!
//! Independently of those sources, every model request is projected through
//! [`redact_model_text`] before it is rendered, so credentials recognizable by
//! format or field name never reach the model gateway. Recognition is best
//! effort: an isolated password without any marker is not detected.

use std::borrow::Cow;
use std::fmt;

/// The result of redacting one string: the scrubbed text plus one kind tag per
/// redaction occurrence (so the tag count equals the number of secrets removed,
/// matching the `redactions` lists carried by the protocol outputs).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Redacted {
    pub text: String,
    pub kinds: Vec<String>,
}

/// A redactor failed to run. Carries a short, content-free reason for the
/// `ai.redaction.failed` audit event — never the unredacted data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedactionError {
    pub reason: String,
}

impl fmt::Display for RedactionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "redaction failed: {}", self.reason)
    }
}

impl std::error::Error for RedactionError {}

/// Scrubs secrets from free-text strings. Object-safe so callers hold
/// `Arc<dyn Redactor>` and tests can substitute a failing mock to exercise the
/// fail-closed path.
pub trait Redactor: Send + Sync {
    /// Redact a single string. Returns `Err` to force fail-closed.
    fn redact(&self, input: &str) -> Result<Redacted, RedactionError>;
}

pub mod custom;
mod rules;
mod scanner;
pub mod user_secrets;

pub use custom::{CustomMatcher, CustomRule, CustomRules, RuleError, RuleErrorReason};
pub use rules::{CredentialSeverity, PrivateKeyLine, private_key_line};
pub use scanner::{JsonRecord, JsonRecordSkip, json_record};
pub use user_secrets::{
    ExtractError, KnownSecrets, SecretSlot, UserSecrets, extract_user_secrets, is_secret_ref,
    secret_placeholder, secret_refs,
};

/// Classify credential-like content for Agent Skill packages using `Group::Secrets`
/// only, distinguishing likely documentation placeholders from confirmed credentials.
pub fn classify_credentials(text: &str) -> CredentialSeverity {
    scanner::classify(text)
}

/// Replace recognizable credentials in model-visible text with
/// `<redacted:kind>` placeholders: the built-in rules first, then the
/// platform rules in `custom`. Paths, server identifiers and protocol object
/// references are left untouched so they keep resolving. Returns the input
/// unchanged when nothing matched; existing placeholders are never rewritten.
pub fn redact_model_text<'a>(text: &'a str, custom: &CustomRules) -> Cow<'a, str> {
    scanner::redact(text, rules::Group::Secrets, custom, &mut Vec::new())
}

/// The model egress projection of one text: values of `known` (the owner's
/// secrets bound to this conversation) become their `<secret:REF>`
/// placeholders first, then [`redact_model_text`] runs.
pub fn redact_model_egress<'a>(
    text: &'a str,
    custom: &CustomRules,
    known: &KnownSecrets,
) -> Cow<'a, str> {
    match known.replace(text) {
        Cow::Borrowed(text) => redact_model_text(text, custom),
        Cow::Owned(replaced) => match redact_model_text(&replaced, custom) {
            Cow::Borrowed(_) => Cow::Owned(replaced),
            Cow::Owned(redacted) => Cow::Owned(redacted),
        },
    }
}

/// The full rule set used for device evidence, terminal context, history
/// capture and the credential checks before saving.
///
/// JSON values are scanned by string span and plain text runs the same rules,
/// so a JSON credential value is replaced as a whole and structure is never
/// rewritten. Platform-defined rules never apply here. Beyond [`redact_model_text`], it also hides Windows account
/// names, SSH key paths, server authority ids and bare `token` fields.
#[derive(Debug, Clone, Copy, Default)]
pub struct RegexRedactor;

impl RegexRedactor {
    pub fn new() -> Self {
        Self
    }
}

impl Redactor for RegexRedactor {
    fn redact(&self, input: &str) -> Result<Redacted, RedactionError> {
        let mut kinds = Vec::new();
        let text =
            scanner::redact(input, rules::Group::Full, &custom::EMPTY, &mut kinds).into_owned();
        Ok(Redacted {
            text,
            kinds: kinds.into_iter().map(str::to_owned).collect(),
        })
    }
}

#[cfg(test)]
mod custom_tests;
#[cfg(test)]
mod rule_tests;
#[cfg(test)]
mod user_secrets_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn gcp_key() -> String {
        // AIza + exactly 35 trailing chars.
        format!("AIza{}", "a".repeat(35))
    }

    /// Every §9 secret kind in the corpus is caught (zero false-negatives): the
    /// secret value is gone and the kind tag is recorded.
    #[test]
    fn corpus_redacts_every_secret_kind() {
        let r = RegexRedactor::new();
        let cases: Vec<(&str, &str, &str)> = vec![
            (
                "bearer",
                "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig",
                "eyJhbGciOiJIUzI1NiJ9.payload.sig",
            ),
            (
                "api_key",
                "api_key=sk-1234567890abcdef",
                "sk-1234567890abcdef",
            ),
            (
                "token",
                "access_token: abcdefg1234567890abcdef",
                "abcdefg1234567890abcdef",
            ),
            (
                "password",
                "Server=db;Password=SuperSecret123;Db=x",
                "SuperSecret123",
            ),
            (
                "aws_access_key",
                "key AKIAIOSFODNN7EXAMPLE here",
                "AKIAIOSFODNN7EXAMPLE",
            ),
            (
                "cookie",
                "Cookie: session=abc123; theme=dark",
                "session=abc123",
            ),
            (
                "windows_user_dir",
                r"path C:\Users\alice\AppData\Local",
                r"\alice\",
            ),
            (
                "ssh_key_path",
                "key at /home/bob/.ssh/id_rsa now",
                "/home/bob/.ssh/id_rsa",
            ),
        ];
        for (kind, input, secret) in cases {
            let out = r.redact(input).expect("redact must not fail");
            assert!(
                !out.text.contains(secret),
                "kind `{kind}` left the secret in: {}",
                out.text
            );
            assert!(
                out.kinds.iter().any(|k| k == kind),
                "kind `{kind}` was not tagged; tags = {:?}",
                out.kinds
            );
        }

        // GCP key and PEM block (built separately).
        let gcp = format!("token {} end", gcp_key());
        let out = r.redact(&gcp).expect("redact");
        assert!(!out.text.contains(&gcp_key()));
        assert!(out.kinds.iter().any(|k| k == "gcp_api_key"));

        let pem = "head\n-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKC\nAAA=\n-----END RSA PRIVATE KEY-----\ntail";
        let out = r.redact(pem).expect("redact");
        assert!(!out.text.contains("MIIEpAIBAAKC"));
        assert!(out.text.contains("head"));
        assert!(out.text.contains("tail"));
        assert!(out.kinds.iter().any(|k| k == "private_key"));
    }

    /// A clean string is returned untouched with no redaction tags.
    #[test]
    fn clean_text_is_unchanged() {
        let r = RegexRedactor::new();
        let input = "CPU at 98% on process ffmpeg.exe, 8 logical cores.";
        let out = r.redact(input).expect("redact");
        assert_eq!(out.text, input);
        assert!(out.kinds.is_empty());
    }

    /// Multiple secrets in one string are all redacted and counted (the tag
    /// count equals the number of secrets, not the number of distinct kinds).
    #[test]
    fn multiple_secrets_are_all_counted() {
        let r = RegexRedactor::new();
        let input = "api_key=AAA password=BBB token=CCC";
        let out = r.redact(input).expect("redact");
        assert!(!out.text.contains("AAA"));
        assert!(!out.text.contains("BBB"));
        assert!(!out.text.contains("CCC"));
        assert_eq!(out.kinds.len(), 3);
    }

    #[test]
    fn skill_credential_classifier_distinguishes_placeholders_and_paths_from_secrets() {
        assert_eq!(
            classify_credentials(r"Use C:\Users\alice\docs and ~/.ssh/id_rsa locally"),
            CredentialSeverity::Clean
        );
        assert_eq!(
            classify_credentials("password=<your-password>"),
            CredentialSeverity::Clean
        );
        for doc in [
            "Authorization: Bearer your-api-token-here",
            "API_KEY=your_api_key",
            "API_KEY=${MY_API_KEY}",
            r#"password="<your-password>""#,
            "postgres://user:password@localhost:5432/db",
            "api_token=xxx",
            r#"{"api_key":"example-api-key"}"#,
        ] {
            assert_eq!(
                classify_credentials(doc),
                CredentialSeverity::PlaceholderOnly,
                "expected placeholder classification for `{doc}`"
            );
        }
        let gcp = format!("AIza{}", "a".repeat(35));
        for real in [
            gcp.as_str(),
            "AKIAIOSFODNN7EXAMPLE",
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKC\n-----END RSA PRIVATE KEY-----",
            "Password=SuperSecret123",
            "Authorization: Bearer a8f9c2e1b4d7091a",
            r#"{"api_key":"alpha beta"}"#,
        ] {
            assert_eq!(
                classify_credentials(real),
                CredentialSeverity::Confirmed,
                "expected confirmed classification for `{real}`"
            );
        }
    }

    #[test]
    fn quoted_json_credentials_are_fully_redacted_and_remain_valid_json() {
        let input = r#"{"api_key":"alpha beta","password":"hunter\"two","approval_id":"approval-secret","safe":"keep"}"#;
        let output = RegexRedactor::new().redact(input).unwrap();
        assert!(!output.text.contains("alpha beta"));
        assert!(!output.text.contains("hunter"));
        assert!(!output.text.contains("approval-secret"));
        assert!(output.text.contains("keep"));
        let parsed: serde_json::Value = serde_json::from_str(&output.text).unwrap();
        assert_eq!(parsed["safe"], "keep");
        assert_eq!(parsed["api_key"], "<redacted:api_key>");
        assert_eq!(parsed["password"], "<redacted:password>");
        assert_eq!(parsed["approval_id"], "<redacted:authority_token>");
    }

    /// The construction of the static pattern set never panics.
    #[test]
    fn redactor_constructs() {
        let _ = RegexRedactor::new();
    }
}
