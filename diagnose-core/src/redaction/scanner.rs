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
        && let Some((end, tokens)) = lex(text, start)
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

/// Lex one complete JSON value starting at `start`. Returns its end offset and
/// its string/scalar tokens, or `None` when the prefix is not valid JSON.
fn lex(text: &str, start: usize) -> Option<(usize, Vec<Token<'_>>)> {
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
                match *bytes.get(pos)? {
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
            Expect::Key { first } => match *bytes.get(pos)? {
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
                    if bytes.get(pos) != Some(&b':') {
                        return None;
                    }
                    pos += 1;
                    expect = Expect::Value { first: false };
                }
                _ => return None,
            },
            Expect::After => {
                let Some(frame) = stack.last() else {
                    return Some((pos, tokens));
                };
                match (*bytes.get(pos)?, frame) {
                    (b',', Frame::Object(_)) => expect = Expect::Key { first: false },
                    (b',', Frame::Array) => expect = Expect::Value { first: false },
                    (b'}', Frame::Object(_)) | (b']', Frame::Array) => {
                        stack.pop();
                    }
                    _ => return None,
                }
                pos += 1;
            }
        }
    }
}

/// Lex and decode the string literal opening at `start`; returns the offset
/// after its closing quote.
fn lex_string(text: &str, start: usize) -> Option<(usize, Cow<'_, str>)> {
    let bytes = text.as_bytes();
    let mut index = start + 1;
    let mut run = index;
    let mut owned: Option<String> = None;
    loop {
        match *bytes.get(index)? {
            b'"' => {
                let decoded = match owned {
                    None => Cow::Borrowed(&text[start + 1..index]),
                    Some(mut decoded) => {
                        decoded.push_str(&text[run..index]);
                        Cow::Owned(decoded)
                    }
                };
                return Some((index + 1, decoded));
            }
            b'\\' => {
                let decoded = owned.get_or_insert_with(String::new);
                decoded.push_str(&text[run..index]);
                let escape = *bytes.get(index + 1)?;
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
                        let high = hex4(bytes, index)?;
                        index += 4;
                        if (0xD800..0xDC00).contains(&high) {
                            if bytes.get(index..index + 2) != Some(b"\\u") {
                                return None;
                            }
                            let low = hex4(bytes, index + 2)?;
                            if !(0xDC00..0xE000).contains(&low) {
                                return None;
                            }
                            index += 6;
                            char::from_u32(0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00))?
                        } else {
                            char::from_u32(high)?
                        }
                    }
                    _ => return None,
                });
                run = index;
            }
            byte if byte < 0x20 => return None,
            _ => index += 1,
        }
    }
}

fn hex4(bytes: &[u8], start: usize) -> Option<u32> {
    let digits = std::str::from_utf8(bytes.get(start..start + 4)?).ok()?;
    if !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(digits, 16).ok()
}

/// Lex a number or literal; the flag is set for `null`.
fn lex_scalar(bytes: &[u8], start: usize) -> Option<(usize, bool)> {
    for (literal, null) in [(&b"true"[..], false), (b"false", false), (b"null", true)] {
        if bytes[start..].starts_with(literal) {
            return Some((start + literal.len(), null));
        }
    }
    let digits = |mut index: usize| {
        let first = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        (index > first).then_some(index)
    };
    let mut index = start;
    if bytes.get(index) == Some(&b'-') {
        index += 1;
    }
    index = match bytes.get(index)? {
        b'0' => index + 1,
        b'1'..=b'9' => digits(index)?,
        _ => return None,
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
    Some((index, false))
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
