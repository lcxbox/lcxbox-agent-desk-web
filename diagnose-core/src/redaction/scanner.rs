//! JSON string-span scanner.
//!
//! A text that starts with a JSON value is lexed (never parsed into a
//! `serde_json::Value`): each string literal is decoded and processed on its
//! own, so a rule can never cross a string boundary or rewrite structure.
//! Only literals whose content changes are re-escaped and written back; all
//! other bytes, including duplicate members, stay exactly as they were.

use std::borrow::Cow;

use super::custom::CustomRules;
use super::rules::{self, Group};

/// Encoded JSON nested deeper than this inside strings is read as plain text.
const MAX_STRING_DEPTH: u8 = 16;

pub(super) fn redact<'a>(
    text: &'a str,
    group: Group,
    custom: &CustomRules,
    kinds: &mut Vec<&'static str>,
) -> Cow<'a, str> {
    redact_at(text, group, custom, 0, kinds)
}

fn redact_at<'a>(
    text: &'a str,
    group: Group,
    custom: &CustomRules,
    depth: u8,
    kinds: &mut Vec<&'static str>,
) -> Cow<'a, str> {
    let start = text.len() - text.trim_start_matches(is_json_space).len();
    if depth < MAX_STRING_DEPTH
        && matches!(text.as_bytes().get(start), Some(b'{' | b'['))
        && let Ok((end, tokens)) = lex(text, start)
    {
        let value = rewrite(&text[..end], &tokens, group, custom, depth, kinds);
        let rest = rules::plain_text(&text[end..], group, custom, kinds);
        return match (value, rest) {
            (Cow::Borrowed(_), Cow::Borrowed(_)) => Cow::Borrowed(text),
            (value, rest) => Cow::Owned(value.into_owned() + &rest),
        };
    }
    rules::plain_text(text, group, custom, kinds)
}

/// Whether a text that opens a JSON record holds the whole record yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonRecord {
    /// The record ends at this byte offset.
    Complete(usize),
    /// Valid so far, but the text ends before the record closes.
    Incomplete,
    /// Not a JSON object or array.
    Invalid,
}

/// Judge `text` as one JSON object or array starting after leading JSON
/// whitespace, with the lexer [`redact`] uses.
pub fn json_record(text: &str) -> JsonRecord {
    let start = text.len() - text.trim_start_matches(is_json_space).len();
    if !matches!(text.as_bytes().get(start), Some(b'{' | b'[')) {
        return JsonRecord::Invalid;
    }
    match lex(text, start) {
        Ok((end, _)) => JsonRecord::Complete(end),
        Err(Stop::Incomplete) => JsonRecord::Incomplete,
        Err(Stop::Invalid) => JsonRecord::Invalid,
    }
}

/// Finds where a JSON record too long to keep ends, without keeping it: only
/// the nesting depth and the string state carry over between pieces.
#[derive(Debug, Clone, Default)]
pub struct JsonRecordSkip {
    depth: usize,
    opened: bool,
    in_string: bool,
    escaped: bool,
}

impl JsonRecordSkip {
    /// Read the next piece of the record (the first piece starts with it).
    /// Returns the offset in `piece` just after the record's closing bracket,
    /// or `None` while the record is still open.
    pub fn feed(&mut self, piece: &[u8]) -> Option<usize> {
        for (index, byte) in piece.iter().enumerate() {
            if self.in_string {
                match (self.escaped, byte) {
                    (true, _) => self.escaped = false,
                    (false, b'\\') => self.escaped = true,
                    (false, b'"') => self.in_string = false,
                    _ => {}
                }
                continue;
            }
            match byte {
                b'"' => self.in_string = true,
                b'{' | b'[' => {
                    self.opened = true;
                    self.depth += 1;
                }
                b'}' | b']' if self.opened => {
                    self.depth = self.depth.saturating_sub(1);
                    if self.depth == 0 {
                        return Some(index + 1);
                    }
                }
                _ => {}
            }
        }
        None
    }
}

fn is_json_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

enum Role {
    Key,
    /// A string value; `member` is the index of its member-name token.
    Value {
        member: Option<usize>,
    },
    /// A number or `true`/`false`; `null` never carries a secret.
    Scalar {
        member: Option<usize>,
    },
}

/// One string literal or scalar: its byte span (quotes included) and, for a
/// string, its decoded content.
struct Token<'a> {
    start: usize,
    end: usize,
    decoded: Cow<'a, str>,
    role: Role,
}

enum Frame {
    /// The index of the current member-name token.
    Object(Option<usize>),
    Array,
}

/// Why [`lex`] found no complete value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// The text ended while the value was still open and valid so far.
    Incomplete,
    /// The text is not JSON.
    Invalid,
}

/// The byte at `pos`, or [`Stop::Incomplete`] at the end of the text.
fn byte_at(bytes: &[u8], pos: usize) -> Result<u8, Stop> {
    bytes.get(pos).copied().ok_or(Stop::Incomplete)
}

/// Lex one complete JSON value starting at `start`. Returns its end offset and
/// its string/scalar tokens, or why the prefix is not a complete value.
fn lex(text: &str, start: usize) -> Result<(usize, Vec<Token<'_>>), Stop> {
    /// `first` allows the closing bracket of an empty container.
    enum Expect {
        Value { first: bool },
        Key { first: bool },
        After,
    }
    let bytes = text.as_bytes();
    let mut tokens = Vec::new();
    let mut stack = Vec::new();
    let mut expect = Expect::Value { first: false };
    let mut pos = start;
    loop {
        while bytes
            .get(pos)
            .is_some_and(|byte| is_json_space(char::from(*byte)))
        {
            pos += 1;
        }
        match expect {
            Expect::Value { first } => {
                let member = match stack.last() {
                    Some(Frame::Object(member)) => *member,
                    _ => None,
                };
                match byte_at(bytes, pos)? {
                    b'{' => {
                        pos += 1;
                        stack.push(Frame::Object(None));
                        expect = Expect::Key { first: true };
                    }
                    b'[' => {
                        pos += 1;
                        stack.push(Frame::Array);
                        expect = Expect::Value { first: true };
                    }
                    b']' if first => {
                        pos += 1;
                        stack.pop();
                        expect = Expect::After;
                    }
                    b'"' => {
                        let (end, decoded) = lex_string(text, pos)?;
                        tokens.push(Token {
                            start: pos,
                            end,
                            decoded,
                            role: Role::Value { member },
                        });
                        pos = end;
                        expect = Expect::After;
                    }
                    _ => {
                        let (end, null) = lex_scalar(bytes, pos)?;
                        if !null {
                            tokens.push(Token {
                                start: pos,
                                end,
                                decoded: Cow::Borrowed(""),
                                role: Role::Scalar { member },
                            });
                        }
                        pos = end;
                        expect = Expect::After;
                    }
                }
            }
            Expect::Key { first } => match byte_at(bytes, pos)? {
                b'}' if first => {
                    pos += 1;
                    stack.pop();
                    expect = Expect::After;
                }
                b'"' => {
                    let (end, decoded) = lex_string(text, pos)?;
                    if let Some(Frame::Object(member)) = stack.last_mut() {
                        *member = Some(tokens.len());
                    }
                    tokens.push(Token {
                        start: pos,
                        end,
                        decoded,
                        role: Role::Key,
                    });
                    pos = end;
                    while bytes
                        .get(pos)
                        .is_some_and(|byte| is_json_space(char::from(*byte)))
                    {
                        pos += 1;
                    }
                    if byte_at(bytes, pos)? != b':' {
                        return Err(Stop::Invalid);
                    }
                    pos += 1;
                    expect = Expect::Value { first: false };
                }
                _ => return Err(Stop::Invalid),
            },
            Expect::After => {
                let Some(frame) = stack.last() else {
                    return Ok((pos, tokens));
                };
                match (byte_at(bytes, pos)?, frame) {
                    (b',', Frame::Object(_)) => expect = Expect::Key { first: false },
                    (b',', Frame::Array) => expect = Expect::Value { first: false },
                    (b'}', Frame::Object(_)) | (b']', Frame::Array) => {
                        stack.pop();
                    }
                    _ => return Err(Stop::Invalid),
                }
                pos += 1;
            }
        }
    }
}

/// Lex and decode the string literal opening at `start`; returns the offset
/// after its closing quote.
fn lex_string(text: &str, start: usize) -> Result<(usize, Cow<'_, str>), Stop> {
    let bytes = text.as_bytes();
    let mut index = start + 1;
    let mut run = index;
    let mut owned: Option<String> = None;
    loop {
        match byte_at(bytes, index)? {
            b'"' => {
                let decoded = match owned {
                    None => Cow::Borrowed(&text[start + 1..index]),
                    Some(mut decoded) => {
                        decoded.push_str(&text[run..index]);
                        Cow::Owned(decoded)
                    }
                };
                return Ok((index + 1, decoded));
            }
            b'\\' => {
                let decoded = owned.get_or_insert_with(String::new);
                decoded.push_str(&text[run..index]);
                let escape = byte_at(bytes, index + 1)?;
                index += 2;
                decoded.push(match escape {
                    b'"' => '"',
                    b'\\' => '\\',
                    b'/' => '/',
                    b'b' => '\u{8}',
                    b'f' => '\u{c}',
                    b'n' => '\n',
                    b'r' => '\r',
                    b't' => '\t',
                    b'u' => {
                        let high = escape_hex4(bytes, index)?;
                        index += 4;
                        if (0xD800..0xDC00).contains(&high) {
                            if byte_at(bytes, index)? != b'\\' || byte_at(bytes, index + 1)? != b'u'
                            {
                                return Err(Stop::Invalid);
                            }
                            let low = escape_hex4(bytes, index + 2)?;
                            if !(0xDC00..0xE000).contains(&low) {
                                return Err(Stop::Invalid);
                            }
                            index += 6;
                            char::from_u32(0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00))
                                .ok_or(Stop::Invalid)?
                        } else {
                            char::from_u32(high).ok_or(Stop::Invalid)?
                        }
                    }
                    _ => return Err(Stop::Invalid),
                });
                run = index;
            }
            byte if byte < 0x20 => return Err(Stop::Invalid),
            _ => index += 1,
        }
    }
}

/// The four hex digits of a `\\u` escape at `start`.
fn escape_hex4(bytes: &[u8], start: usize) -> Result<u32, Stop> {
    if bytes.len() < start + 4 {
        return Err(Stop::Incomplete);
    }
    hex4(bytes, start).ok_or(Stop::Invalid)
}

fn hex4(bytes: &[u8], start: usize) -> Option<u32> {
    let digits = std::str::from_utf8(bytes.get(start..start + 4)?).ok()?;
    if !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(digits, 16).ok()
}

/// Lex a number or literal; the flag is set for `null`.
fn lex_scalar(bytes: &[u8], start: usize) -> Result<(usize, bool), Stop> {
    let rest = &bytes[start..];
    for (literal, null) in [(&b"true"[..], false), (b"false", false), (b"null", true)] {
        if rest.starts_with(literal) {
            return Ok((start + literal.len(), null));
        }
        if !rest.is_empty() && literal.starts_with(rest) {
            return Err(Stop::Incomplete);
        }
    }
    let digits = |mut index: usize| -> Result<usize, Stop> {
        let first = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if index > first {
            Ok(index)
        } else if index == bytes.len() {
            Err(Stop::Incomplete)
        } else {
            Err(Stop::Invalid)
        }
    };
    let mut index = start;
    if bytes.get(index) == Some(&b'-') {
        index += 1;
    }
    index = match byte_at(bytes, index)? {
        b'0' => index + 1,
        b'1'..=b'9' => digits(index)?,
        _ => return Err(Stop::Invalid),
    };
    if bytes.get(index) == Some(&b'.') {
        index = digits(index + 1)?;
    }
    if matches!(bytes.get(index), Some(b'e' | b'E')) {
        index += 1;
        if matches!(bytes.get(index), Some(b'+' | b'-')) {
            index += 1;
        }
        index = digits(index)?;
    }
    Ok((index, false))
}

/// Write back only the literals whose content changes. A member value is
/// replaced whole when its name is a built-in credential field, or a custom
/// field and the value is long enough; member names run the format rules.
fn rewrite<'a>(
    value: &'a str,
    tokens: &[Token<'_>],
    group: Group,
    custom: &CustomRules,
    depth: u8,
    kinds: &mut Vec<&'static str>,
) -> Cow<'a, str> {
    let mut out = String::new();
    let mut last = 0;
    for token in tokens {
        let name = |member: Option<usize>| member.map(|index| tokens[index].decoded.as_ref());
        let builtin = |member| name(member).and_then(|name| rules::credential_field(name, group));
        let custom_field =
            |member, bytes| name(member).and_then(|name| custom.field_placeholder(name, bytes));
        let replacement = match token.role {
            Role::Key => match custom.apply_formats(rules::format_rules(&token.decoded, kinds)) {
                Cow::Owned(changed) => Some(changed),
                Cow::Borrowed(_) => None,
            },
            Role::Value { member } => match builtin(member) {
                Some(kind) => (!token.decoded.is_empty() && !rules::is_placeholder(&token.decoded))
                    .then(|| {
                        kinds.push(kind);
                        rules::placeholder(kind)
                    }),
                None => match custom_field(member, token.decoded.len())
                    .filter(|_| !rules::is_placeholder(&token.decoded))
                {
                    Some(placeholder) => Some(placeholder.to_owned()),
                    None => match redact_at(&token.decoded, group, custom, depth + 1, kinds) {
                        Cow::Owned(changed) => Some(changed),
                        Cow::Borrowed(_) => None,
                    },
                },
            },
            Role::Scalar { member } => match builtin(member) {
                Some(kind) => {
                    kinds.push(kind);
                    Some(rules::placeholder(kind))
                }
                None => custom_field(member, token.end - token.start).map(str::to_owned),
            },
        };
        if let Some(replacement) = replacement {
            out.push_str(&value[last..token.start]);
            out.push_str(&serde_json::Value::String(replacement).to_string());
            last = token.end;
        }
    }
    if last == 0 {
        return Cow::Borrowed(value);
    }
    out.push_str(&value[last..]);
    Cow::Owned(out)
}

/// Every `Secrets` rule hit in `text` at its original byte range, for turning
/// recognized values of an owner input into secret references. JSON string
/// content is decoded, scanned like [`redact`] does and mapped back to its
/// escaped source; a member value of a credential field is one hit. Complete
/// placeholders and input markers split the scan, so no hit covers one.
pub(super) fn hits(text: &str, custom: &CustomRules) -> Vec<rules::Hit> {
    let mut hits = Vec::new();
    hits_at(text, custom, 0, &mut hits);
    hits
}

fn hits_at(text: &str, custom: &CustomRules, depth: u8, hits: &mut Vec<rules::Hit>) {
    let start = text.len() - text.trim_start_matches(is_json_space).len();
    if depth < MAX_STRING_DEPTH
        && matches!(text.as_bytes().get(start), Some(b'{' | b'['))
        && let Ok((end, tokens)) = lex(text, start)
    {
        json_hits(text, &tokens, custom, depth, hits);
        plain_hits(&text[end..], end, custom, false, hits);
        return;
    }
    plain_hits(text, 0, custom, false, hits);
}

/// Scan the text between protected spans, offset by `base`.
fn plain_hits(
    text: &str,
    base: usize,
    custom: &CustomRules,
    formats_only: bool,
    hits: &mut Vec<rules::Hit>,
) {
    let mut from = 0;
    loop {
        let protected = rules::next_protected(text, from);
        let end = protected.map_or(text.len(), |(start, _)| start);
        if from < end {
            rules::segment_hits(&text[from..end], base + from, custom, formats_only, hits);
        }
        match protected {
            Some((_, after)) => from = after,
            None => break,
        }
    }
}

fn json_hits(
    text: &str,
    tokens: &[Token<'_>],
    custom: &CustomRules,
    depth: u8,
    hits: &mut Vec<rules::Hit>,
) {
    let field_kind = |member: Option<usize>, bytes: usize| {
        let name = tokens[member?].decoded.as_ref();
        rules::credential_field(name, Group::Secrets)
            .or_else(|| custom.field_kind(name, bytes))
            .map(str::to_owned)
    };
    for token in tokens {
        match token.role {
            Role::Key => decoded_hits(text, token, hits, |decoded, inner| {
                plain_hits(decoded, 0, custom, true, inner)
            }),
            Role::Value { member } => {
                let (start, end) = (token.start + 1, token.end - 1);
                if let Some(kind) = field_kind(member, token.decoded.len())
                    && !token.decoded.is_empty()
                    && rules::next_protected(&token.decoded, 0).is_none()
                {
                    hits.push(rules::Hit { start, end, kind });
                    continue;
                }
                decoded_hits(text, token, hits, |decoded, inner| {
                    hits_at(decoded, custom, depth + 1, inner)
                });
            }
            Role::Scalar { member } => {
                if let Some(kind) = field_kind(member, token.end - token.start) {
                    hits.push(rules::Hit {
                        start: token.start,
                        end: token.end,
                        kind,
                    });
                }
            }
        }
    }
}

/// Collect hits in the decoded content of string `token` and map them back to
/// the escaped source. A decoded boundary always falls between whole escape
/// sequences, so a mapped range never splits one.
fn decoded_hits(
    text: &str,
    token: &Token<'_>,
    hits: &mut Vec<rules::Hit>,
    collect: impl FnOnce(&str, &mut Vec<rules::Hit>),
) {
    let mut inner = Vec::new();
    collect(&token.decoded, &mut inner);
    if inner.is_empty() {
        return;
    }
    let content = token.start + 1;
    let offsets = match &token.decoded {
        Cow::Borrowed(_) => None,
        Cow::Owned(_) => Some(decoded_offsets(&text[content..token.end - 1])),
    };
    let map = |at: usize| content + offsets.as_ref().map_or(at, |offsets| offsets[at]);
    hits.extend(inner.into_iter().map(|hit| rules::Hit {
        start: map(hit.start),
        end: map(hit.end),
        kind: hit.kind,
    }));
}

/// For each byte of the decoded content of a lexed string literal, the offset
/// in `raw` (the escaped content) where its character starts, plus one final
/// entry for the end.
fn decoded_offsets(raw: &str) -> Vec<usize> {
    let bytes = raw.as_bytes();
    let mut offsets = Vec::with_capacity(raw.len() + 1);
    let mut index = 0;
    while index < raw.len() {
        let (raw_len, decoded_len, escaped) = if bytes[index] == b'\\' {
            if bytes.get(index + 1) == Some(&b'u') {
                let high = hex4(bytes, index + 2).unwrap_or(0);
                if (0xD800..0xDC00).contains(&high) {
                    (12, 4, true)
                } else {
                    (6, char::from_u32(high).map_or(1, char::len_utf8), true)
                }
            } else {
                (2, 1, true)
            }
        } else {
            let width = raw[index..].chars().next().map_or(1, char::len_utf8);
            (width, width, false)
        };
        offsets.extend((0..decoded_len).map(|byte| if escaped { index } else { index + byte }));
        index += raw_len;
    }
    offsets.push(raw.len());
    offsets
}

/// Classify `text` under `Group::Secrets`, returning the highest credential
/// severity observed across plain text and decoded JSON string values.
pub(super) fn classify(text: &str) -> rules::CredentialSeverity {
    classify_at(text, 0)
}

fn classify_at(text: &str, depth: u8) -> rules::CredentialSeverity {
    let start = text.len() - text.trim_start_matches(is_json_space).len();
    if depth < MAX_STRING_DEPTH
        && matches!(text.as_bytes().get(start), Some(b'{' | b'['))
        && let Ok((end, tokens)) = lex(text, start)
    {
        let json_severity = classify_json(&tokens, depth);
        if json_severity == rules::CredentialSeverity::Confirmed {
            return rules::CredentialSeverity::Confirmed;
        }
        return json_severity.max(classify_plain(&text[end..], false));
    }
    classify_plain(text, false)
}

fn classify_plain(text: &str, formats_only: bool) -> rules::CredentialSeverity {
    let mut from = 0;
    let mut severity = rules::CredentialSeverity::Clean;
    loop {
        let protected = rules::next_protected(text, from);
        let end = protected.map_or(text.len(), |(start, _)| start);
        if from < end {
            severity = severity.max(rules::classify_plain_text(&text[from..end], formats_only));
            if severity == rules::CredentialSeverity::Confirmed {
                return rules::CredentialSeverity::Confirmed;
            }
        }
        match protected {
            Some((_, after)) => from = after,
            None => break,
        }
    }
    severity
}

fn classify_json(tokens: &[Token<'_>], depth: u8) -> rules::CredentialSeverity {
    let mut severity = rules::CredentialSeverity::Clean;
    for token in tokens {
        let token_severity = match token.role {
            Role::Key => classify_plain(&token.decoded, true),
            Role::Value { member } => {
                let builtin = member.and_then(|index| {
                    rules::credential_field(tokens[index].decoded.as_ref(), Group::Secrets)
                });
                if builtin.is_some() {
                    if token.decoded.is_empty() || rules::is_placeholder(&token.decoded) {
                        rules::CredentialSeverity::Clean
                    } else {
                        rules::classify_value(&token.decoded)
                    }
                } else {
                    classify_at(&token.decoded, depth + 1)
                }
            }
            Role::Scalar { member } => {
                let builtin = member.and_then(|index| {
                    rules::credential_field(tokens[index].decoded.as_ref(), Group::Secrets)
                });
                if builtin.is_some() {
                    // Boolean schema examples (e.g. `{"password": true}`) do not carry secrets.
                    rules::CredentialSeverity::Clean
                } else {
                    rules::CredentialSeverity::Clean
                }
            }
        };
        severity = severity.max(token_severity);
        if severity == rules::CredentialSeverity::Confirmed {
            return rules::CredentialSeverity::Confirmed;
        }
    }
    severity
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_record_reports_incomplete_on_truncated_scalars() {
        for truncated in [
            r#"{"a": tr"#,
            r#"{"a": fa"#,
            r#"{"a": nu"#,
            r#"{"a": 1."#,
            r#"{"a": 1e+"#,
            r#"{"a": -"#,
        ] {
            assert_eq!(
                json_record(truncated),
                JsonRecord::Incomplete,
                "{truncated}"
            );
        }
        assert_eq!(json_record(r#"{"a": true}"#), JsonRecord::Complete(11));
        assert_eq!(json_record(r#"{"a": 1.2e+3}"#), JsonRecord::Complete(13));
        assert_eq!(json_record(r#"{"a": 1.x}"#), JsonRecord::Invalid);
    }
}
