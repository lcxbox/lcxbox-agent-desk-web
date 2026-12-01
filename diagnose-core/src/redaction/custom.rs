//! Platform-defined credential rules for model-bound text.
//!
//! Administrators add credential formats (regular expressions) and field names
//! on the central host. They only extend the `Secrets` group applied at the
//! model egress: device redaction, the full rule set and the attachment view
//! keep the built-in rules. A model request carries the snapshot it was built
//! with, so one call never mixes rule revisions.

use std::borrow::Cow;
use std::sync::{Arc, LazyLock, PoisonError, RwLock};

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

use super::rules;

pub const MAX_RULES: usize = 64;
pub const MAX_PATTERN_CHARS: usize = 512;
/// Compiled program size limit of one pattern.
pub const PATTERN_SIZE_LIMIT: usize = 256 * 1024;
/// Every match of a pattern is at least this many bytes long, which rules out
/// empty and single-character matches.
pub const MIN_PATTERN_BYTES: usize = 16;
/// Shorter field values (short aliases such as `c1`, booleans) are sent as is.
pub const MIN_FIELD_VALUE_BYTES: usize = 8;
const MAX_KIND_BYTES: usize = 32;
/// `redacted` is the placeholder prefix; `secret` is reserved for user secrets.
const RESERVED_FIELDS: [&str; 2] = ["redacted", "secret"];

/// One administrator rule. `kind` names the placeholder `<redacted:{kind}>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomRule {
    pub kind: String,
    #[serde(flatten)]
    pub matcher: CustomMatcher,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CustomMatcher {
    /// A regular expression; every match is replaced as a whole.
    Pattern(String),
    /// A field name matched after the built-in normalization (`x-acme-key`,
    /// `X_Acme_Key` and `xAcmeKey` are one field); its whole value is replaced.
    Field(String),
}

/// Why a rule set was refused. `index` is the zero-based rule position, absent
/// for errors about the whole set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuleError {
    pub index: Option<usize>,
    pub reason: RuleErrorReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleErrorReason {
    TooManyRules,
    InvalidKind,
    /// The kind's placeholder would itself be rewritten by a built-in format.
    KindMatchesBuiltin,
    PatternTooLong,
    InvalidPattern,
    PatternTooLarge,
    /// The pattern can match fewer than [`MIN_PATTERN_BYTES`] bytes.
    PatternTooShort,
    InvalidField,
    DuplicateField,
    ReservedField,
}

struct CompiledPattern {
    re: Regex,
    placeholder: String,
}

struct CompiledField {
    normalized: String,
    placeholder: String,
}

/// A compiled rule set. [`CustomRules::none`] applies the built-in rules only.
pub struct CustomRules {
    revision: u64,
    patterns: Vec<CompiledPattern>,
    fields: Vec<CompiledField>,
}

impl std::fmt::Debug for CustomRules {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CustomRules")
            .field("revision", &self.revision)
            .field("patterns", &self.patterns.len())
            .field("fields", &self.fields.len())
            .finish()
    }
}

pub(super) static EMPTY: CustomRules = CustomRules {
    revision: 0,
    patterns: Vec::new(),
    fields: Vec::new(),
};

static NONE: LazyLock<Arc<CustomRules>> = LazyLock::new(|| {
    Arc::new(CustomRules {
        revision: 0,
        patterns: Vec::new(),
        fields: Vec::new(),
    })
});

impl CustomRules {
    /// The empty set: only the built-in rules apply.
    pub fn none() -> Arc<CustomRules> {
        NONE.clone()
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty() && self.fields.is_empty()
    }

    /// Validate and compile a whole rule set; any invalid rule refuses all.
    pub fn compile(revision: u64, rules: &[CustomRule]) -> Result<Self, RuleError> {
        use RuleErrorReason::*;
        if rules.len() > MAX_RULES {
            return Err(RuleError {
                index: None,
                reason: TooManyRules,
            });
        }
        let mut patterns = Vec::new();
        let mut fields: Vec<CompiledField> = Vec::new();
        for (index, rule) in rules.iter().enumerate() {
            let fail = |reason| RuleError {
                index: Some(index),
                reason,
            };
            if rule.kind.is_empty()
                || rule.kind.len() > MAX_KIND_BYTES
                || !rule
                    .kind
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
            {
                return Err(fail(InvalidKind));
            }
            let placeholder = rules::placeholder(&rule.kind);
            if matches!(
                rules::format_rules(&placeholder, &mut Vec::new()),
                Cow::Owned(_)
            ) {
                return Err(fail(KindMatchesBuiltin));
            }
            match &rule.matcher {
                CustomMatcher::Pattern(source) => {
                    if source.chars().count() > MAX_PATTERN_CHARS {
                        return Err(fail(PatternTooLong));
                    }
                    let hir = regex_syntax::Parser::new()
                        .parse(source)
                        .map_err(|_| fail(InvalidPattern))?;
                    if hir
                        .properties()
                        .minimum_len()
                        .is_none_or(|length| length < MIN_PATTERN_BYTES)
                    {
                        return Err(fail(PatternTooShort));
                    }
                    let re = RegexBuilder::new(source)
                        .size_limit(PATTERN_SIZE_LIMIT)
                        .build()
                        .map_err(|error| {
                            fail(match error {
                                regex::Error::CompiledTooBig(_) => PatternTooLarge,
                                _ => InvalidPattern,
                            })
                        })?;
                    patterns.push(CompiledPattern { re, placeholder });
                }
                CustomMatcher::Field(name) => {
                    let normalized = rules::normalized_field(name)
                        .filter(|normalized| !normalized.is_empty())
                        .ok_or(fail(InvalidField))?;
                    if RESERVED_FIELDS.contains(&normalized.as_str()) {
                        return Err(fail(ReservedField));
                    }
                    if fields.iter().any(|field| field.normalized == normalized) {
                        return Err(fail(DuplicateField));
                    }
                    fields.push(CompiledField {
                        normalized,
                        placeholder,
                    });
                }
            }
        }
        Ok(Self {
            revision,
            patterns,
            fields,
        })
    }

    pub(super) fn fields_empty(&self) -> bool {
        self.fields.is_empty()
    }

    /// The placeholder for a value of field `name` that is `value_bytes` long,
    /// when `name` is a custom field and the value is long enough.
    pub(super) fn field_placeholder(&self, name: &str, value_bytes: usize) -> Option<&str> {
        if self.fields.is_empty() || value_bytes < MIN_FIELD_VALUE_BYTES {
            return None;
        }
        let normalized = rules::normalized_field(name)?;
        self.fields
            .iter()
            .find(|field| field.normalized == normalized)
            .map(|field| field.placeholder.as_str())
    }

    /// The kind of a value of field `name` that is `value_bytes` long, when
    /// `name` is a custom field and the value is long enough.
    pub(super) fn field_kind(&self, name: &str, value_bytes: usize) -> Option<&str> {
        self.field_placeholder(name, value_bytes).map(kind_of)
    }

    /// Every match of every custom pattern in `text` as `(start, end, kind)`.
    pub(super) fn pattern_hits<'s>(
        &'s self,
        text: &'s str,
    ) -> impl Iterator<Item = (usize, usize, &'s str)> + 's {
        self.patterns.iter().flat_map(move |pattern| {
            pattern
                .re
                .find_iter(text)
                .map(|found| (found.start(), found.end(), kind_of(&pattern.placeholder)))
        })
    }

    /// Replace every custom format match in one streaming pass. Text between
    /// complete placeholders is matched segment by segment, so an existing
    /// placeholder is never rewritten. Within a segment each rule keeps only
    /// its next match; the earliest start wins and, on a tie, the earlier rule.
    pub(super) fn apply_formats<'a>(&self, text: Cow<'a, str>) -> Cow<'a, str> {
        if self.patterns.is_empty() {
            return text;
        }
        let source: &str = &text;
        let mut out = String::new();
        let mut copied = 0;
        let mut next = Vec::with_capacity(self.patterns.len());
        let mut segment = 0;
        loop {
            let placeholder = rules::next_placeholder(source, segment);
            let end = placeholder.map_or(source.len(), |(start, _)| start);
            self.merge(source, segment, end, &mut next, &mut out, &mut copied);
            match placeholder {
                Some((_, after)) => segment = after,
                None => break,
            }
        }
        if copied == 0 {
            return text;
        }
        out.push_str(&source[copied..]);
        Cow::Owned(out)
    }

    fn merge<'h>(
        &self,
        source: &'h str,
        start: usize,
        end: usize,
        next: &mut Vec<Option<regex::Match<'h>>>,
        out: &mut String,
        copied: &mut usize,
    ) {
        if start >= end {
            return;
        }
        let haystack = &source[..end];
        next.clear();
        next.extend(
            self.patterns
                .iter()
                .map(|pattern| pattern.re.find_at(haystack, start)),
        );
        let mut cursor = start;
        while let Some((index, found)) = next
            .iter()
            .enumerate()
            .filter_map(|(index, found)| found.map(|found| (index, found)))
            .min_by_key(|(_, found)| found.start())
        {
            let pattern = &self.patterns[index];
            if found.start() >= cursor {
                out.push_str(&source[*copied..found.start()]);
                out.push_str(&pattern.placeholder);
                *copied = found.end();
                cursor = found.end();
            }
            next[index] = pattern.re.find_at(haystack, cursor);
        }
    }
}

/// The kind inside a `<redacted:kind>` placeholder.
fn kind_of(placeholder: &str) -> &str {
    &placeholder["<redacted:".len()..placeholder.len() - 1]
}

/// The rule set a host has installed. Installation only moves forward by
/// revision, so a late reload never replaces newer rules.
pub struct CustomRulesSlot(RwLock<Option<Arc<CustomRules>>>);

impl CustomRulesSlot {
    pub const fn new() -> Self {
        Self(RwLock::new(None))
    }

    /// Install `rules` unless a set with the same or a newer revision is
    /// already installed. Returns whether it was installed.
    pub fn install(&self, rules: Arc<CustomRules>) -> bool {
        let mut slot = self.0.write().unwrap_or_else(PoisonError::into_inner);
        if slot
            .as_ref()
            .is_some_and(|current| current.revision >= rules.revision)
        {
            return false;
        }
        *slot = Some(rules);
        true
    }

    /// The installed set, or [`CustomRules::none`] before any installation.
    pub fn current(&self) -> Arc<CustomRules> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .unwrap_or_else(CustomRules::none)
    }

    /// The installed revision, if any set was installed.
    pub fn revision(&self) -> Option<u64> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|rules| rules.revision)
    }
}

impl Default for CustomRulesSlot {
    fn default() -> Self {
        Self::new()
    }
}

/// The central host's rule set. Device entry points never read it.
pub static INSTALLED: CustomRulesSlot = CustomRulesSlot::new();

/// The central host's current rule set; a model request takes it once when it
/// is built.
pub fn installed() -> Arc<CustomRules> {
    INSTALLED.current()
}
