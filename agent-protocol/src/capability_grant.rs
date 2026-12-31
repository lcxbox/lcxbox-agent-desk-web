//! Current-only authority contract for Capability Provider calls.
//!
//! A grant is server-issued durable state. It is not a model-supplied token and
//! does not by itself create work, reserve a use, or authorize dispatch.

use std::{collections::BTreeSet, fmt};

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use wincode::{SchemaRead, SchemaWrite};

use crate::{
    capability_provider::{CapabilityEffect, ProductSurface},
    data_lineage::DestinationIdentity,
};

pub const CAPABILITY_GRANT_SCHEMA_VERSION: u16 = 4;
pub const MAX_GRANT_SCOPE_VALUES: usize = 128;
pub const MAX_GRANT_USES: u32 = 10_000;

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityRiskTier {
    R0,
    R1,
    R2,
    R3,
}

/// Underlying decider for a one-call scheduled-run exception approval.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum DecidedGrantIssuer {
    UserDecision,
    AiApproval(AiApprovalGrantProvenance),
}

impl DecidedGrantIssuer {
    pub fn validate(&self) -> Result<(), CapabilityGrantError> {
        match self {
            Self::UserDecision => Ok(()),
            Self::AiApproval(parent) => parent.validate(),
        }
    }
}

/// Immutable binding for a one-call scheduled-run exception approval grant.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct ScheduledRunExceptionProvenance {
    pub valid_until_unix_ms: u64,
    pub decided_by: DecidedGrantIssuer,
}

impl ScheduledRunExceptionProvenance {
    pub fn validate(&self) -> Result<(), CapabilityGrantError> {
        if self.valid_until_unix_ms == 0 {
            return Err(CapabilityGrantError::InvalidLimitOrRevision);
        }
        self.decided_by.validate()
    }
}

/// Per-call exception binding attached to the outer `ScheduledRun` execution grant
/// without altering `TaskGrantProvenance`'s five run-level identity fields.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct ScheduledRunExceptionBinding {
    pub exception_grant_id: String,
    pub valid_until_unix_ms: u64,
}

impl ScheduledRunExceptionBinding {
    pub fn validate(&self) -> Result<(), CapabilityGrantError> {
        validate_id("exception_grant_id", &self.exception_grant_id)?;
        if self.valid_until_unix_ms == 0 {
            return Err(CapabilityGrantError::InvalidLimitOrRevision);
        }
        Ok(())
    }
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityGrantIssuer {
    PolicyAuto,
    UserDecision,
    /// A dispatch inside one scheduled run, linked to its run identity and
    /// optional per-call exception approval binding.
    ScheduledRun {
        task: TaskGrantProvenance,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exception: Option<ScheduledRunExceptionBinding>,
    },
    /// A one-call scheduled-run exception approval grant preserving its
    /// immutable deadline and underlying human/AI decider.
    ScheduledRunException(ScheduledRunExceptionProvenance),
    AiApproval(AiApprovalGrantProvenance),
    OwnerNoReview(NoReviewGrantProvenance),
    /// Issued in the dispatch transaction for one exact command call that
    /// needs no approval; usable only by that call's own deterministic id.
    ApprovalExemption(crate::exec::ApprovalExemption),
}

impl CapabilityGrantIssuer {
    pub fn ai_approval(&self) -> Option<&AiApprovalGrantProvenance> {
        match self {
            Self::AiApproval(parent) => Some(parent),
            Self::ScheduledRunException(exception) => match &exception.decided_by {
                DecidedGrantIssuer::AiApproval(parent) => Some(parent),
                DecidedGrantIssuer::UserDecision => None,
            },
            _ => None,
        }
    }

    pub fn scheduled_task(&self) -> Option<&TaskGrantProvenance> {
        match self {
            Self::ScheduledRun { task, .. } => Some(task),
            _ => None,
        }
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum DirectoryConsentAuthority {
    OwnerSelection,
    UserDecision,
    AiApproval,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct NoReviewGrantProvenance {
    pub root_conversation_id: String,
    pub mode_revision: u64,
    pub confirmation_id: String,
    pub decision_event_id: String,
}

impl NoReviewGrantProvenance {
    pub fn validate(&self) -> Result<(), CapabilityGrantError> {
        validate_id("root_conversation_id", &self.root_conversation_id)?;
        validate_id("confirmation_id", &self.confirmation_id)?;
        validate_id("decision_event_id", &self.decision_event_id)?;
        if self.mode_revision <= 1 {
            return Err(CapabilityGrantError::InvalidLimitOrRevision);
        }
        Ok(())
    }
}

/// Immutable review binding. The current delegation and decision must still
/// be loaded under the dispatch transaction before this grant can be used.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct AiApprovalGrantProvenance {
    pub delegation_id: String,
    pub delegation_revision: u64,
    pub model_config_revision: u64,
    pub candidate_id: String,
    pub decision_event_id: String,
    pub goal_id: Option<String>,
    pub goal_revision: Option<u64>,
}

impl AiApprovalGrantProvenance {
    pub fn validate(&self) -> Result<(), CapabilityGrantError> {
        for (field, value) in [
            ("delegation_id", self.delegation_id.as_str()),
            ("candidate_id", self.candidate_id.as_str()),
            ("decision_event_id", self.decision_event_id.as_str()),
        ] {
            validate_id(field, value)?;
        }
        if self.delegation_revision == 0
            || self.model_config_revision == 0
            || self.goal_id.is_some() != self.goal_revision.is_some()
            || self.goal_revision == Some(0)
        {
            return Err(CapabilityGrantError::InvalidLimitOrRevision);
        }
        if let Some(goal_id) = &self.goal_id {
            validate_id("goal_id", goal_id)?;
        }
        Ok(())
    }
}

/// Immutable run binding. Current run authority must still be loaded and checked at dispatch.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct TaskGrantProvenance {
    pub schedule_id: String,
    pub scheduled_run_id: String,
    pub task_revision: u64,
    /// Budget policy revision pinned when the run was claimed.
    pub policy_revision: u64,
    pub recovery_epoch: u64,
}

impl TaskGrantProvenance {
    pub fn validate(&self) -> Result<(), CapabilityGrantError> {
        for (field, value) in [
            ("schedule_id", self.schedule_id.as_str()),
            ("scheduled_run_id", self.scheduled_run_id.as_str()),
        ] {
            validate_id(field, value)?;
            if value.trim() != value {
                return Err(CapabilityGrantError::InvalidId(field));
            }
        }
        if [self.task_revision, self.recovery_epoch]
            .iter()
            .any(|v| *v == 0 || *v > i64::MAX as u64)
            || self.policy_revision > i64::MAX as u64
        {
            return Err(CapabilityGrantError::InvalidLimitOrRevision);
        }
        Ok(())
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityGrantUsePolicy {
    Reusable,
    OneShotExact,
    /// Repeated public web reads within the original host until revoked.
    UntilRevoked,
}

impl CapabilityGrantUsePolicy {
    pub fn consumes_uses(self) -> bool {
        self != Self::UntilRevoked
    }
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct CapabilityGrantLimits {
    pub max_bytes_per_call: u64,
    pub max_items_per_call: u32,
    pub max_calls: u32,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct CapabilityGrant {
    pub schema_version: u16,
    pub grant_id: String,
    pub actor_id: String,
    pub run_id: String,
    /// Original input epoch for audit; authority is scoped to the conversation
    /// and approved resources and survives ordinary follow-up messages.
    pub input_revision: u64,
    pub surface: ProductSurface,
    pub target_device_id: String,
    pub target_session_id: Option<String>,
    pub provider_id: String,
    pub capability_id: String,
    pub tool_name: String,
    pub tool_schema_version: u16,
    pub effect: CapabilityEffect,
    pub risk_tier: CapabilityRiskTier,
    pub resource_scope: Vec<String>,
    pub operation_scope: Vec<String>,
    pub export_destinations: Vec<DestinationIdentity>,
    pub allowed_envelope_ids: Vec<String>,
    pub use_policy: CapabilityGrantUsePolicy,
    pub canonical_input_digest_sha256: Option<String>,
    pub issued_by: CapabilityGrantIssuer,
    pub issued_at_unix_ms: u64,
    pub remaining_uses: u32,
    pub limits: CapabilityGrantLimits,
    pub policy_revision: i64,
    pub readiness_revision: u64,
    pub revoked_at_unix_ms: Option<u64>,
    pub revoked_reason: Option<String>,
}

impl CapabilityGrant {
    pub fn validate(&self) -> Result<(), CapabilityGrantError> {
        if self.schema_version != CAPABILITY_GRANT_SCHEMA_VERSION {
            return Err(CapabilityGrantError::UnsupportedSchemaVersion(
                self.schema_version,
            ));
        }
        match &self.issued_by {
            CapabilityGrantIssuer::ScheduledRun { task, exception } => {
                task.validate()?;
                if let Some(binding) = exception {
                    binding.validate()?;
                }
            }
            CapabilityGrantIssuer::ScheduledRunException(exception) => exception.validate()?,
            CapabilityGrantIssuer::AiApproval(parent) => parent.validate()?,
            CapabilityGrantIssuer::OwnerNoReview(parent) => {
                parent.validate()?;
                self.validate_owner_no_review()?;
            }
            // The device-less and one-shot checks below complete the limit to
            // one use of one exact command on one device.
            CapabilityGrantIssuer::ApprovalExemption(_) => self.validate_exact_command()?,
            CapabilityGrantIssuer::PolicyAuto | CapabilityGrantIssuer::UserDecision => {}
        }
        self.validate_fields()
    }

    fn validate_exact_command(&self) -> Result<(), CapabilityGrantError> {
        if self.tool_name != crate::tool_names::COMMAND_RUN
            || self.effect != CapabilityEffect::RunCommand
            || self.use_policy != CapabilityGrantUsePolicy::OneShotExact
            || !self.export_destinations.is_empty()
        {
            return Err(CapabilityGrantError::InvalidLimitOrRevision);
        }
        Ok(())
    }

    fn validate_owner_no_review(&self) -> Result<(), CapabilityGrantError> {
        if !self.export_destinations.is_empty() {
            return Err(CapabilityGrantError::InvalidLimitOrRevision);
        }
        let allowed_one_shot_action = matches!(
            (self.tool_name.as_str(), self.effect),
            (crate::tool_names::COMMAND_RUN, CapabilityEffect::RunCommand)
                | (
                    crate::tool_names::DESKTOP_RUN_UI_ACTIONS,
                    CapabilityEffect::MutateApplication
                )
                | (
                    crate::tool_names::DESKTOP_SEND_BACKGROUND_INPUT,
                    CapabilityEffect::MutateApplication
                )
                | (
                    crate::tool_names::DESKTOP_SEND_RAW_INPUT,
                    CapabilityEffect::InputFallback
                )
                | (
                    crate::tool_names::DESKTOP_SEND_OUTPUT_INPUT,
                    CapabilityEffect::InputFallback
                )
        );
        if allowed_one_shot_action {
            if self.use_policy != CapabilityGrantUsePolicy::OneShotExact
                || self.remaining_uses > 1
                || self.limits.max_calls != 1
            {
                return Err(CapabilityGrantError::InvalidLimitOrRevision);
            }
            return Ok(());
        }
        let allowed_desktop_read = matches!(
            (self.tool_name.as_str(), self.effect),
            (
                crate::tool_names::DESKTOP_INSPECT_SESSION,
                CapabilityEffect::ReadDevice
            ) | (
                crate::tool_names::DESKTOP_INSPECT_UI,
                CapabilityEffect::ReadDevice
            ) | (
                crate::tool_names::DESKTOP_CAPTURE_SCREEN,
                CapabilityEffect::CaptureScreen
            ) | (crate::tool_names::APP_LIST, CapabilityEffect::ReadDevice)
        );
        if allowed_desktop_read {
            // Bounded to `permission_tools::MAX_REQUEST_USES` (16).
            const MAX_UNATTENDED_DESKTOP_READ_USES: u32 = 16;
            if !matches!(
                self.use_policy,
                CapabilityGrantUsePolicy::Reusable | CapabilityGrantUsePolicy::OneShotExact
            ) || (self.use_policy == CapabilityGrantUsePolicy::OneShotExact
                && self.canonical_input_digest_sha256.is_none())
                || self.limits.max_calls == 0
                || self.limits.max_calls > MAX_UNATTENDED_DESKTOP_READ_USES
                || self.remaining_uses > self.limits.max_calls
            {
                return Err(CapabilityGrantError::InvalidLimitOrRevision);
            }
            return Ok(());
        }
        Err(CapabilityGrantError::InvalidLimitOrRevision)
    }

    fn validate_fields(&self) -> Result<(), CapabilityGrantError> {
        for (field, value) in [
            ("grant_id", self.grant_id.as_str()),
            ("actor_id", self.actor_id.as_str()),
            ("run_id", self.run_id.as_str()),
            ("provider_id", self.provider_id.as_str()),
            ("capability_id", self.capability_id.as_str()),
            ("tool_name", self.tool_name.as_str()),
        ] {
            validate_id(field, value)?;
        }
        // A device-less grant is a central web read or search in a personal
        // conversation, approved by the owner or by AI review on the owner's behalf.
        if self.target_device_id.is_empty() {
            if !matches!(
                self.surface,
                ProductSurface::ManagerPersonalOwner | ProductSurface::OssPersonalOwner
            ) || self.target_session_id.is_some()
                || self.risk_tier != CapabilityRiskTier::R1
                || !matches!(
                    self.issued_by,
                    CapabilityGrantIssuer::UserDecision | CapabilityGrantIssuer::AiApproval(_)
                )
                || !matches!(
                    (
                        self.provider_id.as_str(),
                        self.capability_id.as_str(),
                        self.tool_name.as_str(),
                        self.effect
                    ),
                    (
                        "web.fetch",
                        "web.fetch.page",
                        crate::tool_names::WEB_FETCH_PAGE,
                        CapabilityEffect::ReadExternal
                    ) | (
                        "web.search",
                        "web.search",
                        crate::tool_names::WEB_SEARCH,
                        CapabilityEffect::ExportData
                    )
                )
            {
                return Err(CapabilityGrantError::InvalidId("target_device_id"));
            }
        } else {
            validate_id("target_device_id", &self.target_device_id)?;
        }
        if let Some(session_id) = &self.target_session_id {
            validate_id("target_session_id", session_id)?;
        }
        if self.tool_schema_version == 0
            || self.issued_at_unix_ms == 0
            || self.input_revision == 0
            || self.policy_revision < 1
            || self.readiness_revision == 0
            || self.remaining_uses > MAX_GRANT_USES
            || self.limits.max_calls == 0
            || self.limits.max_calls > MAX_GRANT_USES
            || self.remaining_uses > self.limits.max_calls
            || self.limits.max_bytes_per_call == 0
            || self.limits.max_items_per_call == 0
        {
            return Err(CapabilityGrantError::InvalidLimitOrRevision);
        }
        validate_unique_scope("resource_scope", &self.resource_scope)?;
        validate_unique_scope("operation_scope", &self.operation_scope)?;
        validate_unique_scope("allowed_envelope_ids", &self.allowed_envelope_ids)?;
        if self.export_destinations.len() > MAX_GRANT_SCOPE_VALUES {
            return Err(CapabilityGrantError::TooManyValues("export_destinations"));
        }
        let mut destinations = BTreeSet::new();
        for destination in &self.export_destinations {
            destination
                .validate()
                .map_err(|error| CapabilityGrantError::InvalidDestination(error.to_string()))?;
            if !destinations.insert(destination) {
                return Err(CapabilityGrantError::DuplicateValue("export_destinations"));
            }
        }
        match self.use_policy {
            CapabilityGrantUsePolicy::Reusable => {
                if let Some(digest) = &self.canonical_input_digest_sha256 {
                    validate_digest(digest)?;
                }
            }
            CapabilityGrantUsePolicy::OneShotExact => {
                if self.remaining_uses > 1 || self.limits.max_calls != 1 {
                    return Err(CapabilityGrantError::ExactGrantMustBeOneShot);
                }
                validate_digest(
                    self.canonical_input_digest_sha256
                        .as_deref()
                        .ok_or(CapabilityGrantError::ExactGrantMissingDigest)?,
                )?;
            }
            CapabilityGrantUsePolicy::UntilRevoked => {
                // Counter fields retain one placeholder use. Authorizers must
                // neither consume nor restore it for this revocation-only policy.
                if self.tool_name != crate::tool_names::WEB_FETCH_PAGE
                    || self.effect != CapabilityEffect::ReadExternal
                    || self.canonical_input_digest_sha256.is_some()
                    || self.resource_scope.len() != 1
                    || !self.resource_scope[0].starts_with("external_web_host:")
                    || self.resource_scope[0] == "external_web_host:"
                    || self.remaining_uses != 1
                    || self.limits.max_calls != 1
                {
                    return Err(CapabilityGrantError::InvalidLimitOrRevision);
                }
            }
        }
        match (self.revoked_at_unix_ms, self.revoked_reason.as_deref()) {
            (None, None) => {}
            (Some(revoked_at), Some(reason))
                if revoked_at >= self.issued_at_unix_ms && !reason.trim().is_empty() => {}
            _ => return Err(CapabilityGrantError::InvalidRevocation),
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapabilityGrantError {
    UnsupportedSchemaVersion(u16),
    InvalidId(&'static str),
    TooManyValues(&'static str),
    DuplicateValue(&'static str),
    InvalidDigest,
    InvalidDestination(String),
    InvalidLimitOrRevision,
    ExactGrantMissingDigest,
    ExactGrantMustBeOneShot,
    InvalidRevocation,
}

impl fmt::Display for CapabilityGrantError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedSchemaVersion(version) => {
                write!(formatter, "unsupported capability grant schema {version}")
            }
            Self::InvalidId(field) => write!(formatter, "invalid {field}"),
            Self::TooManyValues(field) => write!(formatter, "too many {field} values"),
            Self::DuplicateValue(field) => write!(formatter, "duplicate {field} value"),
            Self::InvalidDigest => formatter.write_str("invalid sha256 digest"),
            Self::InvalidDestination(error) => write!(formatter, "invalid destination: {error}"),
            Self::InvalidLimitOrRevision => formatter.write_str("invalid limit or revision"),
            Self::ExactGrantMissingDigest => {
                formatter.write_str("one-shot exact grant requires canonical input digest")
            }
            Self::ExactGrantMustBeOneShot => {
                formatter.write_str("exact grant must allow exactly one use")
            }
            Self::InvalidRevocation => formatter.write_str("invalid grant revocation"),
        }
    }
}

impl std::error::Error for CapabilityGrantError {}

fn validate_id(field: &'static str, value: &str) -> Result<(), CapabilityGrantError> {
    if value.len() > 256 || value.chars().any(char::is_control) || value.trim().is_empty() {
        Err(CapabilityGrantError::InvalidId(field))
    } else {
        Ok(())
    }
}

fn validate_unique_scope(
    field: &'static str,
    values: &[String],
) -> Result<(), CapabilityGrantError> {
    if values.len() > MAX_GRANT_SCOPE_VALUES {
        return Err(CapabilityGrantError::TooManyValues(field));
    }
    let mut seen = BTreeSet::new();
    for value in values {
        validate_id(field, value)?;
        if !seen.insert(value) {
            return Err(CapabilityGrantError::DuplicateValue(field));
        }
    }
    Ok(())
}

fn validate_digest(value: &str) -> Result<(), CapabilityGrantError> {
    if value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        Ok(())
    } else {
        Err(CapabilityGrantError::InvalidDigest)
    }
}

#[cfg(test)]
mod task_tests {
    use super::*;

    #[test]
    fn only_expiry_reuse_skips_counting_and_all_policies_round_trip() {
        let cfg = wincode::config::Configuration::default();
        for policy in [
            CapabilityGrantUsePolicy::Reusable,
            CapabilityGrantUsePolicy::OneShotExact,
            CapabilityGrantUsePolicy::UntilRevoked,
        ] {
            assert_eq!(
                policy.consumes_uses(),
                policy != CapabilityGrantUsePolicy::UntilRevoked
            );
            let bytes = wincode::config::serialize(&policy, cfg).unwrap();
            assert_eq!(
                wincode::config::deserialize::<CapabilityGrantUsePolicy, _>(&bytes, cfg).unwrap(),
                policy
            );
            let json = serde_json::to_string(&policy).unwrap();
            assert_eq!(
                serde_json::from_str::<CapabilityGrantUsePolicy>(&json).unwrap(),
                policy
            );
        }
    }

    fn parent() -> TaskGrantProvenance {
        TaskGrantProvenance {
            schedule_id: "schedule-1".into(),
            scheduled_run_id: "scheduled-run-1".into(),
            task_revision: 1,
            policy_revision: 0,
            recovery_epoch: 4,
        }
    }

    #[test]
    fn task_parent_requires_bounded_versions_and_canonical_ids() {
        let valid = parent();
        assert!(valid.validate().is_ok());
        let mut bad = valid.clone();
        bad.task_revision = 0;
        assert!(bad.validate().is_err());
        bad = valid.clone();
        bad.recovery_epoch = u64::MAX;
        assert!(bad.validate().is_err());
        bad = valid.clone();
        bad.scheduled_run_id = " scheduled-run-1".into();
        assert!(bad.validate().is_err());
        bad = valid.clone();
        bad.policy_revision = u64::MAX;
        assert!(bad.validate().is_err());
        let mut value = serde_json::to_value(&valid).unwrap();
        value["allow_all"] = serde_json::json!(true);
        assert!(serde_json::from_value::<TaskGrantProvenance>(value).is_err());
    }

    fn ai_parent() -> AiApprovalGrantProvenance {
        AiApprovalGrantProvenance {
            delegation_id: "delegation-1".into(),
            delegation_revision: 2,
            model_config_revision: 3,
            candidate_id: "candidate-1".into(),
            decision_event_id: "decision-1".into(),
            goal_id: Some("goal-1".into()),
            goal_revision: Some(4),
        }
    }

    #[test]
    fn ai_parent_requires_matching_goal_revision() {
        let mut parent = ai_parent();
        parent.validate().unwrap();
        parent.goal_revision = None;
        assert!(parent.validate().is_err());
        parent = ai_parent();
        parent.model_config_revision = 0;
        assert!(parent.validate().is_err());
    }

    #[test]
    fn validate_id_rejects_control_chars_and_oversized_raw_values_before_trim() {
        assert_eq!(
            validate_id("grant_id", "\nvalid\n"),
            Err(CapabilityGrantError::InvalidId("grant_id"))
        );
        let padded = format!("  {}  ", "a".repeat(253));
        assert_eq!(padded.len(), 257);
        assert_eq!(
            validate_id("grant_id", &padded),
            Err(CapabilityGrantError::InvalidId("grant_id"))
        );
        assert!(validate_id("grant_id", "valid-id").is_ok());
    }

    #[test]
    fn grant_issuers_round_trip_with_distinct_authority_sources() {
        let cfg = wincode::config::Configuration::default();
        for issuer in [
            CapabilityGrantIssuer::PolicyAuto,
            CapabilityGrantIssuer::UserDecision,
            CapabilityGrantIssuer::ScheduledRun {
                task: parent(),
                exception: Some(ScheduledRunExceptionBinding {
                    exception_grant_id: "exc-1".into(),
                    valid_until_unix_ms: 99_999,
                }),
            },
            CapabilityGrantIssuer::ScheduledRunException(ScheduledRunExceptionProvenance {
                valid_until_unix_ms: 99_999,
                decided_by: DecidedGrantIssuer::AiApproval(ai_parent()),
            }),
            CapabilityGrantIssuer::AiApproval(ai_parent()),
            CapabilityGrantIssuer::ApprovalExemption(
                crate::exec::ApprovalExemption::CommandTemplate,
            ),
        ] {
            let bytes = wincode::config::serialize(&issuer, cfg).unwrap();
            let decoded: CapabilityGrantIssuer = wincode::config::deserialize(&bytes, cfg).unwrap();
            assert_eq!(decoded, issuer);
        }
        assert_eq!(
            serde_json::to_string(&CapabilityGrantIssuer::PolicyAuto).unwrap(),
            "\"policy_auto\""
        );
        assert_eq!(
            serde_json::to_string(&CapabilityGrantIssuer::UserDecision).unwrap(),
            "\"user_decision\""
        );
        let exempt = CapabilityGrantIssuer::ApprovalExemption(
            crate::exec::ApprovalExemption::CommandTemplate,
        );
        let json = serde_json::to_string(&exempt).unwrap();
        assert_eq!(json, r#"{"approval_exemption":"command_template"}"#);
        assert_eq!(
            serde_json::from_str::<CapabilityGrantIssuer>(&json).unwrap(),
            exempt
        );
    }

    fn exemption_grant() -> CapabilityGrant {
        CapabilityGrant {
            schema_version: CAPABILITY_GRANT_SCHEMA_VERSION,
            grant_id: "grant-1".into(),
            actor_id: "1".into(),
            run_id: "run-1".into(),
            input_revision: 1,
            surface: ProductSurface::OssPersonalOwner,
            target_device_id: "device-1".into(),
            target_session_id: Some("host:session-1".into()),
            provider_id: "command.exec".into(),
            capability_id: "command.run".into(),
            tool_name: crate::tool_names::COMMAND_RUN.into(),
            tool_schema_version: 1,
            effect: CapabilityEffect::RunCommand,
            risk_tier: CapabilityRiskTier::R3,
            resource_scope: vec![format!("command_input:sha256:{}", "a".repeat(64))],
            operation_scope: vec![crate::tool_names::COMMAND_RUN.into()],
            export_destinations: Vec::new(),
            allowed_envelope_ids: Vec::new(),
            use_policy: CapabilityGrantUsePolicy::OneShotExact,
            canonical_input_digest_sha256: Some("a".repeat(64)),
            issued_by: CapabilityGrantIssuer::ApprovalExemption(
                crate::exec::ApprovalExemption::CommandTemplate,
            ),
            issued_at_unix_ms: 1,
            remaining_uses: 1,
            limits: CapabilityGrantLimits {
                max_bytes_per_call: 1,
                max_items_per_call: 1,
                max_calls: 1,
            },
            policy_revision: 1,
            readiness_revision: 1,
            revoked_at_unix_ms: None,
            revoked_reason: None,
        }
    }

    #[test]
    fn exemption_grant_is_one_exact_command_on_one_device_without_export() {
        exemption_grant().validate().unwrap();
        let mut bad = exemption_grant();
        bad.tool_name = "read_file".into();
        assert!(bad.validate().is_err());
        bad = exemption_grant();
        bad.effect = CapabilityEffect::ReadDevice;
        assert!(bad.validate().is_err());
        bad = exemption_grant();
        bad.use_policy = CapabilityGrantUsePolicy::Reusable;
        assert!(bad.validate().is_err());
        bad = exemption_grant();
        bad.remaining_uses = 2;
        bad.limits.max_calls = 2;
        assert!(bad.validate().is_err());
        bad = exemption_grant();
        bad.target_device_id.clear();
        assert!(bad.validate().is_err());
        bad = exemption_grant();
        bad.export_destinations = vec![crate::data_lineage::DestinationIdentity::WebResearch {
            connector_id: "connector-1".into(),
        }];
        assert!(bad.validate().is_err());
    }

    #[test]
    fn owner_no_review_accepts_only_exact_one_shot_command_and_desktop_actions() {
        let no_review_issuer = CapabilityGrantIssuer::OwnerNoReview(NoReviewGrantProvenance {
            root_conversation_id: "root-1".into(),
            mode_revision: 2,
            confirmation_id: "confirm-1".into(),
            decision_event_id: "decision-1".into(),
        });
        for (tool, effect) in [
            (crate::tool_names::COMMAND_RUN, CapabilityEffect::RunCommand),
            (
                crate::tool_names::DESKTOP_RUN_UI_ACTIONS,
                CapabilityEffect::MutateApplication,
            ),
            (
                crate::tool_names::DESKTOP_SEND_BACKGROUND_INPUT,
                CapabilityEffect::MutateApplication,
            ),
            (
                crate::tool_names::DESKTOP_SEND_RAW_INPUT,
                CapabilityEffect::InputFallback,
            ),
            (
                crate::tool_names::DESKTOP_SEND_OUTPUT_INPUT,
                CapabilityEffect::InputFallback,
            ),
        ] {
            let mut grant = exemption_grant();
            grant.tool_name = tool.into();
            grant.operation_scope = vec![tool.into()];
            grant.effect = effect;
            grant.issued_by = no_review_issuer.clone();
            grant.validate().unwrap();
        }
        for (tool, effect) in [
            (
                crate::tool_names::DESKTOP_INSPECT_SESSION,
                CapabilityEffect::ReadDevice,
            ),
            (
                crate::tool_names::DESKTOP_INSPECT_UI,
                CapabilityEffect::ReadDevice,
            ),
            (
                crate::tool_names::DESKTOP_CAPTURE_SCREEN,
                CapabilityEffect::CaptureScreen,
            ),
            (crate::tool_names::APP_LIST, CapabilityEffect::ReadDevice),
        ] {
            let mut grant = exemption_grant();
            grant.tool_name = tool.into();
            grant.operation_scope = vec![tool.into()];
            grant.effect = effect;
            grant.use_policy = CapabilityGrantUsePolicy::Reusable;
            grant.canonical_input_digest_sha256 = None;
            grant.remaining_uses = 16;
            grant.limits.max_calls = 16;
            grant.issued_by = no_review_issuer.clone();
            grant.validate().unwrap();

            grant.remaining_uses = 17;
            grant.limits.max_calls = 17;
            assert!(grant.validate().is_err(), "{tool} must cap uses at 16");
        }
        for (tool, effect) in [
            (
                crate::tool_names::FILE_READ_TEXT,
                CapabilityEffect::ReadFile,
            ),
            (
                crate::tool_names::DESKTOP_RUN_UI_ACTIONS,
                CapabilityEffect::ReadDevice,
            ),
        ] {
            let mut grant = exemption_grant();
            grant.tool_name = tool.into();
            grant.effect = effect;
            grant.issued_by = no_review_issuer.clone();
            assert!(grant.validate().is_err(), "{tool} must not be accepted");
        }
        let mut exporting_read = exemption_grant();
        exporting_read.tool_name = crate::tool_names::DESKTOP_INSPECT_SESSION.into();
        exporting_read.effect = CapabilityEffect::ReadDevice;
        exporting_read.use_policy = CapabilityGrantUsePolicy::Reusable;
        exporting_read.canonical_input_digest_sha256 = None;
        exporting_read.remaining_uses = 4;
        exporting_read.limits.max_calls = 4;
        exporting_read.issued_by = no_review_issuer.clone();
        exporting_read.export_destinations =
            vec![crate::data_lineage::DestinationIdentity::WebResearch {
                connector_id: "connector-1".into(),
            }];
        assert!(exporting_read.validate().is_err());
        let mut reusable = exemption_grant();
        reusable.tool_name = crate::tool_names::DESKTOP_RUN_UI_ACTIONS.into();
        reusable.effect = CapabilityEffect::MutateApplication;
        reusable.use_policy = CapabilityGrantUsePolicy::Reusable;
        reusable.issued_by = no_review_issuer.clone();
        assert!(reusable.validate().is_err());

        let mut exporting = exemption_grant();
        exporting.tool_name = crate::tool_names::DESKTOP_SEND_RAW_INPUT.into();
        exporting.effect = CapabilityEffect::InputFallback;
        exporting.issued_by = no_review_issuer;
        exporting.export_destinations =
            vec![crate::data_lineage::DestinationIdentity::WebResearch {
                connector_id: "connector-1".into(),
            }];
        assert!(exporting.validate().is_err());
    }
}
