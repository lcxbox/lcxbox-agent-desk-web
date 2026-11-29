//! Credential rules applied to plain text and to decoded JSON string content.
//!
//! Every rule only rewrites the bytes it recognizes and never matches its own
//! `<redacted:kind>` placeholder, so applying the rules again changes nothing.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;

/// Which rule set a caller applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Group {
    /// Device evidence, terminal context, history capture and credential
    /// checks before saving: also hides Windows account names, SSH key paths,
    /// server authority ids and bare `token` fields.
    Full,
    /// Model-visible request content: only credential values, so paths,
    /// server identifiers and object references keep resolving.
    Secrets,
}

pub(super) fn placeholder(kind: &str) -> String {
    format!("<redacted:{kind}>")
}

pub(super) fn is_placeholder(value: &str) -> bool {
    value
        .strip_prefix("<redacted:")
        .and_then(|rest| rest.strip_suffix('>'))
        .is_some_and(|kind| {
            !kind.is_empty()
                && kind
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        })
}

/// The shared credential field-name predicate used for JSON member names and
/// `key=value` / `key: value` assignments. Spelling variants (`api-key`,
/// `api_key`, `apiKey`) are equivalent. Returns the placeholder kind.
pub(super) fn credential_field(name: &str, group: Group) -> Option<&'static str> {
    if name.is_empty()
        || name.len() > 128
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return None;
    }
    let normalized = name
        .bytes()
        .filter(u8::is_ascii_alphanumeric)
        .map(|byte| char::from(byte.to_ascii_lowercase()))
        .collect::<String>();
    let ends = |suffixes: &[&str]| suffixes.iter().any(|suffix| normalized.ends_with(suffix));
    if group == Group::Full
        && ends(&[
            "sessiontoken",
            "sessionid",
            "leasetoken",
            "leaseid",
            "approvaltoken",
            "approvalid",
            "capabilitytoken",
            "capabilityid",
        ])
    {
        return Some("authority_token");
    }
    if ends(&["password", "passwd", "pwd"]) {
        Some("password")
    } else if ends(&["apikey"]) {
        Some("api_key")
    } else if ends(&["privatekey"]) {
        Some("private_key")
    } else if ends(&["secret", "secretkey", "secretaccesskey"]) {
        Some("secret")
    } else if normalized.ends_with("token") && (normalized.len() > 5 || group == Group::Full) {
        Some("token")
    } else if ends(&["auth"]) {
        Some("auth")
    } else {
        None
    }
}

/// A format rule replaces the whole match (`group == 0`) or only one capture
/// group, keeping a non-secret prefix such as `Bearer `.
struct FormatRule {
    kind: &'static str,
    re: Regex,
    group: usize,
}

struct Rules {
    format: Vec<FormatRule>,
    full_only: Vec<FormatRule>,
    assignment: Regex,
    env: Regex,
}

static RULES: LazyLock<Rules> = LazyLock::new(|| {
    let rule = |kind, source: &str, group| FormatRule {
        kind,
        re: Regex::new(source)
            .unwrap_or_else(|error| panic!("redaction pattern `{kind}` is invalid: {error}")),
        group,
    };
    // A line break inside a PEM body may be literal or still escaped.
    const BREAK: &str = r"[ \t]*(?:\r?\n|\\r\\n|\\n)[ \t]*";
    Rules {
        format: vec![
            // A PEM private key up to its END line, or to the end of the
            // base64 body when the block is truncated. Legacy encrypted keys
            // carry `Proc-Type:` and `DEK-Info:` header lines.
            rule(
                "private_key",
                &format!(
                    r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----(?:{BREAK}(?:Proc-Type|DEK-Info):[^\r\n\\]*)*(?:[A-Za-z0-9+/=]+|{BREAK})*(?:-----END [A-Z0-9 ]*PRIVATE KEY-----)?"
                ),
                0,
            ),
            // The tail of a key whose BEGIN line is in another fragment.
            rule(
                "private_key",
                &format!(r"(?:[A-Za-z0-9+/=]+{BREAK})*-----END [A-Z0-9 ]*PRIVATE KEY-----"),
                0,
            ),
            // Base64-encoded private keys (kubeconfig `client-key-data`, ...).
            // Only private-key headers match, never public certificates.
            rule(
                "private_key",
                r"(?:LS0tLS1CRUdJTiBQUklWQVRFIEtFWS0tLS0t|LS0tLS1CRUdJTiBSU0EgUFJJVkFURSBLRVktLS0t|LS0tLS1CRUdJTiBFQyBQUklWQVRFIEtFWS0tLS0t|LS0tLS1CRUdJTiBEU0EgUFJJVkFURSBLRVktLS0t|LS0tLS1CRUdJTiBPUEVOU1NIIFBSSVZBVEUgS0VZLS0t|LS0tLS1CRUdJTiBFTkNSWVBURUQgUFJJVkFURSBLRVktLS0t)[A-Za-z0-9+/=]*",
                0,
            ),
            rule("aws_access_key", r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b", 0),
            rule("gcp_api_key", r"\bAIza[0-9A-Za-z_\-]{35}\b", 0),
            rule("google_oauth_token", r"\bya29\.[0-9A-Za-z_\-]{20,}", 0),
            rule(
                "github_token",
                r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})",
                0,
            ),
            rule("gitlab_token", r"\bglpat-[A-Za-z0-9_\-]{20,}", 0),
            rule("slack_token", r"\bxox[baprs]-[A-Za-z0-9\-]{10,}", 0),
            rule("stripe_key", r"\b(?:sk|rk)_(?:live|test)_[A-Za-z0-9]{10,}", 0),
            rule("api_key", r"\bsk-(?:proj-|ant-)?[A-Za-z0-9_\-]{20,}", 0),
            rule("manager_api_token", r"\bladm_[0-9a-f]{32}\b", 0),
            rule("bearer", r"(?i)\bbearer\s+([A-Za-z0-9\-._~+/=]{8,})", 1),
            rule(
                "jwt",
                r"\beyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}",
                0,
            ),
            rule(
                "cookie",
                r#"(?i)\b(?:set-)?cookie:[ \t]*([^\s"\\<][^\r\n"\\]*)"#,
                1,
            ),
            rule(
                "url_password",
                r#"\b[A-Za-z][A-Za-z0-9+.\-]*://[^\s/:@<>"'\\]+:([^\s/@<>"'\\]+)@"#,
                1,
            ),
        ],
        full_only: vec![
            // Keep `C:\Users\`, hide the account name segment.
            rule(
                "windows_user_dir",
                r#"(?i)[A-Z]:\\Users\\([^\\/:*?"<>|\r\n]+)"#,
                1,
            ),
            rule(
                "ssh_key_path",
                r"(?i)[\w./\\~-]*[\\/]\.ssh[\\/]id_[a-z0-9_]+",
                0,
            ),
        ],
        // A field name (bare, single- or double-quoted) and its separator; the
        // value is located by `value_span`.
        assignment: Regex::new(
            r#"(?:"([A-Za-z0-9_.\-]+)"|'([A-Za-z0-9_.\-]+)'|([A-Za-z0-9_.\-]+))[ \t]*(?::=|[=:])[ \t]*"#,
        )
        .expect("static assignment pattern"),
        // `.env` / `export` lines whose variable name marks a credential.
        env: Regex::new(
            r"(?mi)^[ \t]*(?:export[ \t]+)?([A-Z_][A-Z0-9_]*(?:SECRET|TOKEN|PASSWORD|PASSWD|API_KEY|ACCESS_KEY|PRIVATE_KEY|CREDENTIAL)[A-Z0-9_]*)=",
        )
        .expect("static env pattern"),
    }
});

/// Formats recognizable without a field name. Member names run only these.
pub(super) fn format_rules<'a>(text: &'a str, kinds: &mut Vec<&'static str>) -> Cow<'a, str> {
    let mut text = Cow::Borrowed(text);
    for rule in &RULES.format {
        apply(&mut text, rule, kinds);
    }
    text
}

/// Every rule of `group` over plain text.
pub(super) fn plain_text<'a>(
    text: &'a str,
    group: Group,
    kinds: &mut Vec<&'static str>,
) -> Cow<'a, str> {
    let mut text = format_rules(text, kinds);
    let env = assignments(&text, &RULES.env, group, true, kinds);
    if let Some(changed) = env {
        text = Cow::Owned(changed);
    }
    let assigned = assignments(&text, &RULES.assignment, group, false, kinds);
    if let Some(changed) = assigned {
        text = Cow::Owned(changed);
    }
    if group == Group::Full {
        for rule in &RULES.full_only {
            apply(&mut text, rule, kinds);
        }
    }
    text
}

fn apply(text: &mut Cow<'_, str>, rule: &FormatRule, kinds: &mut Vec<&'static str>) {
    if !rule.re.is_match(text) {
        return;
    }
    let mut out = String::new();
    let mut last = 0;
    for captures in rule.re.captures_iter(text) {
        let Some(target) = captures.get(rule.group) else {
            continue;
        };
        if is_placeholder(target.as_str()) {
            continue;
        }
        out.push_str(&text[last..target.start()]);
        out.push_str(&placeholder(rule.kind));
        last = target.end();
        kinds.push(rule.kind);
    }
    if last != 0 {
        out.push_str(&text[last..]);
        *text = Cow::Owned(out);
    }
}

/// Replace the values of credential assignments matched by `names`. `env`
/// selects the `.env` reading: any variable the pattern names is a
/// credential and an unquoted value runs to the next whitespace.
fn assignments(
    text: &str,
    names: &Regex,
    group: Group,
    env: bool,
    kinds: &mut Vec<&'static str>,
) -> Option<String> {
    let mut out = String::new();
    let mut last = 0;
    for captures in names.captures_iter(text) {
        let whole = captures.get(0)?;
        if whole.start() < last {
            continue;
        }
        let Some(name) = (1..=3).find_map(|index| captures.get(index)) else {
            continue;
        };
        let kind = match (credential_field(name.as_str(), group), env) {
            (Some(kind), _) => kind,
            (None, true) => "credential",
            (None, false) => continue,
        };
        let Some((start, end)) = value_span(text, whole.end(), env) else {
            continue;
        };
        if start == end || is_placeholder(&text[start..end]) {
            continue;
        }
        out.push_str(&text[last..start]);
        out.push_str(&placeholder(kind));
        last = end;
        kinds.push(kind);
    }
    (last != 0).then(|| {
        out.push_str(&text[last..]);
        out
    })
}

/// The byte range of an assigned value starting at `start`: the inside of a
/// quoted value, or an unquoted run. An unterminated quote hides the rest of
/// its line.
fn value_span(text: &str, start: usize, env: bool) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let line_end = text[start..]
        .find(['\r', '\n'])
        .map_or(text.len(), |offset| start + offset);
    match *bytes.get(start)? {
        quote @ (b'"' | b'\'') => {
            let mut index = start + 1;
            while index < line_end {
                match bytes[index] {
                    b'\\' if quote == b'"' => index += 2,
                    byte if byte == quote => return Some((start + 1, index)),
                    _ => index += 1,
                }
            }
            Some((start + 1, line_end))
        }
        b'<' | b'{' | b'[' => None,
        byte if byte.is_ascii_whitespace() => None,
        _ => {
            let stop = |c: char| {
                c.is_whitespace()
                    || (!env && matches!(c, ';' | ',' | '"' | '\'' | '<' | '&' | '}' | ']'))
            };
            let end = text[start..]
                .find(stop)
                .map_or(text.len(), |offset| start + offset);
            Some((start, end))
        }
    }
}
