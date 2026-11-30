//! Shared platform credential-rule API contract and stored form.
use desk_diagnose_core::redaction::{
    CustomMatcher, CustomRule, CustomRules, RuleError, RuleErrorReason,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// The stored rule set: `[redaction]` in the OSS configuration file, one
/// system parameter on Manager. Revision 0 means never saved.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RedactionRulesConfig {
    pub revision: u64,
    pub rules: Vec<CustomRule>,
}

impl RedactionRulesConfig {
    pub fn compile(&self) -> Result<CustomRules, RuleError> {
        CustomRules::compile(self.revision, &self.rules)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RedactionMatchType {
    /// A regular expression; every match is replaced.
    Pattern,
    /// A field name; its whole value is replaced.
    Field,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RedactionRuleDto {
    /// Placeholder kind: `<redacted:{kind}>`.
    pub kind: String,
    pub match_type: RedactionMatchType,
    /// The pattern or the field name.
    pub value: String,
}

impl From<&CustomRule> for RedactionRuleDto {
    fn from(rule: &CustomRule) -> Self {
        let (match_type, value) = match &rule.matcher {
            CustomMatcher::Pattern(value) => (RedactionMatchType::Pattern, value.clone()),
            CustomMatcher::Field(value) => (RedactionMatchType::Field, value.clone()),
        };
        Self {
            kind: rule.kind.clone(),
            match_type,
            value,
        }
    }
}

impl From<RedactionRuleDto> for CustomRule {
    fn from(rule: RedactionRuleDto) -> Self {
        Self {
            kind: rule.kind,
            matcher: match rule.match_type {
                RedactionMatchType::Pattern => CustomMatcher::Pattern(rule.value),
                RedactionMatchType::Field => CustomMatcher::Field(rule.value),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RedactionRulesDto {
    pub revision: u64,
    pub rules: Vec<RedactionRuleDto>,
}

impl From<&RedactionRulesConfig> for RedactionRulesDto {
    fn from(config: &RedactionRulesConfig) -> Self {
        Self {
            revision: config.revision,
            rules: config.rules.iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateRedactionRulesRequest {
    pub expected_revision: u64,
    pub rules: Vec<RedactionRuleDto>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RedactionRuleErrorReason {
    TooManyRules,
    InvalidKind,
    KindMatchesBuiltin,
    PatternTooLong,
    InvalidPattern,
    PatternTooLarge,
    PatternTooShort,
    InvalidField,
    DuplicateField,
    ReservedField,
}

impl From<RuleErrorReason> for RedactionRuleErrorReason {
    fn from(reason: RuleErrorReason) -> Self {
        match reason {
            RuleErrorReason::TooManyRules => Self::TooManyRules,
            RuleErrorReason::InvalidKind => Self::InvalidKind,
            RuleErrorReason::KindMatchesBuiltin => Self::KindMatchesBuiltin,
            RuleErrorReason::PatternTooLong => Self::PatternTooLong,
            RuleErrorReason::InvalidPattern => Self::InvalidPattern,
            RuleErrorReason::PatternTooLarge => Self::PatternTooLarge,
            RuleErrorReason::PatternTooShort => Self::PatternTooShort,
            RuleErrorReason::InvalidField => Self::InvalidField,
            RuleErrorReason::DuplicateField => Self::DuplicateField,
            RuleErrorReason::ReservedField => Self::ReservedField,
        }
    }
}

/// The refused rule: `ruleIndex` is zero-based and absent for errors about
/// the whole set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct InvalidRedactionRuleDto {
    pub rule_index: Option<u32>,
    pub reason: RedactionRuleErrorReason,
}

impl From<RuleError> for InvalidRedactionRuleDto {
    fn from(error: RuleError) -> Self {
        Self {
            rule_index: error.index.and_then(|index| u32::try_from(index).ok()),
            reason: error.reason.into(),
        }
    }
}

/// A save result: the saved rules, or the rule that failed validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RedactionRulesUpdateDto {
    pub rules: Option<RedactionRulesDto>,
    pub invalid_rule: Option<InvalidRedactionRuleDto>,
}

/// Why a save was refused.
#[derive(Debug)]
pub enum RedactionRulesWriteError<E> {
    Conflict,
    Invalid(RuleError),
    Storage(E),
}

impl<E> From<E> for RedactionRulesWriteError<E> {
    fn from(error: E) -> Self {
        Self::Storage(error)
    }
}

/// Validate a save against the stored set: the next stored set and its
/// compiled rules, under a revision one above the stored one.
pub fn next_config<E>(
    stored: &RedactionRulesConfig,
    request: &UpdateRedactionRulesRequest,
) -> Result<(RedactionRulesConfig, CustomRules), RedactionRulesWriteError<E>> {
    if stored.revision != request.expected_revision {
        return Err(RedactionRulesWriteError::Conflict);
    }
    let next = RedactionRulesConfig {
        revision: stored
            .revision
            .checked_add(1)
            .ok_or(RedactionRulesWriteError::Conflict)?,
        rules: request.rules.iter().cloned().map(Into::into).collect(),
    };
    let compiled = next.compile().map_err(RedactionRulesWriteError::Invalid)?;
    Ok((next, compiled))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(
        expected_revision: u64,
        rules: Vec<RedactionRuleDto>,
    ) -> UpdateRedactionRulesRequest {
        UpdateRedactionRulesRequest {
            expected_revision,
            rules,
        }
    }

    fn rule(match_type: RedactionMatchType, value: &str) -> RedactionRuleDto {
        RedactionRuleDto {
            kind: "acme".into(),
            match_type,
            value: value.into(),
        }
    }

    #[test]
    fn a_save_advances_the_revision_and_reports_the_invalid_rule() {
        let stored = RedactionRulesConfig::default();
        let ok = rule(RedactionMatchType::Pattern, "acme_[a-z0-9]{16}");
        let (next, compiled) = next_config::<()>(&stored, &request(0, vec![ok.clone()])).unwrap();
        assert_eq!(next.revision, 1);
        assert_eq!(compiled.revision(), 1);
        assert_eq!(RedactionRulesDto::from(&next).rules, vec![ok.clone()]);
        assert!(matches!(
            next_config::<()>(&next, &request(0, vec![])),
            Err(RedactionRulesWriteError::Conflict)
        ));
        // Clearing the rules is a new revision too.
        let (cleared, _) = next_config::<()>(&next, &request(1, vec![])).unwrap();
        assert_eq!((cleared.revision, cleared.rules.len()), (2, 0));
        let Err(RedactionRulesWriteError::Invalid(error)) = next_config::<()>(
            &stored,
            &request(0, vec![ok, rule(RedactionMatchType::Field, "secret")]),
        ) else {
            panic!("expected an invalid rule");
        };
        assert_eq!(
            InvalidRedactionRuleDto::from(error),
            InvalidRedactionRuleDto {
                rule_index: Some(1),
                reason: RedactionRuleErrorReason::ReservedField
            }
        );
    }

    #[test]
    fn the_stored_form_names_the_matcher() {
        let config = RedactionRulesConfig {
            revision: 3,
            rules: vec![rule(RedactionMatchType::Field, "x-acme-key").into()],
        };
        let value = serde_json::to_value(&config).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"revision": 3, "rules": [{"kind": "acme", "field": "x-acme-key"}]})
        );
        assert_eq!(
            serde_json::from_value::<RedactionRulesConfig>(value).unwrap(),
            config
        );
    }
}
