//! Owner-entered secrets and their `<secret:REF>` placeholders.
//!
//! An owner input (a message, or every text answer and follow-up reply of one
//! question answer) is converted once, before anything stores or reviews it:
//! values inserted through `<secret:inN>` markers and credentials the
//! `Secrets` rules recognize become numbered slots. The host derives one
//! reference per slot, stores the values and renders the text with
//! placeholders. Afterwards only placeholders travel; the host freezes the
//! values bound to a conversation as [`KnownSecrets`] for the model egress.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;

use super::custom::CustomRules;
use super::rules::{self, Hit};

pub use super::rules::{SECRET_PREFIX, SECRET_REF_LEN, is_secret_ref};

/// Most secrets one owner input may carry.
pub const MAX_SECRETS_PER_INPUT: usize = 16;
/// Longest secret value in bytes.
pub const MAX_SECRET_VALUE_BYTES: usize = 4096;
/// Shorter values are only replaced where they were inserted or recognized;
/// matching them elsewhere would hit ordinary text.
pub const MIN_EXACT_MATCH_BYTES: usize = 8;
/// Kind of a value inserted through a `<secret:inN>` marker.
pub const INSERTED_KIND: &str = "password";

/// The placeholder of secret `reference`.
pub fn secret_placeholder(reference: &str) -> String {
    format!("{SECRET_PREFIX}{reference}>")
}

/// The references of every complete `<secret:REF>` placeholder in `text`, in
/// order of appearance.
pub fn secret_refs(text: &str) -> Vec<&str> {
    let mut refs = Vec::new();
    let mut from = 0;
    while let Some((start, end)) = rules::next_placeholder(text, from) {
        if let Some(reference) = text[start..end]
            .strip_prefix(SECRET_PREFIX)
            .and_then(|rest| rest.strip_suffix('>'))
        {
            refs.push(reference);
        }
        from = end;
    }
    refs
}

/// Whether `text` carries any `<secret:` text, complete placeholder or not.
pub fn mentions_secret(text: &str) -> bool {
    text.contains(SECRET_PREFIX)
}

/// Whether `text` carries a secret placeholder or a credential the model
/// egress rules recognize. Stored task prompts must carry neither.
pub fn contains_credentials(text: &str, custom: &CustomRules) -> bool {
    mentions_secret(text) || matches!(super::redact_model_text(text, custom), Cow::Owned(_))
}

/// Why an owner input cannot be converted. Nothing is stored for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtractError {
    /// A `<secret:inN>` marker names no supplied input.
    UnknownInput,
    /// A supplied input is not referenced by any marker.
    UnreferencedInput,
    /// A value is empty, longer than [`MAX_SECRET_VALUE_BYTES`] or has NUL.
    InvalidValue,
    /// Two recognized values partially overlap; the owner should insert the
    /// secret explicitly instead.
    OverlappingSecrets,
    /// More than [`MAX_SECRETS_PER_INPUT`] secrets.
    TooManySecrets,
}

/// One distinct secret of an input. `Debug` never prints the value.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretSlot {
    pub kind: String,
    pub value: String,
}

impl fmt::Debug for SecretSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretSlot")
            .field("kind", &self.kind)
            .field("value_bytes", &self.value.len())
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
enum Piece {
    Text(String),
    Slot(usize),
}

/// A converted input: its distinct secrets in order of first appearance and
/// each text part with numbered slots in place of the values.
#[derive(Clone, PartialEq, Eq)]
pub struct UserSecrets {
    pub slots: Vec<SecretSlot>,
    parts: Vec<Vec<Piece>>,
}

impl fmt::Debug for UserSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UserSecrets")
            .field("slots", &self.slots)
            .field("parts", &self.parts.len())
            .finish()
    }
}

impl UserSecrets {
    /// Each text part with slot `i` replaced by `<secret:refs[i]>`. `None`
    /// when `refs` does not have one reference per slot.
    pub fn render<R: AsRef<str>>(&self, refs: &[R]) -> Option<Vec<String>> {
        if refs.len() != self.slots.len() {
            return None;
        }
        Some(
            self.parts
                .iter()
                .map(|pieces| {
                    pieces
                        .iter()
                        .map(|piece| match piece {
                            Piece::Text(text) => Cow::Borrowed(text.as_str()),
                            Piece::Slot(slot) => {
                                Cow::Owned(secret_placeholder(refs[*slot].as_ref()))
                            }
                        })
                        .collect()
                })
                .collect(),
        )
    }
}

/// A located secret: the text part, its byte range and the value source.
#[derive(Debug, Clone)]
struct Span {
    part: usize,
    start: usize,
    end: usize,
    kind: String,
    /// The inserted value for a marker; otherwise the value is the text.
    inserted: Option<usize>,
}

/// Convert one owner input. `parts` share slots: a message is one part, an
/// answer submission passes every text answer and follow-up reply. `inputs`
/// are the values the owner inserted, referenced as `<secret:in1>`... in
/// order. Existing placeholders are never rewritten.
pub fn extract_user_secrets(
    parts: &[&str],
    inputs: &[String],
    custom: &CustomRules,
) -> Result<UserSecrets, ExtractError> {
    if inputs.len() > MAX_SECRETS_PER_INPUT {
        return Err(ExtractError::TooManySecrets);
    }
    if inputs.iter().any(|value| !valid_value(value)) {
        return Err(ExtractError::InvalidValue);
    }
    // Step 1: inserted values at their markers.
    let mut spans = Vec::new();
    let mut referenced = vec![false; inputs.len()];
    for (part, text) in parts.iter().enumerate() {
        let mut from = 0;
        while let Some(offset) = text[from..].find(SECRET_PREFIX) {
            let start = from + offset;
            from = start + 1;
            let Some((end, number)) = rules::input_marker(text, start) else {
                continue;
            };
            let index = number - 1;
            if index >= inputs.len() {
                return Err(ExtractError::UnknownInput);
            }
            referenced[index] = true;
            spans.push(Span {
                part,
                start,
                end,
                kind: INSERTED_KIND.into(),
                inserted: Some(index),
            });
            from = end;
        }
    }
    if referenced.contains(&false) {
        return Err(ExtractError::UnreferencedInput);
    }
    // Step 2: recognized values, resolved together with the markers.
    for (part, text) in parts.iter().enumerate() {
        spans.extend(super::scanner::hits(text, custom).into_iter().map(
            |Hit { start, end, kind }| Span {
                part,
                start,
                end,
                kind,
                inserted: None,
            },
        ));
    }
    let mut spans = resolve(spans)?;
    // Step 4: further occurrences of the values found so far.
    let mut known: Vec<(String, String)> = Vec::new();
    for span in &spans {
        let value = value_of(parts, inputs, span);
        if value.len() >= MIN_EXACT_MATCH_BYTES && !known.iter().any(|(known, _)| known == value) {
            known.push((value.to_owned(), span.kind.clone()));
        }
    }
    for (part, text) in parts.iter().enumerate() {
        let protected = protected_spans(text);
        for (value, kind) in &known {
            for (start, _) in text.match_indices(value.as_str()) {
                let end = start + value.len();
                if protected.iter().any(|&(from, to)| start < to && from < end) {
                    continue;
                }
                spans.push(Span {
                    part,
                    start,
                    end,
                    kind: kind.clone(),
                    inserted: None,
                });
            }
        }
    }
    let spans = resolve(spans)?;
    // Step 3: one slot per distinct value, in order of first appearance.
    let mut slots: Vec<SecretSlot> = Vec::new();
    let mut pieces: Vec<Vec<Piece>> = parts.iter().map(|_| Vec::new()).collect();
    let mut copied = vec![0; parts.len()];
    for span in &spans {
        let value = value_of(parts, inputs, span);
        if !valid_value(value) {
            return Err(ExtractError::InvalidValue);
        }
        let slot = match slots.iter().position(|slot| slot.value == value) {
            Some(slot) => slot,
            None => {
                if slots.len() == MAX_SECRETS_PER_INPUT {
                    return Err(ExtractError::TooManySecrets);
                }
                slots.push(SecretSlot {
                    kind: span.kind.clone(),
                    value: value.to_owned(),
                });
                slots.len() - 1
            }
        };
        let text = parts[span.part];
        let out = &mut pieces[span.part];
        if copied[span.part] < span.start {
            out.push(Piece::Text(text[copied[span.part]..span.start].to_owned()));
        }
        out.push(Piece::Slot(slot));
        copied[span.part] = span.end;
    }
    for (part, text) in parts.iter().enumerate() {
        if copied[part] < text.len() || pieces[part].is_empty() {
            pieces[part].push(Piece::Text(text[copied[part]..].to_owned()));
        }
    }
    Ok(UserSecrets {
        slots,
        parts: pieces,
    })
}

fn valid_value(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_SECRET_VALUE_BYTES && !value.contains('\0')
}

fn value_of<'a>(parts: &[&'a str], inputs: &'a [String], span: &Span) -> &'a str {
    match span.inserted {
        Some(index) => &inputs[index],
        None => &parts[span.part][span.start..span.end],
    }
}

fn protected_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut from = 0;
    while let Some((start, end)) = rules::next_protected(text, from) {
        spans.push((start, end));
        from = end;
    }
    spans
}

/// Sort the spans by position and drop every span another one contains; the
/// earlier span wins between equal ranges. Partially overlapping spans are
/// refused.
fn resolve(mut spans: Vec<Span>) -> Result<Vec<Span>, ExtractError> {
    spans.sort_by_key(|span| (span.part, span.start, std::cmp::Reverse(span.end)));
    let mut kept: Vec<Span> = Vec::with_capacity(spans.len());
    for span in spans {
        if let Some(last) = kept.last().filter(|last| last.part == span.part) {
            if span.end <= last.end {
                continue;
            }
            if span.start < last.end {
                return Err(ExtractError::OverlappingSecrets);
            }
        }
        kept.push(span);
    }
    Ok(kept)
}

/// Owner-entered values bound to one conversation scope, frozen for one model
/// call. Only the central host builds it; it is never serialized, and `Debug`
/// prints only the references.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct KnownSecrets {
    values: BTreeMap<String, String>,
}

impl fmt::Debug for KnownSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.values.keys()).finish()
    }
}

impl KnownSecrets {
    /// `(reference, value)` pairs; a malformed reference or an empty value is
    /// skipped.
    pub fn new(entries: impl IntoIterator<Item = (String, String)>) -> Self {
        Self {
            values: entries
                .into_iter()
                .filter(|(reference, value)| is_secret_ref(reference) && !value.is_empty())
                .collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Whether `reference` names a usable secret of this scope.
    pub fn contains(&self, reference: &str) -> bool {
        self.values.contains_key(reference)
    }

    pub fn refs(&self) -> impl Iterator<Item = &str> {
        self.values.keys().map(String::as_str)
    }

    /// Replace each occurrence of a value of at least
    /// [`MIN_EXACT_MATCH_BYTES`] bytes, and of its JSON-escaped form, with its
    /// placeholder. Longer matches win; existing placeholders stay intact.
    pub fn replace<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let mut patterns: Vec<(Cow<'_, str>, &str)> = Vec::new();
        for (reference, value) in &self.values {
            if value.len() < MIN_EXACT_MATCH_BYTES {
                continue;
            }
            patterns.push((Cow::Borrowed(value.as_str()), reference));
            let encoded = serde_json::Value::String(value.clone()).to_string();
            let escaped = &encoded[1..encoded.len() - 1];
            if escaped != value {
                patterns.push((Cow::Owned(escaped.to_owned()), reference));
            }
        }
        if patterns.is_empty() {
            return Cow::Borrowed(text);
        }
        let protected = protected_spans(text);
        let mut found: Vec<(usize, usize, &str)> = Vec::new();
        for (pattern, reference) in &patterns {
            for (start, _) in text.match_indices(pattern.as_ref()) {
                let end = start + pattern.len();
                if !protected.iter().any(|&(from, to)| start < to && from < end) {
                    found.push((start, end, reference));
                }
            }
        }
        if found.is_empty() {
            return Cow::Borrowed(text);
        }
        found.sort_by_key(|&(start, end, _)| (start, std::cmp::Reverse(end)));
        let mut out = String::with_capacity(text.len());
        let mut copied = 0;
        for (start, end, reference) in found {
            if start < copied {
                continue;
            }
            out.push_str(&text[copied..start]);
            out.push_str(&secret_placeholder(reference));
            copied = end;
        }
        out.push_str(&text[copied..]);
        Cow::Owned(out)
    }
}
