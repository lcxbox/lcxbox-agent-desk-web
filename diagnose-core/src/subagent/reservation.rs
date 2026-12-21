//! Logical call reservations shared by model, compression, reviewer and tool paths.

use super::{budget::Usage, valid_id};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationCallKind {
    Model,
    ContextSummary,
    ApprovalReview,
    SafetyReview,
    Tool,
}

impl DelegationCallKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::ContextSummary => "context_summary",
            Self::ApprovalReview => "approval_review",
            Self::SafetyReview => "safety_review",
            Self::Tool => "tool",
        }
    }
}

/// Exhaustion is an admission result; it never authorizes provider I/O.
#[derive(Debug, Clone, PartialEq, Eq)]
// Bounded records transfer as one owned value across admission and claim.
#[allow(clippy::large_enum_variant)]
pub enum CallAdmission {
    Untracked,
    Reserved(DelegationCallReservation),
    Rejected(CallRejection),
}

/// Admission failures do not authorize a provider send or reset any usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallRejection {
    Budget(super::budget::BudgetDimension),
    SourceExpired,
}

impl CallRejection {
    pub fn from_reserve(error: super::budget::ReserveError) -> Option<Self> {
        match error {
            super::budget::ReserveError::Budget(dimension) => Some(Self::Budget(dimension)),
            super::budget::ReserveError::InvalidLimits
            | super::budget::ReserveError::ArithmeticOverflow => None,
        }
    }
    pub fn message(self) -> &'static str {
        match self {
            Self::Budget(dimension) => dimension.message(),
            Self::SourceExpired => {
                "The originating task has reached its absolute deadline. No new model request or device operation was started."
            }
        }
    }
    pub fn reason(self) -> &'static str {
        match self {
            Self::Budget(dimension) => dimension.reason(),
            Self::SourceExpired => "source_deadline_reached",
        }
    }
    pub fn storage_message(self) -> String {
        format!("call_admission:{}", self.reason())
    }
    pub fn from_storage(message: &str) -> Option<Self> {
        let reason = message.strip_prefix("call_admission:")?;
        [Self::SourceExpired]
            .into_iter()
            .chain(
                super::budget::BudgetDimension::ALL
                    .into_iter()
                    .map(Self::Budget),
            )
            .find(|candidate| candidate.reason() == reason)
    }
    pub fn review_reason(self) -> crate::approval_observation::ReviewReason {
        match self {
            Self::Budget(_) => crate::approval_observation::ReviewReason::Budget,
            Self::SourceExpired => crate::approval_observation::ReviewReason::SourceExpired,
        }
    }
    #[inline(never)]
    pub fn into_error(self) -> desk_agent_protocol::AgentError {
        desk_agent_protocol::AgentError {
            kind: desk_agent_protocol::AgentErrorKind::OutputLimitExceeded,
            message: self.message().into(),
            retryable: false,
            safe_for_model: true,
            error_code: None,
        }
    }
    #[inline(never)]
    pub fn from_error(error: &desk_agent_protocol::AgentError) -> Option<Self> {
        if error.kind != desk_agent_protocol::AgentErrorKind::OutputLimitExceeded {
            return None;
        }
        [Self::SourceExpired]
            .into_iter()
            .chain(
                super::budget::BudgetDimension::ALL
                    .into_iter()
                    .map(Self::Budget),
            )
            .find(|reason| error.message == reason.message())
    }
}

pub fn known_model_usage(
    tokens: crate::chat::TokenUsage,
    elapsed_ms: u64,
) -> Option<crate::goal::GoalUsage> {
    let nonnegative =
        |value: Option<i64>| value.filter(|value| *value >= 0).map(|value| value as u64);
    let optional = |value: Option<i64>| match value {
        None => Some(0),
        Some(_) => nonnegative(value),
    };
    Some(crate::goal::GoalUsage {
        input_tokens: nonnegative(tokens.input_tokens)?,
        output_tokens: nonnegative(tokens.output_tokens)?,
        cache_read_tokens: optional(tokens.cache_read_tokens)?,
        cache_write_tokens: optional(tokens.cache_write_tokens)?,
        model_calls: 1,
        active_time_ms: elapsed_ms,
        ..crate::goal::GoalUsage::default()
    })
}

/// The ledger a call is charged to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CallLedger {
    /// The main conversation's budget under its current source.
    Source {
        group_id: String,
        source_epoch: u64,
        /// A goal segment's source also reserves the goal's budget. This is
        /// allocation accounting, not another provider call or billing event.
        source_goal_upper: Option<crate::goal::GoalUsage>,
    },
    /// A subagent's quota for its current activation.
    SubAgent {
        subagent_id: String,
        activation: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationCallReservation {
    /// A revision keeps its own source authority but reserves against the original task.
    pub adjustment_budget_group_id: Option<String>,
    pub reservation_id: String,
    pub logical_call_id: String,
    pub root_conversation_id: String,
    pub conversation_id: String,
    pub ledger: CallLedger,
    pub kind: DelegationCallKind,
    pub arguments_sha256: String,
    pub input_revision: u64,
    pub control_revision: u64,
    pub planning_lease_token: Option<u64>,
    pub review_authority: Option<ReviewCallAuthority>,
    pub upper: Usage,
}

impl DelegationCallReservation {
    /// A neutral admission is not permission to send a larger rendered request.
    /// Hosts compare the exact provider body and output limit before persisting
    /// their physical send fence; a mismatch leaves the call unsent.
    pub fn permits_rendered_tokens(&self, units: u64) -> bool {
        self.kind != DelegationCallKind::Tool && units > 0 && units <= self.upper.tokens
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        let subagent = match &self.ledger {
            CallLedger::Source {
                group_id,
                source_epoch,
                source_goal_upper,
            } => {
                if !valid_id(group_id)
                    || *source_epoch == 0
                    || *source_epoch > i64::MAX as u64
                    || source_goal_upper.is_some_and(|goal| {
                        goal.slices != 0
                            || u64::from(goal.model_calls) != self.upper.model_calls
                            || u64::from(goal.tool_calls) != self.upper.tool_calls
                            || goal.total_tokens() != Some(self.upper.tokens)
                    })
                {
                    return Err("invalid delegation call reservation");
                }
                None
            }
            CallLedger::SubAgent {
                subagent_id,
                activation,
            } => {
                if !valid_id(subagent_id) || *activation == 0 || *activation > i64::MAX as u64 {
                    return Err("invalid delegation call reservation");
                }
                Some(subagent_id)
            }
        };
        if [
            &self.reservation_id,
            &self.logical_call_id,
            &self.root_conversation_id,
            &self.conversation_id,
        ]
        .iter()
        .any(|id| !valid_id(id))
            || self.arguments_sha256.len() != 64
            || !self
                .arguments_sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            || self.input_revision == 0
            || self.input_revision > i64::MAX as u64
            || self.control_revision == 0
            || self.control_revision > i64::MAX as u64
            || self
                .planning_lease_token
                .is_some_and(|token| token == 0 || token > i64::MAX as u64)
            || self.planning_lease_token.is_some() == self.review_authority.is_some()
            || self.review_authority.as_ref().is_some_and(|review| {
                review.validate().is_err()
                    || self.kind != DelegationCallKind::ApprovalReview
                    || review.request_sha256 != self.arguments_sha256
                    || review.root_conversation_id != self.root_conversation_id
                    || review.conversation_id != self.conversation_id
                    || review.subagent_id.as_ref() != subagent
                    || review.input_revision != self.input_revision
                    || review.control_revision != self.control_revision
                    || match &self.ledger {
                        CallLedger::Source {
                            group_id,
                            source_epoch,
                            ..
                        } => {
                            review.group_id.as_ref() != Some(group_id)
                                || review.source_epoch != Some(*source_epoch)
                        }
                        CallLedger::SubAgent { .. } => {
                            review.group_id.is_some() || review.source_epoch.is_some()
                        }
                    }
            })
            || subagent.is_some() == (self.root_conversation_id == self.conversation_id)
            || match self.kind {
                DelegationCallKind::Tool => {
                    self.upper.tool_calls != 1
                        || self.upper.model_calls != 0
                        || self.upper.tokens != 0
                }
                _ => {
                    self.upper.model_calls != 1
                        || self.upper.tool_calls != 0
                        || self.upper.tokens == 0
                }
            }
        {
            return Err("invalid delegation call reservation");
        }
        Ok(())
    }
}

/// Independent reviews own a separate durable lease. It grants one reviewer
/// call and never grants a child planner lease or a new task source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewCallAuthority {
    pub attempt: crate::approval_review::ReviewAttemptState,
    pub candidate_id: String,
    pub lease_epoch: u64,
    pub lease_owner: String,
    pub lease_deadline_ms: u64,
    pub model_config_revision: u64,
    pub delegation_id: String,
    pub delegation_revision: u64,
    pub policy_revision: u64,
    pub source: crate::approval_review::ApprovalSource,
    pub source_record_id: String,
    pub source_planning_lease_token: Option<u64>,
    pub candidate_sha256: String,
    pub context_binding: crate::approval_review::ReviewContextBinding,
    pub request_sha256: String,
    pub model_destination: desk_agent_protocol::data_lineage::DestinationIdentity,
    pub root_conversation_id: String,
    /// The main conversation's source, when its budget pays for the review.
    pub group_id: Option<String>,
    /// The subagent whose action is reviewed; its quota pays for the review.
    pub subagent_id: Option<String>,
    pub conversation_id: String,
    pub actor_id: String,
    pub device_id: String,
    pub review_device_id: String,
    pub input_revision: u64,
    pub control_revision: u64,
    pub source_epoch: Option<u64>,
}

impl ReviewCallAuthority {
    pub fn validate(&self) -> Result<(), &'static str> {
        self.attempt.validate()?;
        let valid_device_audience = valid_id(&self.device_id) || self.device_id.is_empty();
        let valid_review_device = self.review_device_id == self.device_id
            || (self.device_id.is_empty()
                && valid_id(&self.review_device_id)
                && matches!(
                    self.source,
                    crate::approval_review::ApprovalSource::ConcreteCall { .. }
                ));
        if [
            &self.candidate_id,
            &self.lease_owner,
            &self.root_conversation_id,
            &self.conversation_id,
            &self.actor_id,
            &self.delegation_id,
            &self.source_record_id,
        ]
        .iter()
        .any(|id| !valid_id(id))
            || !valid_device_audience
            || !valid_review_device
            || self.group_id.as_ref().is_some_and(|id| !valid_id(id))
            || self.subagent_id.as_ref().is_some_and(|id| !valid_id(id))
            || [
                self.lease_epoch,
                self.lease_deadline_ms,
                self.model_config_revision,
                self.input_revision,
                self.control_revision,
                self.delegation_revision,
                self.policy_revision,
            ]
            .iter()
            .any(|value| *value == 0 || *value > i64::MAX as u64)
            || self.candidate_sha256.len() != 64
            || !self
                .candidate_sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            || self.source.validate().is_err()
            || self.source_planning_lease_token.is_some()
                != matches!(
                    self.source,
                    crate::approval_review::ApprovalSource::ConcreteCall { .. }
                        | crate::approval_review::ApprovalSource::DirectoryProposal { .. }
                        | crate::approval_review::ApprovalSource::ScheduleProposal { .. }
                        | crate::approval_review::ApprovalSource::SkillProposal { .. }
                )
            || self
                .source_planning_lease_token
                .is_some_and(|token| token == 0 || token > i64::MAX as u64)
            || self.request_sha256.len() != 64
            || !self
                .request_sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            || self.model_destination.validate().is_err()
            || !matches!(
                self.model_destination,
                desk_agent_protocol::data_lineage::DestinationIdentity::Model { .. }
            )
            || self.group_id.is_some() != self.source_epoch.is_some()
            || self
                .source_epoch
                .is_some_and(|epoch| epoch == 0 || epoch > i64::MAX as u64)
            || self.subagent_id.is_some() == (self.root_conversation_id == self.conversation_id)
            || self.subagent_id.is_some() && self.group_id.is_some()
        {
            return Err("invalid independent review authority");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn authority() -> ReviewCallAuthority {
        ReviewCallAuthority {
            attempt: Default::default(),
            candidate_id: "candidate".into(),
            lease_epoch: 1,
            lease_owner: "review-worker".into(),
            lease_deadline_ms: 10000,
            model_config_revision: 1,
            delegation_id: "owner-delegation".into(),
            delegation_revision: 1,
            policy_revision: 1,
            source: crate::approval_review::ApprovalSource::PermissionItem {
                request_id: "request".into(),
                item_id: "item".into(),
            },
            source_record_id: "request:item".into(),
            source_planning_lease_token: None,
            candidate_sha256: "a".repeat(64),
            context_binding: crate::approval_review::ReviewContextBinding {
                linked: Default::default(),
                evidence_ids: vec![],
                current_authority: vec![],
                skipped_calls: vec![],
                omitted_evidence_count: 0,
                secret_sources: Vec::new(),
            },
            request_sha256: "b".repeat(64),
            model_destination: desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                connection_id: "review-provider".into(),
                connection_revision: 1,
                model_id: "review-model".into(),
                profile_revision: 1,
            },
            root_conversation_id: "root".into(),
            group_id: None,
            subagent_id: Some("subagent".into()),
            conversation_id: "child".into(),
            actor_id: "1".into(),
            device_id: "1".into(),
            review_device_id: "1".into(),
            input_revision: 1,
            control_revision: 1,
            source_epoch: None,
        }
    }
    #[test]
    fn concrete_review_separates_the_account_session_from_the_action_device() {
        let mut proof = authority();
        proof.device_id.clear();
        proof.review_device_id = "physical-a".into();
        assert!(proof.validate().is_err());
        proof.source = crate::approval_review::ApprovalSource::ConcreteCall {
            call_id: "native-call".into(),
            grant_id: "grant".into(),
        };
        proof.source_planning_lease_token = Some(1);
        proof.validate().unwrap();
        let restored: ReviewCallAuthority =
            serde_json::from_str(&serde_json::to_string(&proof).unwrap()).unwrap();
        assert_eq!(restored, proof);
        proof.device_id = "physical-b".into();
        assert!(proof.validate().is_err());
    }

    #[test]
    fn rendered_request_cannot_exceed_the_original_token_reservation() {
        let mut reservation = receipt();
        assert!(reservation.permits_rendered_tokens(reservation.upper.tokens));
        assert!(!reservation.permits_rendered_tokens(reservation.upper.tokens + 1));
        assert!(!reservation.permits_rendered_tokens(0));
        reservation.kind = DelegationCallKind::Tool;
        assert!(!reservation.permits_rendered_tokens(1));
    }

    fn receipt() -> DelegationCallReservation {
        DelegationCallReservation {
            adjustment_budget_group_id: None,
            reservation_id: "reservation".into(),
            logical_call_id: "review:candidate".into(),
            root_conversation_id: "root".into(),
            conversation_id: "child".into(),
            ledger: CallLedger::SubAgent {
                subagent_id: "subagent".into(),
                activation: 1,
            },
            kind: DelegationCallKind::ApprovalReview,
            arguments_sha256: "b".repeat(64),
            input_revision: 1,
            control_revision: 1,
            planning_lease_token: None,
            review_authority: Some(authority()),
            upper: Usage {
                model_calls: 1,
                tokens: 5000,
                ..Default::default()
            },
        }
    }
    #[test]
    fn independent_approval_uses_runtime_budget_with_exact_delegation_authority() {
        let candidate = crate::approval_review::approval_probe_cases()
            .remove(0)
            .candidate;
        let mut request = crate::approval_review::reviewer_model_request(
            &candidate,
            crate::approval_review::review_user_prompt(&candidate).unwrap(),
        )
        .unwrap();
        let digest = crate::approval_review::reviewer_request_digest(&request).unwrap();
        let mut reservation = receipt();
        reservation.arguments_sha256 = digest.clone();
        reservation
            .review_authority
            .as_mut()
            .unwrap()
            .request_sha256 = digest;
        request.delegation_call = Some(reservation.clone());
        assert_eq!(request.caller_output_hard_cap, None);
        assert!(request.validate_delegation_call().is_ok());

        request.messages[1].text.push_str("changed");
        assert!(request.validate_delegation_call().is_err());
        let original_len = request.messages[1].text.len() - "changed".len();
        request.messages[1].text.truncate(original_len);
        request.caller_output_hard_cap = Some(2048);
        assert!(request.validate_delegation_call().is_err());
        request.caller_output_hard_cap = None;
        let reservation = request.delegation_call.as_mut().unwrap();
        reservation.review_authority = None;
        reservation.planning_lease_token = Some(1);
        assert!(request.validate_delegation_call().is_err());
        request.use_case = crate::model_profile::ModelUseCase::Agent;
        request.delegation_call.as_mut().unwrap().kind = DelegationCallKind::Model;
        assert!(request.validate_delegation_call().is_err());
        request.caller_output_hard_cap = Some(5000);
        assert!(request.validate_delegation_call().is_ok());
        request.caller_output_hard_cap = Some(5001);
        assert!(request.validate_delegation_call().is_err());
    }

    #[test]
    fn review_lease_is_disjoint_from_planning_and_never_authorizes_other_call_kinds() {
        let original = receipt();
        assert!(original.validate().is_ok());
        let mut both = original.clone();
        both.planning_lease_token = Some(1);
        assert!(both.validate().is_err());
        let mut concrete = original.clone();
        concrete.review_authority.as_mut().unwrap().source =
            crate::approval_review::ApprovalSource::ConcreteCall {
                call_id: "original-call".into(),
                grant_id: "original-grant".into(),
            };
        assert!(concrete.validate().is_err());
        concrete
            .review_authority
            .as_mut()
            .unwrap()
            .source_planning_lease_token = Some(4);
        assert!(concrete.validate().is_ok());
        assert!(concrete.planning_lease_token.is_none());
        let mut neither = original.clone();
        neither.review_authority = None;
        assert!(neither.validate().is_err());
        let mut planner = original.clone();
        planner.review_authority = None;
        planner.planning_lease_token = Some(1);
        assert!(planner.validate().is_ok());
        for kind in [
            DelegationCallKind::Model,
            DelegationCallKind::ContextSummary,
            DelegationCallKind::Tool,
        ] {
            let mut different = original.clone();
            different.kind = kind;
            assert!(different.validate().is_err());
        }
    }
    #[test]
    fn review_scope_source_request_and_model_destination_are_frozen() {
        let original = receipt();
        let mut other_input = original.clone();
        other_input.input_revision += 1;
        assert!(other_input.validate().is_err());
        let mut other_control = original.clone();
        other_control.control_revision += 1;
        assert!(other_control.validate().is_err());
        let mut other_subagent = original.clone();
        other_subagent.ledger = CallLedger::SubAgent {
            subagent_id: "other".into(),
            activation: 1,
        };
        assert!(other_subagent.validate().is_err());
        let mut other_body = original.clone();
        other_body.arguments_sha256 = "c".repeat(64);
        assert!(other_body.validate().is_err());
        // A subagent's review is paid by its quota, never a source ledger.
        let mut source_paid = original.clone();
        source_paid.review_authority.as_mut().unwrap().group_id = Some("group".into());
        assert!(source_paid.validate().is_err());
        let mut invalid_destination = original.clone();
        invalid_destination
            .review_authority
            .as_mut()
            .unwrap()
            .model_destination =
            desk_agent_protocol::data_lineage::DestinationIdentity::LocalArtifact {
                workspace_id: "workspace".into(),
            };
        assert!(invalid_destination.validate().is_err());
    }
    #[test]
    fn classifier_purpose_cannot_reuse_a_main_model_or_review_authority_allocation() {
        let mut reservation = receipt();
        reservation.review_authority = None;
        reservation.planning_lease_token = Some(7);
        reservation.kind = DelegationCallKind::SafetyReview;
        reservation.validate().unwrap();
        let mut request = crate::seam::ModelRequest::text_only(
            Vec::new(),
            crate::prompt::ResponseFormatSpec::JsonObject,
        );
        request.use_case = crate::model_profile::ModelUseCase::Safety;
        request.caller_output_hard_cap = Some(1);
        request.delegation_call = Some(reservation.clone());
        assert!(request.validate_delegation_call().is_ok());
        request.use_case = crate::model_profile::ModelUseCase::Agent;
        assert!(request.validate_delegation_call().is_err());
        request.use_case = crate::model_profile::ModelUseCase::Safety;
        request.delegation_call = Some(receipt());
        assert!(request.validate_delegation_call().is_err());
    }
}

#[cfg(test)]
mod admission_reason_tests {
    use super::*;
    use crate::subagent::budget::{BudgetDimension, ReserveError};

    #[test]
    fn closed_reasons_round_trip_without_turning_internal_errors_into_budget_exhaustion() {
        for reason in [CallRejection::SourceExpired]
            .into_iter()
            .chain(BudgetDimension::ALL.into_iter().map(CallRejection::Budget))
        {
            assert_eq!(
                CallRejection::from_error(&reason.into_error()),
                Some(reason)
            );
            assert_eq!(
                CallRejection::from_storage(&reason.storage_message()),
                Some(reason)
            );
        }
        assert_eq!(
            CallRejection::from_reserve(ReserveError::ArithmeticOverflow),
            None
        );
        assert_eq!(
            CallRejection::from_reserve(ReserveError::InvalidLimits),
            None
        );
        assert_eq!(
            CallRejection::from_storage("database connection failed"),
            None
        );
    }
}
