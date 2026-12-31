//! Credential rules applied to plain text and to decoded JSON string content.
//!
//! Every rule only rewrites the bytes it recognizes and never matches a
//! `<redacted:kind>` or `<secret:REF>` placeholder, so applying the rules
//! again changes nothing and owner secret references survive.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::{Regex, RegexSet};

use super::custom::CustomRules;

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

/// Prefix of a user secret placeholder `<secret:REF>`.
pub const SECRET_PREFIX: &str = "<secret:";
/// A secret reference is this many lowercase base32 characters.
pub const SECRET_REF_LEN: usize = 16;

/// Whether `reference` is a secret reference: lowercase base32 (`a-z`, `2-7`)
/// of [`SECRET_REF_LEN`] characters.
pub fn is_secret_ref(reference: &str) -> bool {
    reference.len() == SECRET_REF_LEN
        && reference
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || (b'2'..=b'7').contains(&byte))
}

/// The end offset of a complete placeholder opening at `start`: either a
/// credential placeholder `<redacted:kind>` or a user secret `<secret:REF>`.
pub(super) fn placeholder_end(text: &str, start: usize) -> Option<usize> {
    let rest = text.get(start..)?;
    if let Some(rest) = rest.strip_prefix(SECRET_PREFIX) {
        let reference = rest.get(..SECRET_REF_LEN)?;
        return (is_secret_ref(reference) && rest.as_bytes().get(SECRET_REF_LEN) == Some(&b'>'))
            .then_some(start + SECRET_PREFIX.len() + SECRET_REF_LEN + 1);
    }
    let rest = rest.strip_prefix("<redacted:")?;
    let kind = rest
        .bytes()
        .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
        .count();
    (kind > 0 && rest.as_bytes().get(kind) == Some(&b'>'))
        .then_some(start + "<redacted:".len() + kind + 1)
}

/// The first complete placeholder at or after `from`, as `(start, end)`.
pub(super) fn next_placeholder(text: &str, mut from: usize) -> Option<(usize, usize)> {
    loop {
        let start = from + text.get(from..)?.find('<')?;
        if let Some(end) = placeholder_end(text, start) {
            return Some((start, end));
        }
        from = start + 1;
    }
}

pub(super) fn is_placeholder(value: &str) -> bool {
    placeholder_end(value, 0) == Some(value.len())
}

/// The end offset and number `N` of an input marker `<secret:inN>` opening at
/// `start`. `N` is 1-99 without a leading zero.
pub(super) fn input_marker(text: &str, start: usize) -> Option<(usize, usize)> {
    let rest = text
        .get(start..)?
        .strip_prefix(SECRET_PREFIX)?
        .strip_prefix("in")?;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if !(1..=2).contains(&digits)
        || rest.starts_with('0')
        || rest.as_bytes().get(digits) != Some(&b'>')
    {
        return None;
    }
    let number = rest[..digits].parse().ok()?;
    Some((start + SECRET_PREFIX.len() + 2 + digits + 1, number))
}

/// Whether a name match at `at` is the prefix word of a placeholder or of a
/// reference to the placeholder syntax, such as `secret` in `<secret:REF>`.
fn opens_placeholder(text: &str, at: usize) -> bool {
    at > 0
        && text.as_bytes()[at - 1] == b'<'
        && (text[at..].starts_with(&SECRET_PREFIX[1..]) || placeholder_end(text, at - 1).is_some())
}

/// The first placeholder or input marker at or after `from`: text that no
/// rule may rewrite or include in a recognized value.
pub(super) fn next_protected(text: &str, mut from: usize) -> Option<(usize, usize)> {
    loop {
        let start = from + text.get(from..)?.find('<')?;
        if let Some(end) =
            placeholder_end(text, start).or_else(|| input_marker(text, start).map(|(end, _)| end))
        {
            return Some((start, end));
        }
        from = start + 1;
    }
}

/// The shared credential field-name predicate used for JSON member names and
/// `key=value` / `key: value` assignments. Spelling variants (`api-key`,
/// `api_key`, `apiKey`) are equivalent. Returns the placeholder kind.
pub(super) fn credential_field(name: &str, group: Group) -> Option<&'static str> {
    let normalized = normalized_field(name)?;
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

/// A field name reduced to its lowercase ASCII letters and digits, or `None`
/// when it is not a field name (1-128 bytes of ASCII letters, digits, `_-.`).
pub(super) fn normalized_field(name: &str) -> Option<String> {
    if name.is_empty()
        || name.len() > 128
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return None;
    }
    Some(
        name.bytes()
            .filter(u8::is_ascii_alphanumeric)
            .map(|byte| char::from(byte.to_ascii_lowercase()))
            .collect(),
    )
}

/// Severity of credential-like content found in a skill package.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CredentialSeverity {
    Clean,
    PlaceholderOnly,
    Confirmed,
}

/// A format rule replaces the whole match (`group == 0`) or only one capture
/// group, keeping a non-secret prefix such as `Bearer `.
struct FormatRule {
    kind: &'static str,
    re: Regex,
    group: usize,
    high_confidence: bool,
}

struct Rules {
    format: Vec<FormatRule>,
    format_set: RegexSet,
    full_only: Vec<FormatRule>,
    full_only_set: RegexSet,
    assignment: Regex,
    env: Regex,
}

static RULES: LazyLock<Rules> = LazyLock::new(|| {
    let mut format_sources = Vec::new();
    let mut full_only_sources = Vec::new();
    let rule = |sources: &mut Vec<String>, kind, source: &str, group, high_confidence| {
        sources.push(source.to_owned());
        FormatRule {
            kind,
            re: Regex::new(source)
                .unwrap_or_else(|error| panic!("redaction pattern `{kind}` is invalid: {error}")),
            group,
            high_confidence,
        }
    };
    // A line break inside a PEM body may be literal or still escaped.
    const BREAK: &str = r"[ \t]*(?:\r?\n|\\r\\n|\\n)[ \t]*";
    let format = vec![
        // A PEM private key up to its END line, or to the end of the
        // base64 body when the block is truncated. Legacy encrypted keys
        // carry `Proc-Type:` and `DEK-Info:` header lines.
        rule(
            &mut format_sources,
            "private_key",
            &format!(
                r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----(?:{BREAK}(?:Proc-Type|DEK-Info):[^\r\n\\]*)*(?:[A-Za-z0-9+/=]+|{BREAK})*(?:-----END [A-Z0-9 ]*PRIVATE KEY-----)?"
            ),
            0,
            true,
        ),
        // The tail of a key whose BEGIN line is in another fragment.
        rule(
            &mut format_sources,
            "private_key",
            &format!(r"(?:[A-Za-z0-9+/=]+{BREAK})*-----END [A-Z0-9 ]*PRIVATE KEY-----"),
            0,
            true,
        ),
        // Base64-encoded private keys (kubeconfig `client-key-data`, ...).
        // Only private-key headers match, never public certificates.
        rule(
            &mut format_sources,
            "private_key",
            r"(?:LS0tLS1CRUdJTiBQUklWQVRFIEtFWS0tLS0t|LS0tLS1CRUdJTiBSU0EgUFJJVkFURSBLRVktLS0t|LS0tLS1CRUdJTiBFQyBQUklWQVRFIEtFWS0tLS0t|LS0tLS1CRUdJTiBEU0EgUFJJVkFURSBLRVktLS0t|LS0tLS1CRUdJTiBPUEVOU1NIIFBSSVZBVEUgS0VZLS0t|LS0tLS1CRUdJTiBFTkNSWVBURUQgUFJJVkFURSBLRVktLS0t)[A-Za-z0-9+/=]*",
            0,
            true,
        ),
        rule(
            &mut format_sources,
            "aws_access_key",
            r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
            0,
            true,
        ),
        rule(
            &mut format_sources,
            "gcp_api_key",
            r"\bAIza[0-9A-Za-z_\-]{35}\b",
            0,
            true,
        ),
        rule(
            &mut format_sources,
            "google_oauth_token",
            r"\bya29\.[0-9A-Za-z_\-]{20,}",
            0,
            true,
        ),
        rule(
            &mut format_sources,
            "github_token",
            r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})",
            0,
            true,
        ),
        rule(
            &mut format_sources,
            "gitlab_token",
            r"\bglpat-[A-Za-z0-9_\-]{20,}",
            0,
            true,
        ),
        rule(
            &mut format_sources,
            "slack_token",
            r"\bxox[baprs]-[A-Za-z0-9\-]{10,}",
            0,
            true,
        ),
        rule(
            &mut format_sources,
            "stripe_key",
            r"\b(?:sk|rk)_(?:live|test)_[A-Za-z0-9]{10,}",
            0,
            true,
        ),
        rule(
            &mut format_sources,
            "api_key",
            r"\bsk-(?:proj-|ant-)?[A-Za-z0-9_\-]{20,}",
            0,
            true,
        ),
        rule(
            &mut format_sources,
            "manager_api_token",
            r"\bladm_[0-9a-f]{32}\b",
            0,
            true,
        ),
        rule(
            &mut format_sources,
            "bearer",
            r"(?i)\bbearer\s+([A-Za-z0-9\-._~+/=]{8,})",
            1,
            false,
        ),
        rule(
            &mut format_sources,
            "basic_auth",
            r"(?i)\bbasic[ \t]+([A-Za-z0-9+/=]{8,})",
            1,
            false,
        ),
        rule(
            &mut format_sources,
            "jwt",
            r"\beyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}",
            0,
            true,
        ),
        rule(
            &mut format_sources,
            "cookie",
            r#"(?i)\b(?:set-)?cookie:[ \t]*([^\s"\\<][^\r\n"\\]*)"#,
            1,
            false,
        ),
        rule(
            &mut format_sources,
            "url_password",
            r#"\b[A-Za-z][A-Za-z0-9+.\-]*://[^\s/:@<>"'\\]+:([^\s/@<>"'\\]+)@"#,
            1,
            false,
        ),
    ];
    let full_only = vec![
        // Keep `C:\Users\`, hide the account name segment.
        rule(
            &mut full_only_sources,
            "windows_user_dir",
            r#"(?i)[A-Z]:\\Users\\([^\\/:*?"<>|\r\n]+)"#,
            1,
            false,
        ),
        rule(
            &mut full_only_sources,
            "ssh_key_path",
            r"(?i)[\w./\\~-]*[\\/]\.ssh[\\/]id_[a-z0-9_]+",
            0,
            false,
        ),
    ];
    let format_set = RegexSet::new(&format_sources).expect("static redaction format set");
    let full_only_set = RegexSet::new(&full_only_sources).expect("static redaction full_only set");
    Rules {
        format,
        format_set,
        full_only,
        full_only_set,
        // A field name (bare, single- or double-quoted) and its separator; the
        // value is located by `value_span`.
        assignment: Regex::new(
            r#"(?:"([A-Za-z0-9_.\-]+)"|'([A-Za-z0-9_.\-]+)'|([A-Za-z0-9_.\-]+))[ \t]*(?::=|[=:])[ \t]*"#,
        )
        .expect("static assignment pattern"),
        // `.env` / `export` lines whose variable name marks a credential.
        env: Regex::new(
            r"(?mi)^[ \t]*(?:export[ \t]+)?((?:[A-Z_][A-Z0-9_]*)?(?:SECRET|TOKEN|PASSWORD|PASSWD|API_KEY|ACCESS_KEY|PRIVATE_KEY|CREDENTIAL)[A-Z0-9_]*)=",
        )
        .expect("static env pattern"),
    }
});

/// How one line of output relates to a PEM private key block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivateKeyLine {
    /// Opens a block that this line does not close.
    Begin,
    /// Closes a block.
    End,
    /// Can be inside a block: base64, a legacy header or blank.
    Body,
    /// Anything else, which a block never contains.
    Other,
}

static PRIVATE_KEY_BEGIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----").expect("static PEM begin pattern")
});
static PRIVATE_KEY_END: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-----END [A-Z0-9 ]*PRIVATE KEY-----").expect("static PEM end pattern")
});
static PRIVATE_KEY_BODY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[ \t]*(?:[A-Za-z0-9+/=]+|(?:Proc-Type|DEK-Info):.*)?[ \t]*$")
        .expect("static PEM body pattern")
});

/// Classify one line (without its line break) against the PEM private key
/// rule, for a reader that sees a block one line at a time.
pub fn private_key_line(line: &str) -> PrivateKeyLine {
    let line = line.trim_end_matches(['\r', '\n']);
    if let Some(begin) = PRIVATE_KEY_BEGIN.find(line) {
        return if PRIVATE_KEY_END.is_match(&line[begin.end()..]) {
            PrivateKeyLine::Other
        } else {
            PrivateKeyLine::Begin
        };
    }
    if PRIVATE_KEY_END.is_match(line) {
        PrivateKeyLine::End
    } else if PRIVATE_KEY_BODY.is_match(line) {
        PrivateKeyLine::Body
    } else {
        PrivateKeyLine::Other
    }
}

/// Formats recognizable without a field name. Member names run only these.
pub(super) fn format_rules<'a>(text: &'a str, kinds: &mut Vec<&'static str>) -> Cow<'a, str> {
    let mut output = Cow::Borrowed(text);
    if text.is_ascii() {
        for index in RULES.format_set.matches(text) {
            apply(&mut output, &RULES.format[index], kinds);
        }
    } else {
        // Unicode word boundaries force the combined set onto a slow path.
        // Individual regexes can use their own literal prefilters. Match the
        // original input and apply in declaration order, just like RegexSet.
        for rule in &RULES.format {
            if rule.re.is_match(text) {
                apply(&mut output, rule, kinds);
            }
        }
    }
    output
}

/// Every rule of `group` over plain text. The built-in rules run first; the
/// custom field names extend the assignment pass and the custom formats run
/// last, so they never narrow what the built-in rules hide.
pub(super) fn plain_text<'a>(
    text: &'a str,
    group: Group,
    custom: &CustomRules,
    kinds: &mut Vec<&'static str>,
) -> Cow<'a, str> {
    let mut text = format_rules(text, kinds);
    let env = assignments(&text, &RULES.env, group, true, custom, kinds);
    if let Some(changed) = env {
        text = Cow::Owned(changed);
    }
    let assigned = assignments(&text, &RULES.assignment, group, false, custom, kinds);
    if let Some(changed) = assigned {
        text = Cow::Owned(changed);
    }
    if group == Group::Full {
        let matched: Vec<usize> = RULES.full_only_set.matches(&text).into_iter().collect();
        for index in matched {
            apply(&mut text, &RULES.full_only[index], kinds);
        }
    }
    custom.apply_formats(text)
}

/// A recognized credential value at its byte range in the scanned text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Hit {
    pub start: usize,
    pub end: usize,
    pub kind: String,
}

/// Every `Secrets` rule hit in `text`, offset by `base`. Unlike
/// [`plain_text`], each rule matches the original text independently, so hits
/// may nest or cross; the caller resolves them. `text` holds no placeholder or
/// input marker. `formats_only` runs only the format rules, as for member
/// names.
pub(super) fn segment_hits(
    text: &str,
    base: usize,
    custom: &CustomRules,
    formats_only: bool,
    hits: &mut Vec<Hit>,
) {
    let mut push = |start: usize, end: usize, kind: &str| {
        if start < end {
            hits.push(Hit {
                start: base + start,
                end: base + end,
                kind: kind.to_owned(),
            });
        }
    };
    for index in RULES.format_set.matches(text) {
        let rule = &RULES.format[index];
        for captures in rule.re.captures_iter(text) {
            if let Some(target) = captures.get(rule.group) {
                push(target.start(), target.end(), rule.kind);
            }
        }
    }
    if !formats_only {
        for (names, env) in [(&RULES.env, true), (&RULES.assignment, false)] {
            for captures in names.captures_iter(text) {
                let (Some(whole), Some(name)) = (
                    captures.get(0),
                    (1..=3).find_map(|index| captures.get(index)),
                ) else {
                    continue;
                };
                let Some((start, end)) = value_span(text, whole.end(), env) else {
                    continue;
                };
                let kind = match credential_field(name.as_str(), Group::Secrets) {
                    Some(kind) => kind,
                    None if env => "credential",
                    None => match custom.field_kind(name.as_str(), end - start) {
                        Some(kind) => kind,
                        None => continue,
                    },
                };
                push(start, end, kind);
            }
        }
    }
    for (start, end, kind) in custom.pattern_hits(text) {
        push(start, end, kind);
    }
}

pub(super) fn classify_plain_text(text: &str, formats_only: bool) -> CredentialSeverity {
    let mut severity = CredentialSeverity::Clean;
    for index in RULES.format_set.matches(text) {
        let rule = &RULES.format[index];
        for captures in rule.re.captures_iter(text) {
            let Some(target) = captures.get(rule.group) else {
                continue;
            };
            let matched = target.as_str();
            if is_placeholder(matched) {
                continue;
            }
            if rule.high_confidence {
                return CredentialSeverity::Confirmed;
            }
            severity = severity.max(classify_value(matched));
            if severity == CredentialSeverity::Confirmed {
                return CredentialSeverity::Confirmed;
            }
        }
    }
    if formats_only {
        return severity;
    }
    for (names, env) in [(&RULES.env, true), (&RULES.assignment, false)] {
        for captures in names.captures_iter(text) {
            let (Some(whole), Some(name)) = (
                captures.get(0),
                (1..=3).find_map(|index| captures.get(index)),
            ) else {
                continue;
            };
            if opens_placeholder(text, whole.start()) {
                continue;
            }
            let Some((start, end)) = value_span(text, whole.end(), env) else {
                continue;
            };
            if credential_field(name.as_str(), Group::Secrets).is_none() && !env {
                continue;
            }
            let value = &text[start..end];
            if value.is_empty() || is_placeholder(value) {
                continue;
            }
            severity = severity.max(classify_value(value));
            if severity == CredentialSeverity::Confirmed {
                return CredentialSeverity::Confirmed;
            }
        }
    }
    severity
}

pub(super) fn classify_value(value: &str) -> CredentialSeverity {
    let trimmed = value.trim();
    if trimmed.is_empty() || is_placeholder(trimmed) {
        return CredentialSeverity::Clean;
    }
    if RULES
        .format
        .iter()
        .any(|rule| rule.high_confidence && rule.re.is_match(trimmed))
    {
        return CredentialSeverity::Confirmed;
    }
    if is_likely_placeholder(trimmed) {
        CredentialSeverity::PlaceholderOnly
    } else {
        CredentialSeverity::Confirmed
    }
}

fn is_likely_placeholder(value: &str) -> bool {
    let trimmed = value.trim().trim_matches(|c| matches!(c, '"' | '\'' | '`'));
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.starts_with('$')
        || (trimmed.starts_with('<') && trimmed.ends_with('>'))
        || (trimmed.starts_with("{{") && trimmed.ends_with("}}"))
        || (trimmed.starts_with('[') && trimmed.ends_with(']'))
        || (trimmed.starts_with('%') && trimmed.ends_with('%') && trimmed.len() >= 3)
    {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("process.env.")
        || lower.starts_with("os.environ")
        || lower.starts_with("os.getenv")
        || lower.starts_with("env.")
    {
        return true;
    }
    if matches!(
        lower.as_str(),
        "secret"
            | "password"
            | "passwd"
            | "pass"
            | "pwd"
            | "token"
            | "api_key"
            | "api-key"
            | "apikey"
            | "auth"
            | "changeme"
            | "change_me"
            | "change-me"
            | "placeholder"
            | "example"
            | "sample"
            | "dummy"
            | "fake"
            | "mock"
            | "test"
            | "todo"
            | "redacted"
            | "none"
            | "null"
            | "empty"
            | "secret123"
            | "pass123"
            | "password123"
            | "admin"
            | "root"
            | "foo"
            | "bar"
            | "baz"
            | "foobar"
            | "abc123"
            | "123456"
            | "12345678"
            | "000000"
            | "111111"
            | "localhost"
    ) {
        return true;
    }
    const MARKERS: &[&str] = &[
        "your-",
        "your_",
        "your ",
        "my-",
        "my_",
        "example",
        "placeholder",
        "changeme",
        "change-me",
        "change_me",
        "replace-me",
        "replace_me",
        "replace-with",
        "replace_with",
        "insert-",
        "insert_",
        "dummy",
        "sample",
        "mock",
        "fake",
        "test-",
        "test_",
        "-here",
        "_here",
        "redacted",
    ];
    if MARKERS.iter().any(|marker| lower.contains(marker)) {
        return true;
    }
    // Repeated mask characters such as `xxx`, `***`, `---`, `...` or `xxx-yyy`.
    if let Some(first) = lower.bytes().next()
        && matches!(first, b'x' | b'*' | b'-' | b'.' | b'_')
        && lower.len() >= 3
        && lower
            .bytes()
            .all(|byte| byte == first || matches!(byte, b'-' | b'_' | b'.'))
    {
        return true;
    }
    false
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
/// credential and an unquoted value runs to the next whitespace. Otherwise a
/// name that no built-in field matches may still be a custom field.
fn assignments(
    text: &str,
    names: &Regex,
    group: Group,
    env: bool,
    custom: &CustomRules,
    kinds: &mut Vec<&'static str>,
) -> Option<String> {
    let mut out = String::new();
    let mut last = 0;
    for captures in names.captures_iter(text) {
        let whole = captures.get(0)?;
        if whole.start() < last || opens_placeholder(text, whole.start()) {
            continue;
        }
        let Some(name) = (1..=3).find_map(|index| captures.get(index)) else {
            continue;
        };
        let builtin = match (credential_field(name.as_str(), group), env) {
            (Some(kind), _) => Some(kind),
            (None, true) => Some("credential"),
            (None, false) if custom.fields_empty() => continue,
            (None, false) => None,
        };
        let Some((start, end)) = value_span(text, whole.end(), env) else {
            continue;
        };
        if start == end || is_placeholder(&text[start..end]) {
            continue;
        }
        let replacement = match builtin {
            Some(kind) => {
                kinds.push(kind);
                Cow::Owned(placeholder(kind))
            }
            None => match custom.field_placeholder(name.as_str(), end - start) {
                Some(custom) => Cow::Borrowed(custom),
                None => continue,
            },
        };
        out.push_str(&text[last..start]);
        out.push_str(&replacement);
        last = end;
    }
    (last != 0).then(|| {
        out.push_str(&text[last..]);
        out
    })
}

/// The byte range of an assigned value starting at `start`: the inside of a
/// quoted value, or an unquoted run. An unterminated quote hides the rest of
/// its line. An unquoted run continues across complete placeholders, so text
/// around a placeholder left by a format rule is part of the same value.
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
        b'<' if placeholder_end(text, start).is_none() => None,
        b'{' | b'[' => None,
        byte if byte.is_ascii_whitespace() => None,
        _ => {
            let stop = |c: char| {
                c.is_whitespace()
                    || (!env && matches!(c, ';' | ',' | '"' | '\'' | '<' | '&' | '}' | ']'))
            };
            let mut index = start;
            let end = loop {
                let Some(offset) = text[index..].find(stop) else {
                    break text.len();
                };
                let at = index + offset;
                match placeholder_end(text, at) {
                    Some(after) => index = after,
                    None => break at,
                }
            };
            Some((start, end))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_format_scan_matches_the_original_set_including_kind_order() {
        let corpus = [
            "LS0tLS1CRUdJTiBQUklWQVRFIEtFWS0tLS0t",
            "no credentials",
            "计算器 × 67 结果",
            "-----BEGIN PRIVATE KEY-----\\nAAAB\\n-----END PRIVATE KEY-----",
            "AKIA1234567890ABCDEF",
            "AIza01234567890123456789012345678901234",
            "ya29.01234567890123456789",
            "ghp_01234567890123456789",
            "glpat-01234567890123456789",
            "xoxb-0123456789",
            "sk_test_0123456789",
            "sk-proj-01234567890123456789",
            "ladm_012345678901234567890123456789ab",
            "Bearer abcdefghi",
            "Basic ABCDEFGH",
            "eyJ01234567.ABCDEFGH.abcdefgh",
            "Cookie: a=0123456789",
            "https://name:example@example.invalid",
            "<redacted:credential> <secret:abcdefghijklmnop> <secret:in1>",
        ];
        let mut covered = std::collections::BTreeSet::new();
        for value in corpus
            .iter()
            .copied()
            .chain(std::iter::once(corpus.join(" ").as_str()))
        {
            for input in [
                value.to_owned(),
                format!("中文 {value} 🧪"),
                format!("界{value}λ"),
                format!("e\u{301}{value}"),
            ] {
                let mut expected = Cow::Borrowed(input.as_str());
                let mut kinds = Vec::new();
                for index in RULES.format_set.matches(&input) {
                    if !input.is_ascii() {
                        covered.insert(index);
                    }
                    apply(&mut expected, &RULES.format[index], &mut kinds);
                }
                let mut actual_kinds = Vec::new();
                let actual = format_rules(&input, &mut actual_kinds);
                assert_eq!(actual, expected);
                assert_eq!(actual_kinds, kinds);
            }
        }
        assert_eq!(covered.len(), RULES.format.len());
    }
}
