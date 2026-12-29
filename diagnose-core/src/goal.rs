//! Durable, provider-neutral limits and state transitions for a continued goal.

use crate::dynamic_run::{AGENT_RUN_EVENT_SCHEMA_VERSION, AgentRunEvent, AgentRunEventKind};
use crate::session::PersistedAgentSession;
use desk_agent_protocol::ai_agent::goal_budget::{GoalBudgetLimits, GoalBudgetPolicy};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

pub const GOAL_POLICY_CHANGED: &str = "goal_policy_changed";

mod claim_failure;
pub use claim_failure::{GOAL_CONTINUATION_FAILED, GoalStartFailure};

pub fn cancelled_goal_input_error() -> desk_agent_protocol::AgentError {
    desk_agent_protocol::AgentError {
        kind: desk_agent_protocol::AgentErrorKind::SessionUnavailable,
        message: "This goal was cancelled before its first segment.".into(),
        retryable: false,
        safe_for_model: false,
        error_code: None,
    }
}

pub const GOAL_SCHEMA_VERSION: u16 = 5;

fn validate_execution_target(
    device: &str,
    target: &crate::dynamic_run::AgentInputTarget,
) -> Result<(), GoalError> {
    crate::dynamic_run::AgentInputTarget::validate_all(std::slice::from_ref(target))
        .map_err(|_| GoalError::InvalidIdentity)?;
    if !device.is_empty() {
        valid_id(device)?;
        if device != target.device_id {
            return Err(GoalError::InvalidIdentity);
        }
    }
    Ok(())
}

pub const DEFAULT_MODEL_TOKENS: u64 = 10_000_000;
pub const DEFAULT_MODEL_CALLS: u32 = 1_000;
pub const DEFAULT_TOOL_CALLS: u32 = 2_000;
pub const DEFAULT_SLICES: u32 = 200;
pub const DEFAULT_STALLED_SLICES: u32 = 3;
pub const GOAL_OPEN_REQUEST_TTL_MS: u64 = 24 * 60 * 60 * 1_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum GoalOpening {
    OwnerRequest,
    AiRequestApproved {
        request_id: String,
        decision_event_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalModelBinding {
    pub connection_id: String,
    pub connection_revision: u64,
    pub profile_revision: u64,
    pub model_id: String,
}

impl GoalOpening {
    pub fn validate(&self) -> Result<(), GoalError> {
        if let Self::AiRequestApproved {
            request_id,
            decision_event_id,
        } = self
        {
            valid_id(request_id)?;
            valid_id(decision_event_id)?;
        }
        Ok(())
    }
}

impl GoalModelBinding {
    pub fn from_destination(
        destination: &desk_agent_protocol::data_lineage::DestinationIdentity,
    ) -> Result<Self, GoalError> {
        let desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            connection_id,
            connection_revision,
            model_id,
            profile_revision,
        } = destination
        else {
            return Err(GoalError::InvalidIdentity);
        };
        let binding = Self {
            connection_id: connection_id.clone(),
            connection_revision: *connection_revision,
            profile_revision: (*profile_revision)
                .try_into()
                .map_err(|_| GoalError::InvalidIdentity)?,
            model_id: model_id.clone(),
        };
        binding.validate()?;
        Ok(binding)
    }

    /// Whether a goal bound here may continue on `current`: any model,
    /// profile or connection of the same gateway family, as conversation
    /// history follows the owner's model.
    pub fn follows(&self, current: &Self) -> bool {
        crate::model_egress::same_gateway_family(&self.connection_id, &current.connection_id)
    }

    pub fn validate(&self) -> Result<(), GoalError> {
        valid_id(&self.connection_id)?;
        valid_id(&self.model_id)?;
        if self.connection_revision == 0 || self.profile_revision == 0 {
            return Err(GoalError::InvalidIdentity);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalOpenRequestState {
    Pending,
    Approved,
    Denied,
    Expired,
    Withdrawn,
}

impl GoalOpenRequestState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Denied => "denied",
            Self::Expired => "expired",
            Self::Withdrawn => "withdrawn",
        }
    }

    pub fn from_code(code: &str) -> Result<Self, GoalError> {
        match code {
            "pending" => Ok(Self::Pending),
            "approved" => Ok(Self::Approved),
            "denied" => Ok(Self::Denied),
            "expired" => Ok(Self::Expired),
            "withdrawn" => Ok(Self::Withdrawn),
            _ => Err(GoalError::InvalidState),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalOpenRequest {
    pub schema_version: u16,
    pub request_id: String,
    pub conversation_id: String,
    pub owner_id: String,
    pub device_id: String,
    pub execution_target: crate::dynamic_run::AgentInputTarget,
    pub source_message_id: String,
    pub input_revision: u64,
    pub goal_text: String,
    /// Present only when the proposal changes an existing, stopped goal.
    pub target_goal_id: Option<String>,
    pub target_goal_revision: Option<u64>,
    /// A new goal may continue an earlier completed goal without reopening it.
    pub previous_completed_goal_id: Option<String>,
    pub limits: GoalLimits,
    pub model_binding: GoalModelBinding,
    pub state: GoalOpenRequestState,
    pub created_at_unix_ms: u64,
    pub expires_at_unix_ms: u64,
    pub decided_at_unix_ms: Option<u64>,
    pub decision_event_id: Option<String>,
    pub resulting_goal_id: Option<String>,
    /// Source proof of `goal_text`, computed by the host from the proposing
    /// model output when the request is saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_source: Option<crate::model_content::StoredTextSource>,
}

/// The latest agent message that called `tool`: the model output whose
/// arguments a goal proposal or control carries.
pub fn latest_call_output<'a>(
    conversation: &'a [crate::chat::ChatMessage],
    tool: &str,
) -> Option<&'a crate::chat::ChatMessage> {
    conversation.iter().rev().find(|message| {
        message.role == crate::chat::ChatRole::Assistant
            && message.tool_calls.iter().any(|call| call.name == tool)
    })
}

/// Where a goal checkpoint's summary came from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CheckpointSource {
    /// No proof is known; the summary is never retained.
    #[default]
    Unproven,
    /// Fixed server text, such as a yield, pause or rejection notice.
    Server,
    /// A model output's `control_goal` arguments.
    Model {
        source: crate::model_content::StoredTextSource,
    },
}

/// Source proofs of a goal's model-visible text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalTextSources {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_text: Option<crate::model_content::StoredTextSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_goal_text: Option<crate::model_content::StoredTextSource>,
    #[serde(default)]
    pub checkpoint: CheckpointSource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalOpenRequestEvent {
    pub event: AgentRunEvent,
    pub request: GoalOpenRequest,
    pub review_decision: Option<crate::goal_review::GoalReviewDecision>,
}

impl GoalOpenRequestEvent {
    pub fn id_for(
        request_id: &str,
        state: GoalOpenRequestState,
        kind: AgentRunEventKind,
    ) -> Result<String, GoalError> {
        valid_id(request_id)?;
        if !matches!(
            kind,
            AgentRunEventKind::GoalOpenRequested | AgentRunEventKind::GoalOpenDecided
        ) {
            return Err(GoalError::InvalidState);
        }
        let identity = format!("{}:{}:{}", request_id, state.as_str(), kind.as_str());
        Ok(format!(
            "goal-open-event-{:x}",
            Sha256::digest(identity.as_bytes())
        ))
    }

    pub fn new(
        request: &GoalOpenRequest,
        kind: AgentRunEventKind,
        event_seq: u64,
        created_at: String,
    ) -> Result<Self, GoalError> {
        request.validate()?;
        if !matches!(
            kind,
            AgentRunEventKind::GoalOpenRequested | AgentRunEventKind::GoalOpenDecided
        ) {
            return Err(GoalError::InvalidState);
        }
        let value = Self {
            review_decision: None,
            event: AgentRunEvent {
                schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
                event_id: Self::id_for(&request.request_id, request.state, kind)?,
                run_id: request.conversation_id.clone(),
                event_seq,
                input_revision: request.input_revision,
                kind,
                correlation_id: Some(request.request_id.clone()),
                source_envelope_ids: Vec::new(),
                result_envelope_ids: Vec::new(),
                created_at,
            },
            request: request.clone(),
        };
        value.validate()?;
        Ok(value)
    }

    pub fn validate(&self) -> Result<(), GoalError> {
        self.request.validate()?;
        self.event.validate().map_err(|_| GoalError::InvalidState)?;
        if self.event.run_id != self.request.conversation_id
            || self.event.input_revision != self.request.input_revision
            || self.event.correlation_id.as_deref() != Some(self.request.request_id.as_str())
            || (self.event.kind == AgentRunEventKind::GoalOpenDecided
                && self.request.decision_event_id.as_deref() != Some(self.event.event_id.as_str()))
            || !matches!(
                (self.event.kind, self.request.state),
                (
                    AgentRunEventKind::GoalOpenRequested,
                    GoalOpenRequestState::Pending
                ) | (
                    AgentRunEventKind::GoalOpenDecided,
                    GoalOpenRequestState::Approved
                ) | (
                    AgentRunEventKind::GoalOpenDecided,
                    GoalOpenRequestState::Denied
                ) | (
                    AgentRunEventKind::GoalOpenDecided,
                    GoalOpenRequestState::Expired
                ) | (
                    AgentRunEventKind::GoalOpenDecided,
                    GoalOpenRequestState::Withdrawn
                )
            )
        {
            return Err(GoalError::InvalidState);
        }
        if let Some(review) = &self.review_decision {
            use crate::dynamic_run::PermissionDecisionSource;
            if self.event.kind != AgentRunEventKind::GoalOpenDecided
                || review.candidate_id.is_empty()
                || review.action_sha256.len() != 64
                || review.reason.trim().is_empty()
            {
                return Err(GoalError::InvalidState);
            }
            match &review.source {
                PermissionDecisionSource::AutomaticReview {
                    reviews, failures, ..
                } if reviews.len() == 1
                    && failures.is_empty()
                    && reviews[0].candidate_id == review.candidate_id
                    && reviews[0].item_id == self.request.request_id
                    && reviews[0].reason == review.reason => {}
                PermissionDecisionSource::SystemDecision { reason, .. }
                    if self.request.state != GoalOpenRequestState::Approved
                        && reason == &review.reason => {}
                _ => return Err(GoalError::InvalidState),
            }
        }
        Ok(())
    }
}

impl GoalOpenRequest {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        request_id: String,
        conversation_id: String,
        owner_id: String,
        execution_target: crate::dynamic_run::AgentInputTarget,
        device_id: String,
        source_message_id: String,
        input_revision: u64,
        goal_text: String,
        limits: GoalLimits,
        model_binding: GoalModelBinding,
        created_at_unix_ms: u64,
    ) -> Result<Self, GoalError> {
        validate_execution_target(&device_id, &execution_target)?;
        let expires_at_unix_ms = created_at_unix_ms
            .checked_add(GOAL_OPEN_REQUEST_TTL_MS)
            .ok_or(GoalError::ArithmeticOverflow)?;
        let request = Self {
            schema_version: GOAL_SCHEMA_VERSION,
            request_id,
            conversation_id,
            owner_id,
            device_id,
            execution_target,
            source_message_id,
            input_revision,
            goal_text,
            target_goal_id: None,
            target_goal_revision: None,
            previous_completed_goal_id: None,
            limits,
            model_binding,
            state: GoalOpenRequestState::Pending,
            created_at_unix_ms,
            expires_at_unix_ms,
            decided_at_unix_ms: None,
            decision_event_id: None,
            resulting_goal_id: None,
            text_source: None,
        };
        request.validate()?;
        Ok(request)
    }

    pub fn validate(&self) -> Result<(), GoalError> {
        validate_execution_target(&self.device_id, &self.execution_target)?;
        if self.schema_version != GOAL_SCHEMA_VERSION
            || self.input_revision == 0
            || self.created_at_unix_ms == 0
            || self.expires_at_unix_ms <= self.created_at_unix_ms
            || self.expires_at_unix_ms - self.created_at_unix_ms > GOAL_OPEN_REQUEST_TTL_MS
            || self.goal_text.trim().is_empty()
            || self.goal_text.chars().count() > 16 * 1_024
            || self.target_goal_id.is_some() != self.target_goal_revision.is_some()
            || (self.target_goal_id.is_some() && self.previous_completed_goal_id.is_some())
            || self.target_goal_revision == Some(0)
        {
            return Err(GoalError::InvalidIdentity);
        }
        for id in [
            &self.request_id,
            &self.conversation_id,
            &self.owner_id,
            &self.source_message_id,
        ] {
            valid_id(id)?;
        }
        if let Some(id) = &self.target_goal_id {
            valid_id(id)?;
        }
        if let Some(id) = &self.previous_completed_goal_id {
            valid_id(id)?;
        }
        self.limits.validate()?;
        self.model_binding.validate()?;
        match self.state {
            GoalOpenRequestState::Pending
                if self.decided_at_unix_ms.is_none()
                    && self.decision_event_id.is_none()
                    && self.resulting_goal_id.is_none() => {}
            GoalOpenRequestState::Approved
                if self.decided_at_unix_ms.is_some()
                    && self.decision_event_id.is_some()
                    && self.resulting_goal_id.is_some()
                    && self
                        .target_goal_id
                        .as_ref()
                        .is_none_or(|id| self.resulting_goal_id.as_ref() == Some(id)) => {}
            GoalOpenRequestState::Denied
            | GoalOpenRequestState::Expired
            | GoalOpenRequestState::Withdrawn
                if self.decided_at_unix_ms.is_some()
                    && self.decision_event_id.is_some()
                    && self.resulting_goal_id.is_none() => {}
            _ => return Err(GoalError::InvalidState),
        }
        if let Some(decided_at) = self.decided_at_unix_ms
            && (decided_at < self.created_at_unix_ms
                || (self.state != GoalOpenRequestState::Expired
                    && decided_at >= self.expires_at_unix_ms))
        {
            return Err(GoalError::InvalidState);
        }
        if let Some(id) = &self.decision_event_id {
            valid_id(id)?;
        }
        if let Some(id) = &self.resulting_goal_id {
            valid_id(id)?;
        }
        Ok(())
    }

    pub fn approve(
        &mut self,
        current_input_revision: u64,
        current_model_binding: &GoalModelBinding,
        goal_id: String,
        decision_event_id: String,
        now_unix_ms: u64,
        previous_completed: Option<&GoalRun>,
    ) -> Result<GoalRun, GoalError> {
        if self.target_goal_id.is_some() {
            return Err(GoalError::InvalidState);
        }
        self.require_current(current_input_revision, current_model_binding, now_unix_ms)?;
        if self.previous_completed_goal_id.as_deref()
            != previous_completed.map(|goal| goal.goal_id.as_str())
        {
            return Err(GoalError::InvalidState);
        }
        valid_id(&goal_id)?;
        valid_id(&decision_event_id)?;
        let mut goal = GoalRun::new(
            goal_id.clone(),
            self.conversation_id.clone(),
            self.owner_id.clone(),
            self.execution_target.clone(),
            self.device_id.clone(),
            self.goal_text.clone(),
            self.source_message_id.clone(),
            GoalOpening::AiRequestApproved {
                request_id: self.request_id.clone(),
                decision_event_id: decision_event_id.clone(),
            },
            // An approved goal starts on the owner's current model.
            current_model_binding.clone(),
            self.input_revision,
            now_unix_ms,
            self.limits,
        )?;
        if let Some(previous) = previous_completed {
            goal = goal.with_previous_completed(previous)?;
        }
        goal.text_sources.goal_text = self.text_source.clone();
        goal.text_sources.original_goal_text = self.text_source.clone();
        self.state = GoalOpenRequestState::Approved;
        self.decided_at_unix_ms = Some(now_unix_ms);
        self.decision_event_id = Some(decision_event_id);
        self.resulting_goal_id = Some(goal_id);
        self.validate()?;
        Ok(goal)
    }

    /// A revision is a new owner decision over the exact proposed text. It
    /// preserves the existing goal identity, usage and action history.
    pub fn approve_revision(
        &mut self,
        goal: &mut GoalRun,
        current_input_revision: u64,
        current_model_binding: &GoalModelBinding,
        decision_event_id: String,
        now_unix_ms: u64,
    ) -> Result<(), GoalError> {
        self.require_current(current_input_revision, current_model_binding, now_unix_ms)?;
        if self.target_goal_id.as_deref() != Some(goal.goal_id.as_str())
            || self.target_goal_revision != Some(goal.goal_revision)
            || self.conversation_id != goal.conversation_id
            || self.owner_id != goal.owner_id
            || self.device_id != goal.device_id
            || self.execution_target != goal.execution_target
            || !goal.model_binding.follows(current_model_binding)
        {
            return Err(GoalError::StaleRevision);
        }
        valid_id(&decision_event_id)?;
        goal.approve_revision(
            &self.goal_text,
            &self.source_message_id,
            self.input_revision,
            now_unix_ms,
        )?;
        goal.text_sources.goal_text = self.text_source.clone();
        // The revised goal continues on the owner's current model.
        goal.model_binding = current_model_binding.clone();
        self.state = GoalOpenRequestState::Approved;
        self.decided_at_unix_ms = Some(now_unix_ms);
        self.decision_event_id = Some(decision_event_id);
        self.resulting_goal_id = Some(goal.goal_id.clone());
        self.validate()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_revision(
        request_id: String,
        goal: &GoalRun,
        source_message_id: String,
        input_revision: u64,
        goal_text: String,
        model_binding: GoalModelBinding,
        created_at_unix_ms: u64,
    ) -> Result<Self, GoalError> {
        goal.can_propose_revision(input_revision)?;
        if !goal.model_binding.follows(&model_binding) {
            return Err(GoalError::StaleRevision);
        }
        let mut request = Self::new(
            request_id,
            goal.conversation_id.clone(),
            goal.owner_id.clone(),
            goal.execution_target.clone(),
            goal.device_id.clone(),
            source_message_id,
            input_revision,
            goal_text,
            goal.limits,
            model_binding,
            created_at_unix_ms,
        )?;
        request.target_goal_id = Some(goal.goal_id.clone());
        request.target_goal_revision = Some(goal.goal_revision);
        request.validate()?;
        Ok(request)
    }

    pub fn close(
        &mut self,
        state: GoalOpenRequestState,
        decision_event_id: String,
        now_unix_ms: u64,
    ) -> Result<(), GoalError> {
        if self.state != GoalOpenRequestState::Pending
            || !matches!(
                state,
                GoalOpenRequestState::Denied
                    | GoalOpenRequestState::Expired
                    | GoalOpenRequestState::Withdrawn
            )
            || now_unix_ms < self.created_at_unix_ms
            || (state == GoalOpenRequestState::Expired && now_unix_ms < self.expires_at_unix_ms)
            || (state != GoalOpenRequestState::Expired && now_unix_ms >= self.expires_at_unix_ms)
        {
            return Err(GoalError::InvalidState);
        }
        valid_id(&decision_event_id)?;
        self.state = state;
        self.decided_at_unix_ms = Some(now_unix_ms);
        self.decision_event_id = Some(decision_event_id);
        self.validate()
    }

    fn require_current(
        &self,
        current_input_revision: u64,
        current_model_binding: &GoalModelBinding,
        now_unix_ms: u64,
    ) -> Result<(), GoalError> {
        self.validate()?;
        if self.state != GoalOpenRequestState::Pending
            || self.input_revision != current_input_revision
            || !self.model_binding.follows(current_model_binding)
        {
            return Err(GoalError::StaleRevision);
        }
        if now_unix_ms < self.created_at_unix_ms || now_unix_ms >= self.expires_at_unix_ms {
            return Err(GoalError::DeadlineReached);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalCheckpoint {
    pub segment_seq: u32,
    pub event_seq: u64,
    pub summary: String,
    pub evidence_ids: Vec<String>,
    pub protected_attachment_ids: Vec<String>,
}

/// Append-only session event for a goal transition. The original run id stays
/// the conversation id; goal and slice identities are nested in the payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalLedgerEvent {
    pub claim: Option<crate::goal_continuation::GoalClaimBinding>,
    pub event: AgentRunEvent,
    pub goal_id: String,
    pub goal_revision: u64,
    pub slice_seq: u32,
    pub lease_epoch: u64,
    pub state_version: u64,
    pub resulting_state: GoalState,
}

impl GoalLedgerEvent {
    pub fn new(
        goal: &GoalRun,
        kind: AgentRunEventKind,
        event_seq: u64,
        created_at: String,
    ) -> Result<Self, GoalError> {
        if !matches!(
            kind,
            AgentRunEventKind::GoalOpened
                | AgentRunEventKind::GoalInputReceived
                | AgentRunEventKind::GoalRevised
                | AgentRunEventKind::GoalSliceClaimed
                | AgentRunEventKind::GoalSliceSettled
        ) {
            return Err(GoalError::InvalidState);
        }
        let identity = format!("{}:{}:{}", goal.goal_id, goal.state_version, kind.as_str());
        let event = Self {
            claim: None,
            event: AgentRunEvent {
                schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
                event_id: format!("goal-event-{:x}", Sha256::digest(identity.as_bytes())),
                run_id: goal.conversation_id.clone(),
                event_seq,
                input_revision: goal.input_revision,
                kind,
                correlation_id: Some(goal.goal_id.clone()),
                source_envelope_ids: Vec::new(),
                result_envelope_ids: Vec::new(),
                created_at,
            },
            goal_id: goal.goal_id.clone(),
            goal_revision: goal.goal_revision,
            slice_seq: goal.slice_seq,
            lease_epoch: goal.lease_epoch,
            state_version: goal.state_version,
            resulting_state: goal.state,
        };
        event.validate_for(goal)?;
        Ok(event)
    }

    pub fn bind_claim(
        &mut self,
        goal: &GoalRun,
        session: &PersistedAgentSession,
    ) -> Result<(), GoalError> {
        if self.event.kind != AgentRunEventKind::GoalSliceClaimed
            || session.conversation_id != goal.conversation_id
            || session.input_revision != goal.input_revision
            || session
                .focus_epoch
                .goal_segment
                .as_ref()
                .is_none_or(|segment| {
                    segment.goal_id != goal.goal_id
                        || segment.segment_seq != goal.slice_seq
                        || segment.goal_revision != goal.goal_revision
                        || segment.lease_epoch != goal.lease_epoch
                })
        {
            return Err(GoalError::InvalidState);
        }
        self.claim = Some(crate::goal_continuation::GoalClaimBinding::from_session(
            session,
        )?);
        self.validate_for(goal)
    }

    pub fn validate_for(&self, goal: &GoalRun) -> Result<(), GoalError> {
        self.event.validate().map_err(|_| GoalError::InvalidState)?;
        if let Some(claim) = &self.claim {
            claim.validate()?;
            if self.event.kind != AgentRunEventKind::GoalSliceClaimed {
                return Err(GoalError::InvalidState);
            }
        }
        if self.event.run_id != goal.conversation_id
            || self.event.input_revision != goal.input_revision
            || self.event.correlation_id.as_deref() != Some(goal.goal_id.as_str())
            || self.goal_id != goal.goal_id
            || self.goal_revision != goal.goal_revision
            || self.slice_seq != goal.slice_seq
            || self.lease_epoch != goal.lease_epoch
            || self.state_version != goal.state_version
            || self.resulting_state != goal.state
            || !matches!(
                self.event.kind,
                AgentRunEventKind::GoalOpened
                    | AgentRunEventKind::GoalInputReceived
                    | AgentRunEventKind::GoalRevised
                    | AgentRunEventKind::GoalSliceClaimed
                    | AgentRunEventKind::GoalSliceSettled
            )
            || (self.event.kind == AgentRunEventKind::GoalOpened
                && (self.slice_seq != 0 || self.resulting_state != GoalState::Queued))
            || (self.event.kind == AgentRunEventKind::GoalSliceClaimed
                && self.resulting_state != GoalState::Running)
            || (matches!(
                self.event.kind,
                AgentRunEventKind::GoalRevised | AgentRunEventKind::GoalInputReceived
            ) && self.resulting_state == GoalState::Running)
            || (self.event.kind == AgentRunEventKind::GoalSliceSettled
                && self.resulting_state == GoalState::Running)
        {
            return Err(GoalError::InvalidState);
        }
        Ok(())
    }
}

impl GoalCheckpoint {
    pub fn validate(&self) -> Result<(), GoalError> {
        if self.segment_seq == 0
            || self.event_seq == 0
            || self.summary.trim().is_empty()
            || self.summary.len() > 4_096
            || self.evidence_ids.len() > 32
            || self.protected_attachment_ids.len() > 32
        {
            return Err(GoalError::InvalidIdentity);
        }
        for id in self
            .evidence_ids
            .iter()
            .chain(&self.protected_attachment_ids)
        {
            valid_id(id)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalLimits {
    pub active_time_ms: u64,
    pub model_tokens: u64,
    pub model_calls: u32,
    pub tool_calls: u32,
    pub slices: u32,
    pub stalled_slices: u32,
}

impl Default for GoalLimits {
    fn default() -> Self {
        Self {
            active_time_ms: u64::MAX,
            model_tokens: DEFAULT_MODEL_TOKENS,
            model_calls: DEFAULT_MODEL_CALLS,
            tool_calls: DEFAULT_TOOL_CALLS,
            slices: DEFAULT_SLICES,
            stalled_slices: DEFAULT_STALLED_SLICES,
        }
    }
}

impl GoalLimits {
    /// Maximum platform-configurable budget for one goal.
    pub const fn policy_ceiling() -> Self {
        Self {
            active_time_ms: 7 * 24 * 60 * 60 * 1_000,
            model_tokens: 10_000_000,
            model_calls: 10_000,
            tool_calls: 20_000,
            slices: 2_000,
            stalled_slices: 10,
        }
    }

    pub fn validate(self) -> Result<(), GoalError> {
        if self.active_time_ms == 0
            || self.model_tokens == 0
            || self.model_calls == 0
            || self.tool_calls == 0
            || self.slices == 0
            || self.stalled_slices == 0
        {
            return Err(GoalError::InvalidLimits);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub model_calls: u32,
    pub tool_calls: u32,
    pub slices: u32,
    pub active_time_ms: u64,
}

impl GoalUsage {
    pub fn within(self, upper: Self) -> bool {
        self.total_tokens()
            .zip(upper.total_tokens())
            .is_some_and(|(actual, maximum)| actual <= maximum)
            && self.model_calls <= upper.model_calls
            && self.tool_calls <= upper.tool_calls
            && self.slices <= upper.slices
            && self.active_time_ms <= upper.active_time_ms
    }

    pub fn total_tokens(self) -> Option<u64> {
        self.input_tokens
            .checked_add(self.output_tokens)?
            .checked_add(self.cache_read_tokens)?
            .checked_add(self.cache_write_tokens)
    }

    pub fn checked_add(self, delta: Self) -> Option<Self> {
        Some(Self {
            input_tokens: self.input_tokens.checked_add(delta.input_tokens)?,
            output_tokens: self.output_tokens.checked_add(delta.output_tokens)?,
            cache_read_tokens: self
                .cache_read_tokens
                .checked_add(delta.cache_read_tokens)?,
            cache_write_tokens: self
                .cache_write_tokens
                .checked_add(delta.cache_write_tokens)?,
            model_calls: self.model_calls.checked_add(delta.model_calls)?,
            tool_calls: self.tool_calls.checked_add(delta.tool_calls)?,
            slices: self.slices.checked_add(delta.slices)?,
            active_time_ms: self.active_time_ms.checked_add(delta.active_time_ms)?,
        })
    }

    pub fn fits(self, limits: GoalLimits) -> bool {
        self.total_tokens()
            .is_some_and(|tokens| tokens <= limits.model_tokens)
            && self.model_calls <= limits.model_calls
            && self.tool_calls <= limits.tool_calls
            && self.slices <= limits.slices
            && self.active_time_ms <= limits.active_time_ms
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalPauseReason {
    Owner,
    Budget,
    Stalled,
    Recovery,
    ContextTooSmall,
    AttachmentMissing,
    AttachmentCapacity,
    NeedsNextStep,
}

impl GoalPauseReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Budget => "budget",
            Self::Stalled => "stalled",
            Self::Recovery => "recovery",
            Self::ContextTooSmall => "context_too_small",
            Self::AttachmentMissing => "attachment_missing",
            Self::AttachmentCapacity => "attachment_capacity",
            Self::NeedsNextStep => "needs_next_step",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalWaitReason {
    OwnerQuestion,
    Approval,
    Work,
    Device,
    Model,
    User,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "reason", rename_all = "snake_case")]
pub enum GoalState {
    Queued,
    Running,
    Waiting(GoalWaitReason),
    Paused(GoalPauseReason),
    Blocked,
    Completed,
    Failed,
    Cancelled,
}

impl GoalState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    pub fn can_claim(self) -> bool {
        matches!(self, Self::Queued)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalError {
    InvalidIdentity,
    InvalidLimits,
    InvalidState,
    BudgetExceeded,
    DeadlineReached,
    StaleRevision,
    StaleLease,
    ArithmeticOverflow,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case", deny_unknown_fields)]
pub enum GoalControl {
    WaitForWork {
        wait: crate::goal_continuation::GoalWorkWait,
        message: String,
    },
    Continue {
        progress: String,
        next_step: String,
    },
    Wait {
        reason: GoalWaitReason,
        reference_id: String,
    },
    Complete {
        evidence_ids: Vec<String>,
        summary: String,
    },
    Blocked {
        reason: String,
    },
}

/// The model can submit only `Control`; the runtime may settle a segment into
/// a fail-closed pause after protocol, budget, or lease-independent failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalSegmentEnd {
    Yield,
    Control(GoalControl),
    Pause(GoalPauseReason),
    AdmissionRejected(crate::subagent::reservation::CallRejection),
    /// Only the runtime can classify an upstream model failure as transient.
    WaitForModel {
        retry_after_unix_ms: Option<u64>,
    },
    /// A permanent provider rejection cannot be retried with the same binding.
    BlockModel,
}

/// Owner actions are distinct from the model's segment-ending control tool.
/// They never authorize a device operation or reset cumulative usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum GoalOwnerAction {
    Pause,
    Resume,
    RetryStalled,
    Cancel,
}

/// A decided permission either returns control to the goal coordinator or
/// remains stopped under an owner pause/cancellation. Only conversations with
/// no goal use the ordinary permission-resume path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalPermissionWake {
    NoGoal,
    Queued,
    Held,
}

/// In-flight reservations, main and independent together. A full set stops
/// new work like an exhausted budget; every open reservation can still be
/// settled, recovered or force-cancelled.
pub const MAX_BUDGET_RESERVATIONS: usize = 256;

/// Most recent settlements kept per settlement ledger. Older entries are
/// dropped: their usage is already in [`GoalRun::used`], so only the budget
/// limits bound how many calls a goal makes.
pub const MAX_RETAINED_SETTLEMENTS: usize = 128;

/// Settled budget identities in settlement order, keeping the most recent
/// [`MAX_RETAINED_SETTLEMENTS`] so a late or duplicate settlement stays
/// idempotent. A dropped identity no longer has a reservation either, so a
/// late settlement for it is rejected rather than charged again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SettlementLedger(VecDeque<(String, GoalUsage)>);

impl SettlementLedger {
    pub fn get(&self, id: &str) -> Option<&GoalUsage> {
        self.0
            .iter()
            .find(|(key, _)| key == id)
            .map(|(_, usage)| usage)
    }

    pub fn contains_key(&self, id: &str) -> bool {
        self.get(id).is_some()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &GoalUsage)> {
        self.0.iter().map(|(id, usage)| (id, usage))
    }

    fn insert(&mut self, id: String, usage: GoalUsage) {
        self.0.push_back((id, usage));
        if self.0.len() > MAX_RETAINED_SETTLEMENTS {
            self.0.pop_front();
        }
    }

    /// Records every open reservation as settled at its reserved amount; the
    /// caller charges it to `used`.
    fn append(&mut self, reservations: &mut BTreeMap<String, GoalUsage>) {
        for (id, usage) in std::mem::take(reservations) {
            self.insert(id, usage);
        }
    }
}

/// Why the system, not the owner or the model, ended a goal. These paths do not
/// require execution eligibility: they run exactly when the subject lost it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalRemovalReason {
    /// The owner deleted the conversation, or it no longer exists.
    ConversationRemoved,
    /// The owner account or the target device was removed or reassigned.
    SubjectRemoved,
    /// The owner account was disabled.
    OwnerDisabled,
    /// The device stayed unavailable past the configured maximum.
    DeviceUnavailableTimeout,
}

impl GoalRemovalReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ConversationRemoved => "conversation_removed",
            Self::SubjectRemoved => "subject_removed",
            Self::OwnerDisabled => "owner_disabled",
            Self::DeviceUnavailableTimeout => "device_unavailable_timeout",
        }
    }
}

impl GoalControl {
    pub fn validate(&self) -> Result<(), GoalError> {
        let bounded = |value: &str| !value.trim().is_empty() && value.len() <= 2_048;
        match self {
            Self::Continue {
                progress,
                next_step,
            } if bounded(progress) && bounded(next_step) => {}
            Self::Wait {
                reason:
                    GoalWaitReason::OwnerQuestion
                    | GoalWaitReason::Approval
                    | GoalWaitReason::Work
                    | GoalWaitReason::User,
                reference_id,
            } if bounded(reference_id) => {}
            Self::Complete {
                evidence_ids,
                summary,
            } if bounded(summary)
                && !evidence_ids.is_empty()
                && evidence_ids.len() <= 32
                && evidence_ids.iter().all(|value| bounded(value)) => {}
            Self::WaitForWork { wait, message } if bounded(message) && wait.validate().is_ok() => {}
            Self::Blocked { reason } if bounded(reason) => {}
            _ => return Err(GoalError::InvalidIdentity),
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalRun {
    /// A transition out of an external wait consumes one durable group.
    /// Device/model retries and internal planning slices retain the interval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_wake: Option<(GoalWaitReason, u64)>,
    pub schema_version: u16,
    pub goal_id: String,
    pub conversation_id: String,
    pub owner_id: String,
    pub device_id: String,
    pub execution_target: crate::dynamic_run::AgentInputTarget,
    pub goal_text: String,
    pub source_message_id: String,
    /// Immutable owner-approved opening text and its original evidence.
    pub original_goal_text: String,
    pub original_source_message_id: String,
    pub opening: GoalOpening,
    pub previous_completion: Option<GoalCompletionReference>,
    pub model_binding: GoalModelBinding,
    pub input_revision: u64,
    pub goal_revision: u64,
    /// Input revision at which the agent stopped to ask for clarification.
    /// A proposal requires a later, persisted owner message.
    pub user_reply_floor_revision: Option<u64>,
    pub state: GoalState,
    pub state_version: u64,
    pub slice_seq: u32,
    pub limits: GoalLimits,
    pub used: GoalUsage,
    pub reserved: GoalUsage,
    /// Bounded in-flight reservations keyed by a stable dispatch identity.
    pub budget_reservations: BTreeMap<String, GoalUsage>,
    /// Recent settlement identities for idempotency; totals live in `used`.
    pub budget_settlements: SettlementLedger,
    /// Delegated calls share this goal's cumulative usage independently of
    /// the current main segment lease. Unknown calls
    /// remain reserved after a segment settles, cancellation or main-only stop.
    pub independent_reservations: BTreeMap<String, GoalUsage>,
    pub independent_settlements: SettlementLedger,
    /// Digests of distinct, server-observed successful tool results. This keeps
    /// repeated reads from resetting the stalled-segment guard after compaction.
    pub seen_result_fingerprints: BTreeSet<String>,
    pub stalled_slices: u32,
    pub created_at_unix_ms: u64,
    pub deadline_unix_ms: u64,
    pub next_attempt_unix_ms: Option<u64>,
    /// Consecutive offline observations, used only for bounded device retry.
    pub device_wait_attempts: u8,
    /// First observation of the current device-unavailable streak. It survives
    /// rechecks and is cleared only when the device is observed available, so
    /// the device-unavailable maximum measures one continuous outage.
    #[serde(default)]
    pub device_unavailable_since_unix_ms: Option<u64>,
    /// Preserved across due-time wake and claim until a model response succeeds.
    pub model_wait_attempts: u8,
    pub lease_epoch: u64,
    pub status_reason: Option<String>,
    pub work_wait: Option<crate::goal_continuation::GoalWorkWait>,
    pub checkpoint: Option<GoalCheckpoint>,
    /// Source proofs of the goal text, the opening text and the checkpoint.
    #[serde(default)]
    pub text_sources: GoalTextSources,
    pub last_progress_event_seq: Option<u64>,
    pub updated_at_unix_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalCompletionReference {
    pub goal_id: String,
    pub event_seq: u64,
    pub summary: String,
    pub evidence_ids: Vec<String>,
    pub protected_attachment_ids: Vec<String>,
}

impl GoalCompletionReference {
    fn validate(&self) -> Result<(), GoalError> {
        valid_id(&self.goal_id)?;
        if self.event_seq == 0
            || self.summary.trim().is_empty()
            || self.summary.len() > 2_048
            || self.evidence_ids.is_empty()
            || self.evidence_ids.len() > 32
            || self.protected_attachment_ids.len() > 32
        {
            return Err(GoalError::InvalidIdentity);
        }
        for id in &self.evidence_ids {
            if id.trim().is_empty() || id.len() > 2_048 {
                return Err(GoalError::InvalidIdentity);
            }
        }
        for id in &self.protected_attachment_ids {
            valid_id(id)?;
        }
        Ok(())
    }

    pub fn from_completed(
        previous: &GoalRun,
        conversation_id: &str,
        owner_id: &str,
        device_id: &str,
    ) -> Result<Self, GoalError> {
        previous.validate()?;
        if previous.state != GoalState::Completed
            || previous.conversation_id != conversation_id
            || previous.owner_id != owner_id
            || previous.device_id != device_id
        {
            return Err(GoalError::InvalidState);
        }
        let checkpoint = previous
            .checkpoint
            .as_ref()
            .ok_or(GoalError::InvalidState)?;
        let reference = Self {
            goal_id: previous.goal_id.clone(),
            event_seq: checkpoint.event_seq,
            summary: checkpoint.summary.clone(),
            evidence_ids: checkpoint.evidence_ids.clone(),
            protected_attachment_ids: checkpoint.protected_attachment_ids.clone(),
        };
        reference.validate()?;
        Ok(reference)
    }
}

impl GoalRun {
    pub fn validate(&self) -> Result<(), GoalError> {
        validate_execution_target(&self.device_id, &self.execution_target)?;
        if let Some(wait) = &self.work_wait {
            wait.validate()?;
            if wait.goal_id != self.goal_id
                || wait.input_revision != self.input_revision
                || wait.goal_revision != self.goal_revision
            {
                return Err(GoalError::InvalidState);
            }
        }
        if self.schema_version != GOAL_SCHEMA_VERSION
            || self.input_revision == 0
            || self.goal_revision == 0
            || self
                .user_reply_floor_revision
                .is_some_and(|floor| floor > self.input_revision)
            || self.state_version == 0
            || self.created_at_unix_ms == 0
            || self.updated_at_unix_ms < self.created_at_unix_ms
            || self.deadline_unix_ms <= self.created_at_unix_ms
            || self.used.checked_add(self.reserved).is_none()
            || (self.state == GoalState::Running) != (self.reserved.slices == 1)
            || self.device_wait_attempts > 7
            || self.model_wait_attempts > 7
            || (self.state == GoalState::Waiting(GoalWaitReason::Device))
                != (self.device_wait_attempts > 0)
            || (self.state == GoalState::Waiting(GoalWaitReason::Model)
                && self.model_wait_attempts == 0)
            || (self.model_wait_attempts > 0
                && !matches!(
                    self.state,
                    GoalState::Queued
                        | GoalState::Running
                        | GoalState::Waiting(GoalWaitReason::Model)
                ))
        {
            return Err(GoalError::InvalidState);
        }
        if self.budget_reservations.len() + self.independent_reservations.len()
            > MAX_BUDGET_RESERVATIONS
            || self.budget_settlements.len() > MAX_RETAINED_SETTLEMENTS
            || self.independent_settlements.len() > MAX_RETAINED_SETTLEMENTS
        {
            return Err(GoalError::InvalidState);
        }
        for (id, usage) in self
            .independent_reservations
            .iter()
            .chain(self.independent_settlements.iter())
        {
            valid_id(id)?;
            if usage.slices != 0
                || (self.independent_reservations.contains_key(id)
                    && *usage == GoalUsage::default())
                || self.budget_reservations.contains_key(id)
                || self.budget_settlements.contains_key(id)
                || (self.independent_reservations.contains_key(id)
                    && self.independent_settlements.contains_key(id))
            {
                return Err(GoalError::InvalidState);
            }
        }
        self.used
            .checked_add(self.reserved)
            .and_then(|usage| usage.checked_add(self.independent_reserved_usage().ok()?))
            .ok_or(GoalError::ArithmeticOverflow)?;
        if self
            .device_unavailable_since_unix_ms
            .is_some_and(|since| self.state.is_terminal() || since < self.created_at_unix_ms)
        {
            return Err(GoalError::InvalidState);
        }
        if self.seen_result_fingerprints.len() > 512
            || self.seen_result_fingerprints.iter().any(|fingerprint| {
                fingerprint.len() != 64 || !fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        {
            return Err(GoalError::InvalidState);
        }
        let mut reserved = GoalUsage {
            slices: self.reserved.slices,
            ..GoalUsage::default()
        };
        for (id, usage) in &self.budget_reservations {
            valid_id(id)?;
            if usage.slices != 0 || self.budget_settlements.contains_key(id) {
                return Err(GoalError::InvalidState);
            }
            reserved = reserved
                .checked_add(*usage)
                .ok_or(GoalError::ArithmeticOverflow)?;
        }
        if reserved != self.reserved {
            return Err(GoalError::InvalidState);
        }
        for (id, _) in self.budget_settlements.iter() {
            valid_id(id)?;
        }
        for id in [
            &self.goal_id,
            &self.conversation_id,
            &self.owner_id,
            &self.source_message_id,
            &self.original_source_message_id,
        ] {
            valid_id(id)?;
        }
        self.opening.validate()?;
        if let Some(previous) = &self.previous_completion {
            previous.validate()?;
            if previous.goal_id == self.goal_id {
                return Err(GoalError::InvalidIdentity);
            }
        }
        self.model_binding.validate()?;
        self.limits.validate()?;
        if self.goal_text.trim().is_empty()
            || self.goal_text.chars().count() > 16 * 1_024
            || self.original_goal_text.trim().is_empty()
            || self.original_goal_text.chars().count() > 16 * 1_024
        {
            return Err(GoalError::InvalidIdentity);
        }
        if let Some(checkpoint) = &self.checkpoint {
            checkpoint.validate()?;
            if checkpoint.segment_seq > self.slice_seq {
                return Err(GoalError::InvalidState);
            }
        }
        Ok(())
    }

    pub fn status_code(&self) -> &'static str {
        match self.state {
            GoalState::Queued => "queued",
            GoalState::Running => "running",
            GoalState::Waiting(GoalWaitReason::OwnerQuestion) => "waiting_owner_question",
            GoalState::Waiting(GoalWaitReason::Approval) => "waiting_approval",
            GoalState::Waiting(GoalWaitReason::Work) => "waiting_work",
            GoalState::Waiting(GoalWaitReason::Device) => "waiting_device",
            GoalState::Waiting(GoalWaitReason::Model) => "waiting_model",
            GoalState::Waiting(GoalWaitReason::User) => "waiting_user",
            GoalState::Paused(_) => "paused",
            GoalState::Blocked => "blocked",
            GoalState::Completed => "completed",
            GoalState::Failed => "failed",
            GoalState::Cancelled => "cancelled",
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        goal_id: String,
        conversation_id: String,
        owner_id: String,
        execution_target: crate::dynamic_run::AgentInputTarget,
        device_id: String,
        goal_text: String,
        source_message_id: String,
        opening: GoalOpening,
        model_binding: GoalModelBinding,
        input_revision: u64,
        created_at_unix_ms: u64,
        limits: GoalLimits,
    ) -> Result<Self, GoalError> {
        limits.validate()?;
        validate_execution_target(&device_id, &execution_target)?;
        for id in [&goal_id, &conversation_id, &owner_id, &source_message_id] {
            valid_id(id)?;
        }
        model_binding.validate()?;
        opening.validate()?;
        if goal_text.trim().is_empty()
            || goal_text.chars().count() > 16 * 1_024
            || input_revision == 0
            || created_at_unix_ms == 0
        {
            return Err(GoalError::InvalidIdentity);
        }
        let deadline_unix_ms = i64::MAX as u64;
        Ok(Self {
            schema_version: GOAL_SCHEMA_VERSION,
            goal_id,
            conversation_id,
            owner_id,
            device_id,
            execution_target,
            original_goal_text: goal_text.clone(),
            original_source_message_id: source_message_id.clone(),
            goal_text,
            source_message_id,
            opening,
            previous_completion: None,
            model_binding,
            input_revision,
            goal_revision: 1,
            user_reply_floor_revision: None,
            snapshot_wake: None,
            state: GoalState::Queued,
            state_version: 1,
            slice_seq: 0,
            limits,
            used: GoalUsage::default(),
            reserved: GoalUsage::default(),
            budget_reservations: BTreeMap::new(),
            budget_settlements: SettlementLedger::default(),
            independent_reservations: BTreeMap::new(),
            independent_settlements: SettlementLedger::default(),
            seen_result_fingerprints: BTreeSet::new(),
            stalled_slices: 0,
            created_at_unix_ms,
            deadline_unix_ms,
            next_attempt_unix_ms: None,
            device_wait_attempts: 0,
            device_unavailable_since_unix_ms: None,
            model_wait_attempts: 0,
            lease_epoch: 0,
            status_reason: None,
            work_wait: None,
            checkpoint: None,
            text_sources: GoalTextSources::default(),
            last_progress_event_seq: None,
            updated_at_unix_ms: created_at_unix_ms,
        })
    }

    /// Bind a new run to the immutable outcome of a completed run in the same
    /// owner conversation. The caller loads the predecessor under its write
    /// transaction so a model or browser cannot forge the completion result.
    pub fn with_previous_completed(mut self, previous: &GoalRun) -> Result<Self, GoalError> {
        self.validate()?;
        if self.previous_completion.is_some() || previous.goal_id == self.goal_id {
            return Err(GoalError::InvalidState);
        }
        self.previous_completion = Some(GoalCompletionReference::from_completed(
            previous,
            &self.conversation_id,
            &self.owner_id,
            &self.device_id,
        )?);
        self.validate()?;
        Ok(self)
    }

    pub fn available_for(&self, delta: GoalUsage) -> Result<(), GoalError> {
        let projected = self
            .used
            .checked_add(self.reserved)
            .and_then(|usage| usage.checked_add(self.independent_reserved_usage().ok()?))
            .and_then(|total| total.checked_add(delta))
            .ok_or(GoalError::ArithmeticOverflow)?;
        if projected.fits(self.limits) {
            Ok(())
        } else {
            Err(GoalError::BudgetExceeded)
        }
    }

    pub fn exhausted_dimension(
        &self,
        delta: GoalUsage,
    ) -> Result<crate::subagent::budget::BudgetDimension, GoalError> {
        use crate::subagent::budget::BudgetDimension;
        let projected = self
            .used
            .checked_add(self.reserved)
            .and_then(|usage| usage.checked_add(self.independent_reserved_usage().ok()?))
            .and_then(|usage| usage.checked_add(delta))
            .ok_or(GoalError::ArithmeticOverflow)?;
        Ok(if projected.active_time_ms > self.limits.active_time_ms {
            BudgetDimension::ActiveTime
        } else if projected
            .total_tokens()
            .ok_or(GoalError::ArithmeticOverflow)?
            > self.limits.model_tokens
        {
            BudgetDimension::ModelTokens
        } else if projected.model_calls > self.limits.model_calls {
            BudgetDimension::ModelCalls
        } else if projected.tool_calls > self.limits.tool_calls {
            BudgetDimension::ToolCalls
        } else if projected.slices > self.limits.slices {
            BudgetDimension::Slices
        } else {
            BudgetDimension::LedgerCapacity
        })
    }

    pub fn next_slice_budget_available(&self) -> bool {
        self.available_for(GoalUsage {
            input_tokens: 1,
            model_calls: 1,
            slices: 1,
            active_time_ms: 1,
            ..GoalUsage::default()
        })
        .is_ok()
    }

    /// Refresh effective platform limits without resetting already incurred
    /// usage. Lowered limits stop the next reservation or segment claim.
    pub fn apply_budget_policy(&mut self, policy: &GoalBudgetPolicy) -> Result<(), GoalError> {
        self.limits = crate::goal_budget::effective_limits(policy)?;
        self.deadline_unix_ms =
            crate::goal_budget::deadline_unix_ms(policy, self.created_at_unix_ms)?;
        self.validate()
    }

    pub fn effective_budget_limits(&self) -> GoalBudgetLimits {
        GoalBudgetLimits {
            active_time_ms: (self.limits.active_time_ms != u64::MAX)
                .then_some(self.limits.active_time_ms),
            deadline_ms: (self.deadline_unix_ms != i64::MAX as u64).then_some(
                self.deadline_unix_ms
                    .saturating_sub(self.created_at_unix_ms),
            ),
            model_tokens: (self.limits.model_tokens != u64::MAX)
                .then_some(self.limits.model_tokens),
            model_calls: (self.limits.model_calls != u32::MAX).then_some(self.limits.model_calls),
            tool_calls: (self.limits.tool_calls != u32::MAX).then_some(self.limits.tool_calls),
            slices: (self.limits.slices != u32::MAX).then_some(self.limits.slices),
            stalled_slices: (self.limits.stalled_slices != u32::MAX)
                .then_some(self.limits.stalled_slices),
        }
    }

    pub fn reserve_with_id(
        &mut self,
        id: &str,
        delta: GoalUsage,
        now_unix_ms: u64,
    ) -> Result<bool, GoalError> {
        valid_id(id)?;
        if self.state != GoalState::Running
            || now_unix_ms < self.updated_at_unix_ms
            || now_unix_ms >= self.deadline_unix_ms
            || delta.slices != 0
            || delta == GoalUsage::default()
            || self.independent_reservations.contains_key(id)
            || self.independent_settlements.contains_key(id)
        {
            return Err(GoalError::InvalidState);
        }
        if let Some(existing) = self.budget_reservations.get(id) {
            return if *existing == delta {
                Ok(false)
            } else {
                Err(GoalError::InvalidState)
            };
        }
        if self.budget_settlements.contains_key(id) {
            return Err(GoalError::InvalidState);
        }
        // Full in-flight reservations stop new work the same way an exhausted
        // budget does: the segment can still settle, recover or be cancelled.
        if self.budget_reservations.len() + self.independent_reservations.len()
            >= MAX_BUDGET_RESERVATIONS
        {
            return Err(GoalError::BudgetExceeded);
        }
        self.available_for(delta)?;
        self.reserved = self
            .reserved
            .checked_add(delta)
            .ok_or(GoalError::ArithmeticOverflow)?;
        self.budget_reservations.insert(id.to_owned(), delta);
        self.state_version = self
            .state_version
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        self.updated_at_unix_ms = now_unix_ms;
        Ok(true)
    }

    fn independent_reserved_usage(&self) -> Result<GoalUsage, GoalError> {
        self.independent_reservations
            .values()
            .try_fold(GoalUsage::default(), |sum, usage| {
                sum.checked_add(*usage).ok_or(GoalError::ArithmeticOverflow)
            })
    }

    /// The host proves current source admission in the same transaction.
    /// Original allocation authority, not the current main segment lease,
    /// determines whether an independent call may reserve this shared budget.
    pub fn reserve_independent_with_id(
        &mut self,
        id: &str,
        upper: GoalUsage,
        now_unix_ms: u64,
    ) -> Result<bool, GoalError> {
        valid_id(id)?;
        if now_unix_ms >= self.deadline_unix_ms {
            return Err(GoalError::DeadlineReached);
        }
        if self.state.is_terminal()
            || now_unix_ms < self.updated_at_unix_ms
            || upper.slices != 0
            || (upper.model_calls == 0 && upper.tool_calls == 0)
            || self.budget_reservations.contains_key(id)
            || self.budget_settlements.contains_key(id)
        {
            return Err(GoalError::InvalidState);
        }
        if let Some(existing) = self.independent_reservations.get(id) {
            return if *existing == upper {
                Ok(false)
            } else {
                Err(GoalError::InvalidState)
            };
        }
        if self.independent_settlements.contains_key(id) {
            return Err(GoalError::InvalidState);
        }
        if self.budget_reservations.len() + self.independent_reservations.len()
            >= MAX_BUDGET_RESERVATIONS
        {
            return Err(GoalError::BudgetExceeded);
        }
        self.available_for(upper)?;
        let version = self
            .state_version
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        self.independent_reservations.insert(id.to_owned(), upper);
        self.state_version = version;
        self.updated_at_unix_ms = now_unix_ms;
        Ok(true)
    }

    /// Atomically replace an unstarted independent reservation (used during
    /// steering takeover when the unsent call's upper bound changed) without
    /// creating a fake settlement. Restores the previous reservation on error.
    pub fn replace_unstarted_independent_with_id(
        &mut self,
        id: &str,
        new_upper: GoalUsage,
        now_unix_ms: u64,
    ) -> Result<bool, GoalError> {
        valid_id(id)?;
        if self.independent_settlements.contains_key(id) {
            return Err(GoalError::InvalidState);
        }
        let Some(previous) = self.independent_reservations.remove(id) else {
            return self.reserve_independent_with_id(id, new_upper, now_unix_ms);
        };
        if previous == new_upper {
            self.independent_reservations
                .insert(id.to_owned(), previous);
            return Ok(false);
        }
        match self.reserve_independent_with_id(id, new_upper, now_unix_ms) {
            Ok(changed) => Ok(changed),
            Err(err) => {
                self.independent_reservations
                    .insert(id.to_owned(), previous);
                Err(err)
            }
        }
    }

    /// Known physical usage may arrive after the source closes and may exceed an
    /// estimate. Keep the incurred facts; subsequent reservations fail on totals.
    pub fn settle_independent_with_id(
        &mut self,
        id: &str,
        actual: GoalUsage,
        now_unix_ms: u64,
    ) -> Result<bool, GoalError> {
        self.settle_independent_fact(id, actual, now_unix_ms, false)
    }

    /// The host proves there is no durable provider-start boundary under the
    /// original root/control locks. This refunds only an unstarted model call.
    pub fn release_unstarted_independent_model_with_id(
        &mut self,
        id: &str,
        now_unix_ms: u64,
    ) -> Result<bool, GoalError> {
        self.settle_independent_fact(id, GoalUsage::default(), now_unix_ms, true)
    }

    /// Releases an independent model reservation aborted by the deferred input
    /// safety gate, even if a provider-start boundary was already recorded.
    pub fn release_speculative_aborted_independent_model_with_id(
        &mut self,
        id: &str,
        now_unix_ms: u64,
    ) -> Result<bool, GoalError> {
        self.settle_independent_fact(id, GoalUsage::default(), now_unix_ms, true)
    }

    fn settle_independent_fact(
        &mut self,
        id: &str,
        actual: GoalUsage,
        now_unix_ms: u64,
        unstarted_model: bool,
    ) -> Result<bool, GoalError> {
        valid_id(id)?;
        if let Some(existing) = self.independent_settlements.get(id) {
            return if *existing == actual {
                Ok(false)
            } else {
                Err(GoalError::InvalidState)
            };
        }
        let upper = self
            .independent_reservations
            .get(id)
            .ok_or(GoalError::InvalidState)?;
        if now_unix_ms < self.updated_at_unix_ms
            || actual.slices != 0
            || if unstarted_model {
                actual != GoalUsage::default() || upper.model_calls != 1 || upper.tool_calls != 0
            } else {
                actual.model_calls != upper.model_calls || actual.tool_calls != upper.tool_calls
            }
        {
            return Err(GoalError::InvalidState);
        }
        let used = self
            .used
            .checked_add(actual)
            .ok_or(GoalError::ArithmeticOverflow)?;
        let version = self
            .state_version
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        self.independent_reservations.remove(id);
        self.independent_settlements.insert(id.to_owned(), actual);
        self.used = used;
        self.state_version = version;
        self.updated_at_unix_ms = now_unix_ms;
        Ok(true)
    }

    pub fn settle_with_id(
        &mut self,
        id: &str,
        actual: GoalUsage,
        now_unix_ms: u64,
    ) -> Result<bool, GoalError> {
        valid_id(id)?;
        if let Some(existing) = self.budget_settlements.get(id) {
            return if *existing == actual {
                Ok(false)
            } else {
                Err(GoalError::InvalidState)
            };
        }
        if self.state != GoalState::Running || now_unix_ms < self.updated_at_unix_ms {
            return Err(GoalError::InvalidState);
        }
        let reserved = *self
            .budget_reservations
            .get(id)
            .ok_or(GoalError::InvalidState)?;
        // Actual model usage can exceed the reservation upper bound; settle the
        // true usage and release the reservation instead of stranding it open.
        let remaining = self
            .reserved
            .checked_sub(reserved)
            .ok_or(GoalError::InvalidState)?;
        let next = self
            .used
            .checked_add(actual)
            .ok_or(GoalError::ArithmeticOverflow)?;
        next.checked_add(remaining)
            .ok_or(GoalError::ArithmeticOverflow)?;
        self.reserved = remaining;
        self.used = next;
        self.budget_reservations.remove(id);
        self.budget_settlements.insert(id.to_owned(), actual);
        self.state_version = self
            .state_version
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        self.updated_at_unix_ms = now_unix_ms;
        Ok(true)
    }

    /// Moves the goal to the owner's `current` model before a slice is
    /// claimed in the same transaction; another gateway family is stale.
    pub fn rebind_model(&mut self, current: &GoalModelBinding) -> Result<(), GoalError> {
        if !self.model_binding.follows(current) {
            return Err(GoalError::StaleRevision);
        }
        self.model_binding = current.clone();
        Ok(())
    }

    pub fn claim_slice(&mut self, now_unix_ms: u64) -> Result<(u32, u64), GoalError> {
        if !self.state.can_claim() {
            return Err(GoalError::InvalidState);
        }
        if now_unix_ms >= self.deadline_unix_ms {
            return Err(GoalError::DeadlineReached);
        }
        if self
            .next_attempt_unix_ms
            .is_some_and(|next| now_unix_ms < next)
        {
            return Err(GoalError::InvalidState);
        }
        if !self.next_slice_budget_available() {
            return Err(GoalError::BudgetExceeded);
        }
        let slice_seq = self
            .slice_seq
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        let lease_epoch = self
            .lease_epoch
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        let reserved_slices = self
            .reserved
            .slices
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        let state_version = self
            .state_version
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        self.slice_seq = slice_seq;
        self.lease_epoch = lease_epoch;
        self.reserved.slices = reserved_slices;
        self.device_unavailable_since_unix_ms = None;
        self.next_attempt_unix_ms = None;
        self.state = GoalState::Running;
        self.state_version = state_version;
        self.status_reason = None;
        self.updated_at_unix_ms = now_unix_ms;
        Ok((self.slice_seq, self.lease_epoch))
    }

    pub fn require_fence(
        &self,
        input_revision: u64,
        goal_revision: u64,
        lease_epoch: u64,
    ) -> Result<(), GoalError> {
        if self.input_revision != input_revision || self.goal_revision != goal_revision {
            return Err(GoalError::StaleRevision);
        }
        if self.state != GoalState::Running || self.lease_epoch != lease_epoch {
            return Err(GoalError::StaleLease);
        }
        Ok(())
    }

    /// Deduplicate observed results over the entire goal, including after
    /// conversation-history compression. The caller must derive these digests
    /// from actual settled tool receipts, never the model's progress statement.
    pub fn observe_result_fingerprints(
        &mut self,
        fingerprints: &[String],
    ) -> Result<bool, GoalError> {
        if self.state != GoalState::Running {
            return Err(GoalError::InvalidState);
        }
        let mut newly_seen = false;
        for fingerprint in fingerprints {
            if fingerprint.len() != 64 || !fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return Err(GoalError::InvalidIdentity);
            }
            if !self.seen_result_fingerprints.contains(fingerprint) {
                if self.seen_result_fingerprints.len() >= 512 {
                    return Err(GoalError::BudgetExceeded);
                }
                self.seen_result_fingerprints.insert(fingerprint.clone());
                newly_seen = true;
            }
        }
        Ok(newly_seen)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finish_slice(
        &mut self,
        input_revision: u64,
        goal_revision: u64,
        lease_epoch: u64,
        control: &GoalControl,
        progressed: bool,
        no_pending_work: bool,
        checkpoint_event_seq: u64,
        protected_attachment_ids: Vec<String>,
        now_unix_ms: u64,
    ) -> Result<(), GoalError> {
        self.require_fence(input_revision, goal_revision, lease_epoch)?;
        control.validate()?;
        if self.reserved.slices != 1 || !self.budget_reservations.is_empty() {
            return Err(GoalError::InvalidState);
        }
        if matches!(control, GoalControl::Complete { .. }) && !no_pending_work {
            return Err(GoalError::InvalidState);
        }
        if matches!(control, GoalControl::WaitForWork { wait, .. } if !wait.matches(self, wait.control_revision))
        {
            return Err(GoalError::InvalidState);
        }
        if now_unix_ms < self.updated_at_unix_ms
            || checkpoint_event_seq == 0
            || self
                .checkpoint
                .as_ref()
                .is_some_and(|last| checkpoint_event_seq <= last.event_seq)
        {
            return Err(GoalError::InvalidState);
        }
        let (summary, evidence_ids) = match control {
            GoalControl::WaitForWork { wait, message } => {
                (message.clone(), vec![wait.wait_id.clone()])
            }
            GoalControl::Continue { progress, .. } => (progress.clone(), Vec::new()),
            GoalControl::Wait { reference_id, .. } => (
                format!("Waiting for {reference_id}"),
                vec![reference_id.clone()],
            ),
            GoalControl::Complete {
                evidence_ids,
                summary,
            } => (summary.clone(), evidence_ids.clone()),
            GoalControl::Blocked { reason } => (reason.clone(), Vec::new()),
        };
        let checkpoint = GoalCheckpoint {
            segment_seq: self.slice_seq,
            event_seq: checkpoint_event_seq,
            summary,
            evidence_ids,
            protected_attachment_ids,
        };
        checkpoint.validate()?;
        let used_slices = self
            .used
            .slices
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        let state_version = self
            .state_version
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        let stalled_slices = if progressed || !matches!(control, GoalControl::Continue { .. }) {
            self.stalled_slices
        } else {
            self.stalled_slices
                .checked_add(1)
                .ok_or(GoalError::ArithmeticOverflow)?
        };
        self.used.slices = used_slices;
        self.reserved.slices = 0;
        self.state_version = state_version;
        self.stalled_slices = if progressed { 0 } else { stalled_slices };
        let next_slice_budget_available = self.next_slice_budget_available();
        self.state = match control {
            GoalControl::Continue { .. } if !next_slice_budget_available => {
                GoalState::Paused(GoalPauseReason::Budget)
            }
            GoalControl::Continue { .. } if self.stalled_slices >= self.limits.stalled_slices => {
                GoalState::Paused(GoalPauseReason::Stalled)
            }
            GoalControl::Continue { .. } => GoalState::Queued,
            GoalControl::WaitForWork { .. } => GoalState::Waiting(GoalWaitReason::Work),
            GoalControl::Wait { reason, .. } => GoalState::Waiting(*reason),
            GoalControl::Complete { .. } => GoalState::Completed,
            GoalControl::Blocked { .. } => GoalState::Blocked,
        };
        if self.state == GoalState::Waiting(GoalWaitReason::User) {
            self.user_reply_floor_revision = Some(self.input_revision);
        }
        if self.state == GoalState::Waiting(GoalWaitReason::Device) {
            self.device_unavailable_since_unix_ms
                .get_or_insert(now_unix_ms);
            self.device_wait_attempts = 1;
            self.next_attempt_unix_ms = Some(self.next_device_check(now_unix_ms));
        } else {
            self.device_wait_attempts = 0;
            self.next_attempt_unix_ms = None;
        }
        self.model_wait_attempts = 0;
        self.status_reason = match control {
            GoalControl::WaitForWork { wait, .. } => Some(wait.wait_id.clone()),
            GoalControl::Continue { next_step, .. } => Some(next_step.clone()),
            GoalControl::Wait { reference_id, .. } => Some(reference_id.clone()),
            GoalControl::Complete { summary, .. } => Some(summary.clone()),
            GoalControl::Blocked { reason } => Some(reason.clone()),
        };
        if self.state == GoalState::Paused(GoalPauseReason::Budget) {
            self.status_reason = Some("budget_exhausted".into());
        }
        if let GoalControl::WaitForWork { wait, .. } = control {
            self.work_wait = Some(wait.clone());
        }
        // The caller records where the control's text came from.
        self.text_sources.checkpoint = CheckpointSource::Unproven;
        self.checkpoint = Some(checkpoint);
        if progressed {
            self.last_progress_event_seq = Some(checkpoint_event_seq);
        }
        self.updated_at_unix_ms = now_unix_ms;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finish_paused_slice(
        &mut self,
        input_revision: u64,
        goal_revision: u64,
        lease_epoch: u64,
        reason: GoalPauseReason,
        checkpoint_event_seq: u64,
        protected_attachment_ids: Vec<String>,
        now_unix_ms: u64,
    ) -> Result<(), GoalError> {
        self.require_fence(input_revision, goal_revision, lease_epoch)?;
        if self.reserved.slices != 1
            || !self.budget_reservations.is_empty()
            || now_unix_ms < self.updated_at_unix_ms
            || checkpoint_event_seq == 0
            || self
                .checkpoint
                .as_ref()
                .is_some_and(|last| checkpoint_event_seq <= last.event_seq)
        {
            return Err(GoalError::InvalidState);
        }
        let checkpoint = GoalCheckpoint {
            segment_seq: self.slice_seq,
            event_seq: checkpoint_event_seq,
            summary: format!("Segment paused: {}", reason.as_str()),
            evidence_ids: Vec::new(),
            protected_attachment_ids,
        };
        checkpoint.validate()?;
        self.used.slices = self
            .used
            .slices
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        self.reserved.slices = 0;
        self.state_version = self
            .state_version
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        self.state = GoalState::Paused(reason);
        self.status_reason = Some(reason.as_str().into());
        self.next_attempt_unix_ms = None;
        self.model_wait_attempts = 0;
        self.text_sources.checkpoint = CheckpointSource::Server;
        self.checkpoint = Some(checkpoint);
        self.updated_at_unix_ms = now_unix_ms;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finish_admission_rejected_slice(
        &mut self,
        input_revision: u64,
        goal_revision: u64,
        lease_epoch: u64,
        rejection: crate::subagent::reservation::CallRejection,
        checkpoint_event_seq: u64,
        protected_attachment_ids: Vec<String>,
        now_unix_ms: u64,
    ) -> Result<(), GoalError> {
        use crate::subagent::reservation::CallRejection;
        let reason = match rejection {
            CallRejection::Budget(_) => GoalPauseReason::Budget,
            _ => GoalPauseReason::Recovery,
        };
        self.finish_paused_slice(
            input_revision,
            goal_revision,
            lease_epoch,
            reason,
            checkpoint_event_seq,
            protected_attachment_ids,
            now_unix_ms,
        )?;
        let label = match rejection {
            CallRejection::Budget(dimension) => dimension.reason(),
            CallRejection::SourceExpired => {
                self.state = GoalState::Failed;
                "absolute_deadline_reached"
            }
        };
        self.status_reason = Some(label.into());
        self.text_sources.checkpoint = CheckpointSource::Server;
        if let Some(checkpoint) = &mut self.checkpoint {
            checkpoint.summary = rejection.message().into();
        }
        self.validate()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finish_model_wait_slice(
        &mut self,
        input_revision: u64,
        goal_revision: u64,
        lease_epoch: u64,
        retry_after_unix_ms: Option<u64>,
        checkpoint_event_seq: u64,
        protected_attachment_ids: Vec<String>,
        now_unix_ms: u64,
    ) -> Result<(), GoalError> {
        let prior_attempts = self.model_wait_attempts;
        self.finish_paused_slice(
            input_revision,
            goal_revision,
            lease_epoch,
            GoalPauseReason::Recovery,
            checkpoint_event_seq,
            protected_attachment_ids,
            now_unix_ms,
        )?;
        if now_unix_ms >= self.deadline_unix_ms {
            self.state = GoalState::Failed;
            self.status_reason = Some("absolute_deadline_reached".into());
        } else if self
            .available_for(GoalUsage {
                slices: 1,
                model_calls: 1,
                ..GoalUsage::default()
            })
            .is_err()
        {
            self.state = GoalState::Paused(GoalPauseReason::Budget);
            self.status_reason = Some("budget_exhausted".into());
        } else {
            self.model_wait_attempts = prior_attempts.saturating_add(1).clamp(1, 7);
            self.state = GoalState::Waiting(GoalWaitReason::Model);
            self.next_attempt_unix_ms =
                Some(self.next_model_check(now_unix_ms, retry_after_unix_ms));
            self.status_reason = Some("model_temporarily_unavailable".into());
        }
        if let Some(checkpoint) = &mut self.checkpoint {
            checkpoint.summary = self.status_reason.clone().ok_or(GoalError::InvalidState)?;
        }
        self.validate()?;
        Ok(())
    }

    pub fn finish_blocked_model_slice(
        &mut self,
        input_revision: u64,
        goal_revision: u64,
        lease_epoch: u64,
        checkpoint_event_seq: u64,
        protected_attachment_ids: Vec<String>,
        now_unix_ms: u64,
    ) -> Result<(), GoalError> {
        self.finish_paused_slice(
            input_revision,
            goal_revision,
            lease_epoch,
            GoalPauseReason::Recovery,
            checkpoint_event_seq,
            protected_attachment_ids,
            now_unix_ms,
        )?;
        self.state = GoalState::Blocked;
        self.status_reason = Some("model_request_rejected".into());
        if let Some(checkpoint) = &mut self.checkpoint {
            checkpoint.summary = "model_request_rejected".into();
        }
        self.validate()?;
        Ok(())
    }

    /// Fence a crashed segment after the action ledger has settled its session.
    /// Unknown usage is charged at the reserved upper bound. A reconciled,
    /// result-known session can be queued for a new segment; otherwise it stays
    /// paused for an owner to resolve the unknown action.
    pub fn recover_interrupted_slice(
        &mut self,
        safe_to_resume: bool,
        now_unix_ms: u64,
    ) -> Result<(), GoalError> {
        if self.state != GoalState::Running
            || self.reserved.slices != 1
            || now_unix_ms < self.updated_at_unix_ms
        {
            return Err(GoalError::InvalidState);
        }
        let charge = self.reserved;
        self.used = self
            .used
            .checked_add(charge)
            .ok_or(GoalError::ArithmeticOverflow)?;
        self.reserved = GoalUsage::default();
        self.budget_settlements
            .append(&mut self.budget_reservations);
        self.lease_epoch = self
            .lease_epoch
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        self.state_version = self
            .state_version
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        self.state = if now_unix_ms >= self.deadline_unix_ms {
            GoalState::Failed
        } else if safe_to_resume
            && self
                .available_for(GoalUsage {
                    slices: 1,
                    ..GoalUsage::default()
                })
                .is_ok()
        {
            GoalState::Queued
        } else {
            GoalState::Paused(if safe_to_resume {
                GoalPauseReason::Budget
            } else {
                GoalPauseReason::Recovery
            })
        };
        self.status_reason = Some(
            match self.state {
                GoalState::Queued => "recovered_after_reconciliation",
                GoalState::Failed => "absolute_deadline_reached",
                GoalState::Paused(GoalPauseReason::Budget) => "budget_exhausted",
                _ => "reconcile_interrupted_work",
            }
            .into(),
        );
        self.next_attempt_unix_ms = None;
        self.model_wait_attempts = 0;
        self.updated_at_unix_ms = now_unix_ms;
        self.validate()?;
        Ok(())
    }

    pub fn revise_input(&mut self, next_revision: u64, now_unix_ms: u64) -> Result<(), GoalError> {
        if self.state.is_terminal()
            || self.input_revision.checked_add(1) != Some(next_revision)
            || now_unix_ms < self.updated_at_unix_ms
        {
            return Err(GoalError::InvalidState);
        }
        let state_version = self
            .state_version
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        let prior_state = self.state;
        let prior_status_reason = self.status_reason.clone();
        let interrupted = self.state == GoalState::Running;
        let awaiting_work = self.state == GoalState::Waiting(GoalWaitReason::Work);
        let uncertain_budget = !self.budget_reservations.is_empty();
        let charge = self.budget_reservations.values().try_fold(
            GoalUsage {
                slices: u32::from(interrupted),
                ..GoalUsage::default()
            },
            |total, reservation| {
                total
                    .checked_add(*reservation)
                    .ok_or(GoalError::ArithmeticOverflow)
            },
        )?;
        let next_used = self
            .used
            .checked_add(charge)
            .ok_or(GoalError::ArithmeticOverflow)?;
        let next_reserved = self
            .reserved
            .checked_sub(charge)
            .ok_or(GoalError::InvalidState)?;
        let over_budget = !next_used
            .checked_add(next_reserved)
            .is_some_and(|usage| usage.fits(self.limits));
        self.used = next_used;
        self.reserved = next_reserved;
        self.budget_settlements
            .append(&mut self.budget_reservations);
        if interrupted {
            // The claimed slice was entered even if its result is now stale.
            // Reserve upper bounds become conservative usage when the old
            // owner is fenced. They cannot be silently refunded or replayed.
            self.lease_epoch = self
                .lease_epoch
                .checked_add(1)
                .ok_or(GoalError::ArithmeticOverflow)?;
        }
        self.work_wait = None;
        self.input_revision = next_revision;
        self.state_version = state_version;
        self.state = if now_unix_ms >= self.deadline_unix_ms {
            self.device_unavailable_since_unix_ms = None;
            GoalState::Failed
        } else if interrupted
            || awaiting_work
            || uncertain_budget
            || prior_state == GoalState::Paused(GoalPauseReason::Recovery)
        {
            GoalState::Paused(GoalPauseReason::Recovery)
        } else if over_budget {
            GoalState::Paused(GoalPauseReason::Budget)
        } else if let GoalState::Paused(reason) = prior_state {
            GoalState::Paused(reason)
        } else {
            // A new message is evidence for clarification, never an implicit
            // goal-text revision or permission to resume background work.
            GoalState::Waiting(GoalWaitReason::User)
        };
        if self.state == GoalState::Waiting(GoalWaitReason::User)
            && prior_state != GoalState::Waiting(GoalWaitReason::User)
        {
            // An unsolicited message stops work, then the agent asks what
            // should change. This message alone is not a goal revision request.
            self.user_reply_floor_revision = Some(next_revision);
        }
        self.next_attempt_unix_ms = None;
        self.device_wait_attempts = 0;
        self.model_wait_attempts = 0;
        self.status_reason = match self.state {
            GoalState::Failed => Some("absolute_deadline_reached".into()),
            GoalState::Paused(GoalPauseReason::Recovery) => {
                Some("reconcile_interrupted_work".into())
            }
            GoalState::Paused(GoalPauseReason::Budget) => Some("budget_exhausted".into()),
            GoalState::Paused(_) => prior_status_reason,
            GoalState::Waiting(GoalWaitReason::User) => {
                Some("new_user_input_requires_goal_review".into())
            }
            _ => None,
        };
        self.updated_at_unix_ms = now_unix_ms;
        Ok(())
    }

    /// Transition a settled goal to a user-visible pause. A running segment
    /// must first be fenced and settled with its session in one transaction.
    pub fn pause_settled(
        &mut self,
        reason: GoalPauseReason,
        now_unix_ms: u64,
    ) -> Result<(), GoalError> {
        if self.state.is_terminal()
            || self.state == GoalState::Running
            || now_unix_ms < self.updated_at_unix_ms
        {
            return Err(GoalError::InvalidState);
        }
        self.state = GoalState::Paused(reason);
        self.state_version = self
            .state_version
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        self.next_attempt_unix_ms = None;
        self.device_wait_attempts = 0;
        self.device_unavailable_since_unix_ms = None;
        self.model_wait_attempts = 0;
        self.updated_at_unix_ms = now_unix_ms;
        Ok(())
    }

    /// Stop main planning without withdrawing the finite allocation already
    /// assigned to children. Main requests keep their conservative charge;
    /// delegation reservations and late receipts remain independent.
    pub fn stop_main_planning(&mut self, now_unix_ms: u64) -> Result<(), GoalError> {
        if self.state.is_terminal() {
            return Ok(());
        }
        if self.state == GoalState::Running {
            self.recover_interrupted_slice(false, now_unix_ms)?;
        } else {
            self.pause_settled(GoalPauseReason::Recovery, now_unix_ms)?;
        }
        if !self.state.is_terminal() {
            self.status_reason = Some("owner_stopped_main_planning".into());
        }
        self.validate()
    }

    pub fn can_propose_revision(&self, input_revision: u64) -> Result<(), GoalError> {
        if self.state != GoalState::Waiting(GoalWaitReason::User)
            || self.input_revision != input_revision
            || self
                .user_reply_floor_revision
                .is_none_or(|floor| input_revision <= floor)
        {
            return Err(GoalError::InvalidState);
        }
        Ok(())
    }

    pub fn approve_revision(
        &mut self,
        text: &str,
        source_message_id: &str,
        input_revision: u64,
        now_unix_ms: u64,
    ) -> Result<(), GoalError> {
        self.can_propose_revision(input_revision)?;
        valid_id(source_message_id)?;
        if text.trim().is_empty()
            || text.chars().count() > 16 * 1_024
            || now_unix_ms < self.updated_at_unix_ms
            || now_unix_ms >= self.deadline_unix_ms
        {
            return Err(GoalError::InvalidState);
        }
        self.work_wait = None;
        self.goal_text = text.to_owned();
        self.source_message_id = source_message_id.to_owned();
        self.goal_revision = self
            .goal_revision
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        self.state_version = self
            .state_version
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        self.state = GoalState::Queued;
        self.user_reply_floor_revision = None;
        self.status_reason = None;
        self.checkpoint = None;
        self.next_attempt_unix_ms = None;
        self.stalled_slices = 0;
        self.device_wait_attempts = 0;
        self.model_wait_attempts = 0;
        self.updated_at_unix_ms = now_unix_ms;
        self.validate()
    }

    /// Close only the unclaimed owner input that opened this cancelled goal.
    pub fn settle_cancelled_input(&self, session: &mut PersistedAgentSession) {
        if !self.cancelled_before_first_claim()
            || self.input_revision != session.input_revision
            || session.latest_input_seq <= session.handled_input_seq
        {
            return;
        }
        let mut inputs = session.conversation.iter().rev().filter(|message| {
            message.role == crate::chat::ChatRole::User
                && !crate::permission_resume::is_resume_control_message(message)
        });
        if inputs.next().is_some_and(|message| message.message_id == self.original_source_message_id && message.turn_id.is_none())
            // A failed prior turn can leave the watermark behind its already bound input.
            && (session.latest_input_seq - session.handled_input_seq == 1 || inputs.next().is_some_and(|prior| prior.turn_id.is_some()))
        {
            session.handled_input_seq = session.latest_input_seq;
        }
    }

    pub fn cancelled_before_first_claim(&self) -> bool {
        self.opening == GoalOpening::OwnerRequest
            && self.slice_seq == 0
            && self.state == GoalState::Cancelled
    }

    pub fn pause_for_changed_policy(&mut self, now_unix_ms: u64) -> Result<(), GoalError> {
        self.pause_settled(GoalPauseReason::Recovery, now_unix_ms)?;
        self.status_reason = Some(GOAL_POLICY_CHANGED.into());
        self.validate()
    }

    /// Do not claim a new slice while an earlier device action still needs
    /// reconciliation. The owner must see why the queued goal stopped.
    pub fn pause_for_unresolved_work(&mut self, now_unix_ms: u64) -> Result<(), GoalError> {
        if self.state != GoalState::Queued {
            return Err(GoalError::InvalidState);
        }
        self.pause_settled(GoalPauseReason::Recovery, now_unix_ms)?;
        self.status_reason = Some("reconcile_interrupted_work".into());
        self.validate()
    }

    pub fn block_model_before_claim(&mut self, now_unix_ms: u64) -> Result<(), GoalError> {
        if self.state != GoalState::Queued {
            return Err(GoalError::InvalidState);
        }
        self.pause_settled(GoalPauseReason::Recovery, now_unix_ms)?;
        self.state = GoalState::Blocked;
        self.status_reason = Some("model_request_rejected".into());
        self.validate()?;
        Ok(())
    }

    /// Apply an owner command after the store has fenced the conversation and
    /// established that no segment is running. The store writes the resulting
    /// goal, session version and audit event in one transaction.
    pub fn apply_owner_action(
        &mut self,
        action: GoalOwnerAction,
        now_unix_ms: u64,
    ) -> Result<(), GoalError> {
        match action {
            GoalOwnerAction::Pause => self.pause_settled(GoalPauseReason::Owner, now_unix_ms),
            GoalOwnerAction::Resume if self.state == GoalState::Waiting(GoalWaitReason::User) => {
                self.wake_from(GoalWaitReason::User, now_unix_ms)
            }
            GoalOwnerAction::Resume => self.resume_paused(false, now_unix_ms),
            GoalOwnerAction::RetryStalled
                if self.state == GoalState::Paused(GoalPauseReason::Stalled) =>
            {
                self.resume_paused(true, now_unix_ms)
            }
            GoalOwnerAction::RetryStalled => Err(GoalError::InvalidState),
            GoalOwnerAction::Cancel => self.cancel_settled(now_unix_ms),
        }
    }

    /// A wakeup only changes scheduling. The caller verifies the specific
    /// approval, work result, device or model condition before invoking it.
    pub fn wake_from(&mut self, reason: GoalWaitReason, now_unix_ms: u64) -> Result<(), GoalError> {
        if self.state != GoalState::Waiting(reason)
            || now_unix_ms < self.updated_at_unix_ms
            || now_unix_ms >= self.deadline_unix_ms
        {
            return Err(GoalError::InvalidState);
        }
        self.state = GoalState::Queued;
        self.state_version = self
            .state_version
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        if !matches!(reason, GoalWaitReason::Device | GoalWaitReason::Model) {
            self.snapshot_wake = Some((reason, self.state_version));
        }
        self.next_attempt_unix_ms = None;
        if reason == GoalWaitReason::Device {
            self.device_wait_attempts = 0;
            self.device_unavailable_since_unix_ms = None;
        }
        if reason == GoalWaitReason::User {
            self.user_reply_floor_revision = None;
        }
        self.status_reason = None;
        self.updated_at_unix_ms = now_unix_ms;
        Ok(())
    }

    /// Rotate an unresolved background wait behind other due goals without
    /// spending a planning slice or counting it as stalled progress.
    pub fn defer_work_recheck(&mut self, now_unix_ms: u64) -> Result<(), GoalError> {
        if self.state != GoalState::Waiting(GoalWaitReason::Work)
            || now_unix_ms < self.updated_at_unix_ms
            || now_unix_ms >= self.deadline_unix_ms
        {
            return Err(GoalError::InvalidState);
        }
        self.state_version = self
            .state_version
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        self.next_attempt_unix_ms =
            Some(now_unix_ms.saturating_add(5_000).min(self.deadline_unix_ms));
        self.updated_at_unix_ms = now_unix_ms;
        Ok(())
    }

    /// Device absence is a scheduler observation, not a spent work segment.
    /// Keep the goal out of the runnable FIFO until its bounded recheck time.
    pub fn wait_for_device(&mut self, now_unix_ms: u64) -> Result<(), GoalError> {
        if self.state != GoalState::Queued
            || now_unix_ms < self.updated_at_unix_ms
            || now_unix_ms >= self.deadline_unix_ms
        {
            return Err(GoalError::InvalidState);
        }
        self.state = GoalState::Waiting(GoalWaitReason::Device);
        self.state_version = self
            .state_version
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        self.model_wait_attempts = 0;
        self.device_wait_attempts = 1;
        self.device_unavailable_since_unix_ms
            .get_or_insert(now_unix_ms);
        self.next_attempt_unix_ms = Some(self.next_device_check(now_unix_ms));
        self.status_reason = Some("device_unavailable".into());
        self.updated_at_unix_ms = now_unix_ms;
        Ok(())
    }

    /// An offline recheck rotates the FIFO without consuming a slice or
    /// incrementing the stalled-segment count.
    pub fn defer_device_recheck(&mut self, now_unix_ms: u64) -> Result<(), GoalError> {
        if self.state != GoalState::Waiting(GoalWaitReason::Device)
            || now_unix_ms < self.updated_at_unix_ms
            || now_unix_ms >= self.deadline_unix_ms
        {
            return Err(GoalError::InvalidState);
        }
        self.state_version = self
            .state_version
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        self.device_wait_attempts = self.device_wait_attempts.saturating_add(1).min(7);
        self.next_attempt_unix_ms = Some(self.next_device_check(now_unix_ms));
        self.updated_at_unix_ms = now_unix_ms;
        Ok(())
    }

    fn next_device_check(&self, now_unix_ms: u64) -> u64 {
        let power = u32::from(self.device_wait_attempts.saturating_sub(1)).min(6);
        let delay_ms = (30_000_u64 << power).min(30 * 60 * 1_000);
        now_unix_ms
            .saturating_add(delay_ms)
            .min(self.deadline_unix_ms)
    }

    /// A transient model failure pauses scheduling before another slice is
    /// claimed. The attempt count survives a due-time wake, preventing a
    /// permanently failing provider from being retried every 30 seconds.
    pub fn wait_for_model(
        &mut self,
        now_unix_ms: u64,
        retry_after_unix_ms: Option<u64>,
    ) -> Result<(), GoalError> {
        if self.state != GoalState::Queued
            || now_unix_ms < self.updated_at_unix_ms
            || now_unix_ms >= self.deadline_unix_ms
        {
            return Err(GoalError::InvalidState);
        }
        if self
            .available_for(GoalUsage {
                slices: 1,
                model_calls: 1,
                ..GoalUsage::default()
            })
            .is_err()
        {
            return self.pause_settled(GoalPauseReason::Budget, now_unix_ms);
        }
        self.model_wait_attempts = self.model_wait_attempts.saturating_add(1).clamp(1, 7);
        self.state = GoalState::Waiting(GoalWaitReason::Model);
        self.state_version = self
            .state_version
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        self.next_attempt_unix_ms = Some(self.next_model_check(now_unix_ms, retry_after_unix_ms));
        self.status_reason = Some("model_temporarily_unavailable".into());
        self.updated_at_unix_ms = now_unix_ms;
        Ok(())
    }

    fn next_model_check(&self, now_unix_ms: u64, retry_after_unix_ms: Option<u64>) -> u64 {
        let power = u32::from(self.model_wait_attempts.saturating_sub(1)).min(6);
        let base = (30_000_u64 << power).min(30 * 60 * 1_000);
        let digest =
            Sha256::digest(format!("{}:{}", self.goal_id, self.model_wait_attempts).as_bytes());
        let jitter = u64::from(digest[0]) * (base / 10) / 255;
        now_unix_ms
            .saturating_add(base.saturating_add(jitter).min(30 * 60 * 1_000))
            .max(retry_after_unix_ms.unwrap_or(0))
            .min(self.deadline_unix_ms)
    }

    /// Ordinary resume preserves stagnation and consumption. Clearing the
    /// consecutive-stall count requires a separate explicit owner retry.
    pub fn resume_paused(
        &mut self,
        explicit_retry: bool,
        now_unix_ms: u64,
    ) -> Result<(), GoalError> {
        let GoalState::Paused(reason) = self.state else {
            return Err(GoalError::InvalidState);
        };
        if now_unix_ms < self.updated_at_unix_ms || now_unix_ms >= self.deadline_unix_ms {
            return Err(GoalError::DeadlineReached);
        }
        if reason == GoalPauseReason::Stalled && !explicit_retry {
            return Err(GoalError::InvalidState);
        }
        if !self.next_slice_budget_available() {
            return Err(GoalError::BudgetExceeded);
        }
        if explicit_retry && reason == GoalPauseReason::Stalled {
            self.stalled_slices = 0;
        }
        self.state = GoalState::Queued;
        self.state_version = self
            .state_version
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        self.next_attempt_unix_ms = None;
        self.model_wait_attempts = 0;
        self.status_reason = None;
        self.updated_at_unix_ms = now_unix_ms;
        Ok(())
    }

    pub fn cancel_settled(&mut self, now_unix_ms: u64) -> Result<(), GoalError> {
        if self.state.is_terminal()
            || self.state == GoalState::Running
            || now_unix_ms < self.updated_at_unix_ms
        {
            return Err(GoalError::InvalidState);
        }
        self.state = GoalState::Cancelled;
        self.state_version = self
            .state_version
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        self.next_attempt_unix_ms = None;
        self.device_unavailable_since_unix_ms = None;
        self.device_wait_attempts = 0;
        self.model_wait_attempts = 0;
        self.updated_at_unix_ms = now_unix_ms;
        Ok(())
    }

    pub fn fail_expired_settled(&mut self, now_unix_ms: u64) -> Result<(), GoalError> {
        if self.state.is_terminal()
            || self.state == GoalState::Running
            || now_unix_ms < self.deadline_unix_ms
            || now_unix_ms < self.updated_at_unix_ms
        {
            return Err(GoalError::InvalidState);
        }
        self.state = GoalState::Failed;
        self.state_version = self
            .state_version
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        self.status_reason = Some("absolute_deadline_reached".into());
        self.next_attempt_unix_ms = None;
        self.device_unavailable_since_unix_ms = None;
        self.device_wait_attempts = 0;
        self.model_wait_attempts = 0;
        self.updated_at_unix_ms = now_unix_ms;
        Ok(())
    }

    /// Whether the current continuous device outage has lasted at least
    /// `max_ms`. The caller terminalizes with
    /// [`GoalRemovalReason::DeviceUnavailableTimeout`] once it holds.
    pub fn device_unavailable_exceeded(&self, max_ms: u64, now_unix_ms: u64) -> bool {
        self.device_unavailable_since_unix_ms
            .is_some_and(|since| now_unix_ms.saturating_sub(since) >= max_ms)
    }

    /// System-initiated termination from any non-terminal state, including a
    /// running segment whose owner or conversation disappeared. A running
    /// segment is fenced exactly like [`Self::recover_interrupted_slice`]:
    /// every open reservation is charged at its reserved upper bound and kept
    /// as a settlement, so a late worker cannot settle it as success.
    pub fn cancel_for_removal(
        &mut self,
        reason: GoalRemovalReason,
        now_unix_ms: u64,
    ) -> Result<(), GoalError> {
        if self.state.is_terminal() {
            return Err(GoalError::InvalidState);
        }
        let now_unix_ms = now_unix_ms.max(self.updated_at_unix_ms);
        if self.state == GoalState::Running {
            let charge = self.reserved;
            self.used = self
                .used
                .checked_add(charge)
                .ok_or(GoalError::ArithmeticOverflow)?;
            self.reserved = GoalUsage::default();
            self.budget_settlements
                .append(&mut self.budget_reservations);
        } else if self.reserved != GoalUsage::default() || !self.budget_reservations.is_empty() {
            return Err(GoalError::InvalidState);
        }
        self.lease_epoch = self
            .lease_epoch
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        self.state_version = self
            .state_version
            .checked_add(1)
            .ok_or(GoalError::ArithmeticOverflow)?;
        self.state = GoalState::Cancelled;
        self.status_reason = Some(reason.as_str().into());
        self.next_attempt_unix_ms = None;
        self.device_unavailable_since_unix_ms = None;
        self.device_wait_attempts = 0;
        self.model_wait_attempts = 0;
        self.updated_at_unix_ms = now_unix_ms;
        self.validate()
    }
}

fn valid_id(value: &str) -> Result<(), GoalError> {
    if value.is_empty()
        || value.len() > 256
        || value.trim() != value
        || value.chars().any(char::is_control)
    {
        Err(GoalError::InvalidIdentity)
    } else {
        Ok(())
    }
}

impl GoalUsage {
    fn checked_sub(self, delta: Self) -> Option<Self> {
        Some(Self {
            input_tokens: self.input_tokens.checked_sub(delta.input_tokens)?,
            output_tokens: self.output_tokens.checked_sub(delta.output_tokens)?,
            cache_read_tokens: self
                .cache_read_tokens
                .checked_sub(delta.cache_read_tokens)?,
            cache_write_tokens: self
                .cache_write_tokens
                .checked_sub(delta.cache_write_tokens)?,
            model_calls: self.model_calls.checked_sub(delta.model_calls)?,
            tool_calls: self.tool_calls.checked_sub(delta.tool_calls)?,
            slices: self.slices.checked_sub(delta.slices)?,
            active_time_ms: self.active_time_ms.checked_sub(delta.active_time_ms)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model_binding() -> GoalModelBinding {
        GoalModelBinding {
            connection_id: "gateway".into(),
            connection_revision: 1,
            profile_revision: 1,
            model_id: "model".into(),
        }
    }

    #[test]
    fn goal_model_binding_comes_only_from_a_valid_model_destination() {
        use desk_agent_protocol::data_lineage::DestinationIdentity;
        let destination = DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        };
        assert_eq!(
            GoalModelBinding::from_destination(&destination),
            Ok(model_binding())
        );
        assert_eq!(
            GoalModelBinding::from_destination(&DestinationIdentity::LocalArtifact {
                workspace_id: "workspace".into(),
            }),
            Err(GoalError::InvalidIdentity)
        );
        let invalid = DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: -1,
        };
        assert_eq!(
            GoalModelBinding::from_destination(&invalid),
            Err(GoalError::InvalidIdentity)
        );
    }

    #[test]
    fn personal_goal_approval_and_storage_keep_the_exact_execution_target() {
        let mut request = open_request();
        request.device_id.clear();
        request.execution_target = crate::dynamic_run::AgentInputTarget {
            reference: "public-mac".into(),
            device_id: "physical-mac".into(),
            member_generation: Some(7),
        };
        let target = request.execution_target.clone();
        let goal = request
            .approve(
                1,
                &model_binding(),
                "goal".into(),
                "decision".into(),
                1001,
                None,
            )
            .unwrap();
        assert!(goal.device_id.is_empty());
        assert_eq!(goal.execution_target, target);
        let scope = desk_agent_protocol::AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        };
        let mut session =
            crate::session::PersistedAgentSession::new("run", "owner", "", 1, scope.clone(), "now");
        session.surface = crate::session::AgentSessionSurface::AiAgent;
        session.input_revision = 1;
        session
            .bind_agent_input_targets(std::slice::from_ref(&target))
            .unwrap();
        let claim = crate::seam::ClaimTurnParams {
            conversation_id: "run".into(),
            actor_id: "owner".into(),
            device_id: String::new(),
            policy_revision: 1,
            current_pdp_scope: scope,
            turn_id: "segment".into(),
            request_id: None,
            connection_id: None,
            trigger_origin: crate::session::TriggerOrigin::GoalContinuation,
            now: "now".into(),
        };
        crate::agent_policy::validate_goal_claim(&session, &goal, &claim).unwrap();
        let mut changed = goal.clone();
        changed.execution_target.member_generation = Some(8);
        assert!(crate::agent_policy::validate_goal_claim(&session, &changed, &claim).is_err());
        let stored = serde_json::to_value(&goal).unwrap();
        let restored: GoalRun = serde_json::from_value(stored.clone()).unwrap();
        restored.validate().unwrap();
        assert_eq!(restored.execution_target, target);
        let mut missing = stored.clone();
        missing.as_object_mut().unwrap().remove("execution_target");
        assert!(serde_json::from_value::<GoalRun>(missing).is_err());
        let mut mismatched = restored;
        mismatched.device_id = "other-device".into();
        assert!(mismatched.validate().is_err());
        let mut old = stored;
        old["schema_version"] = serde_json::json!(GOAL_SCHEMA_VERSION - 1);
        assert!(
            serde_json::from_value::<GoalRun>(old)
                .unwrap()
                .validate()
                .is_err()
        );
    }

    fn open_request() -> GoalOpenRequest {
        GoalOpenRequest::new(
            "request".into(),
            "run".into(),
            "owner".into(),
            crate::dynamic_run::AgentInputTarget::fixed("device".into()),
            "device".into(),
            "message".into(),
            1,
            "Finish the report".into(),
            GoalLimits::default(),
            model_binding(),
            1_000,
        )
        .unwrap()
    }

    #[test]
    fn proposed_goal_needs_a_fresh_owner_decision_and_matching_model() {
        let mut request = open_request();
        assert_eq!(
            request.approve(
                2,
                &model_binding(),
                "goal".into(),
                "decision".into(),
                1_001,
                None
            ),
            Err(GoalError::StaleRevision),
        );
        // Another model of the gateway family is the owner's current choice;
        // another family is stale.
        let mut changed_model = model_binding();
        changed_model.connection_id = "approval:1".into();
        assert_eq!(
            request.approve(
                1,
                &changed_model,
                "goal".into(),
                "decision".into(),
                1_001,
                None
            ),
            Err(GoalError::StaleRevision),
        );
        let goal = request
            .approve(
                1,
                &model_binding(),
                "goal".into(),
                "decision".into(),
                1_001,
                None,
            )
            .unwrap();
        assert_eq!(goal.goal_text, "Finish the report");
        assert!(matches!(
            goal.opening,
            GoalOpening::AiRequestApproved { .. }
        ));
        assert_eq!(request.state, GoalOpenRequestState::Approved);
        assert_eq!(
            request.approve(
                1,
                &model_binding(),
                "again".into(),
                "again".into(),
                1_002,
                None
            ),
            Err(GoalError::StaleRevision),
        );
    }

    #[test]
    fn completed_goal_reference_is_only_valid_for_a_new_proposal() {
        let mut request = open_request();
        request.previous_completed_goal_id = Some("completed-goal".into());
        request.validate().unwrap();
        request.target_goal_id = Some("active-goal".into());
        request.target_goal_revision = Some(1);
        assert_eq!(request.validate(), Err(GoalError::InvalidIdentity));
    }

    #[test]
    fn approving_a_reopened_goal_requires_the_verified_previous_result() {
        let mut previous = goal();
        previous.claim_slice(1_001).unwrap();
        previous
            .finish_slice(
                1,
                1,
                1,
                &GoalControl::Complete {
                    summary: "Partial result".into(),
                    evidence_ids: vec!["receipt".into()],
                },
                true,
                true,
                7,
                vec!["attachment".into()],
                1_002,
            )
            .unwrap();
        let mut request = open_request();
        request.previous_completed_goal_id = Some(previous.goal_id.clone());
        assert_eq!(
            request.approve(
                1,
                &model_binding(),
                "new-goal".into(),
                "decision".into(),
                1_003,
                None
            ),
            Err(GoalError::InvalidState)
        );
        let reopened = request
            .approve(
                1,
                &model_binding(),
                "new-goal".into(),
                "decision".into(),
                1_003,
                Some(&previous),
            )
            .unwrap();
        assert_eq!(
            reopened.previous_completion.as_ref().unwrap().summary,
            "Partial result"
        );
        assert_eq!(previous.state, GoalState::Completed);
    }

    #[test]
    fn expired_proposal_cannot_be_approved_or_silently_renewed() {
        let mut request = open_request();
        let deadline = request.expires_at_unix_ms;
        assert_eq!(
            request.approve(
                1,
                &model_binding(),
                "goal".into(),
                "decision".into(),
                deadline,
                None,
            ),
            Err(GoalError::DeadlineReached),
        );
        request
            .close(
                GoalOpenRequestState::Expired,
                "expired-event".into(),
                deadline,
            )
            .unwrap();
        assert_eq!(request.state, GoalOpenRequestState::Expired);
    }

    #[test]
    fn goal_request_decision_event_matches_its_durable_status() {
        let mut request = open_request();
        let decision_id = GoalOpenRequestEvent::id_for(
            &request.request_id,
            GoalOpenRequestState::Denied,
            AgentRunEventKind::GoalOpenDecided,
        )
        .unwrap();
        request
            .close(GoalOpenRequestState::Denied, decision_id.clone(), 1_001)
            .unwrap();
        let event = GoalOpenRequestEvent::new(
            &request,
            AgentRunEventKind::GoalOpenDecided,
            2,
            "2026-09-23T00:00:00Z".into(),
        )
        .unwrap();
        assert_eq!(event.event.event_id, decision_id);
        assert_eq!(event.request.state, GoalOpenRequestState::Denied);
    }

    pub(super) fn goal() -> GoalRun {
        let mut goal = GoalRun::new(
            "goal".into(),
            "run".into(),
            "owner".into(),
            crate::dynamic_run::AgentInputTarget::fixed("device".into()),
            "device".into(),
            "Finish the report".into(),
            "message".into(),
            GoalOpening::OwnerRequest,
            GoalModelBinding {
                connection_id: "gateway".into(),
                connection_revision: 1,
                profile_revision: 1,
                model_id: "model".into(),
            },
            1,
            1_000,
            GoalLimits::default(),
        )
        .unwrap();
        goal.deadline_unix_ms = 1_000 + 7 * 86_400_000;
        goal.limits.active_time_ms = 7_200_000;
        goal
    }

    #[test]
    fn cancelling_an_unclaimed_goal_settles_only_its_own_pending_input() {
        use crate::chat::{ChatMessage, ChatRole};
        let mut cancelled = goal();
        cancelled.cancel_settled(1_001).unwrap();
        let mut pending = PersistedAgentSession::new(
            "run",
            "owner",
            "device",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-08-25T00:00:00Z",
        );
        pending.input_revision = cancelled.input_revision;
        pending.latest_input_seq = 1;
        pending.conversation.push(ChatMessage::text(
            "message",
            ChatRole::User,
            "Finish the report",
        ));
        for (seq, revision, message, turn) in [
            (2, 1, "message", None),
            (1, 2, "message", None),
            (1, 1, "later", None),
            (1, 1, "message", Some("turn")),
        ] {
            let mut other = pending.clone();
            other.latest_input_seq = seq;
            other.input_revision = revision;
            other.conversation[0].message_id = message.into();
            other.conversation[0].turn_id = turn.map(str::to_owned);
            cancelled.settle_cancelled_input(&mut other);
            assert_eq!(other.handled_input_seq, 0);
        }
        let mut after_failure = pending.clone();
        after_failure.latest_input_seq = 2;
        after_failure.conversation.insert(
            0,
            ChatMessage::text("earlier", ChatRole::User, "Previous request")
                .with_turn_id("failed-turn"),
        );
        cancelled.settle_cancelled_input(&mut after_failure);
        assert_eq!(after_failure.handled_input_seq, 2);
        assert!(crate::agent_loop::committed_input_outcome(&after_failure, "earlier").is_none());
        let mut claimed = cancelled.clone();
        claimed.slice_seq = 1;
        claimed.settle_cancelled_input(&mut pending);
        let mut proposed = cancelled.clone();
        proposed.opening = GoalOpening::AiRequestApproved {
            request_id: "proposal".into(),
            decision_event_id: "decision".into(),
        };
        proposed.settle_cancelled_input(&mut pending);
        assert_eq!(pending.handled_input_seq, 0);
        cancelled.settle_cancelled_input(&mut pending);
        assert_eq!(pending.handled_input_seq, 1);
    }

    #[test]
    fn an_uncommitted_reservation_still_counts_against_the_limit() {
        let mut goal = goal();
        goal.validate().unwrap();
        goal.claim_slice(1_001).unwrap();
        goal.reserve_with_id(
            "model-1",
            GoalUsage {
                input_tokens: DEFAULT_MODEL_TOKENS,
                ..GoalUsage::default()
            },
            1_002,
        )
        .unwrap();
        assert_eq!(
            goal.available_for(GoalUsage {
                output_tokens: 1,
                ..GoalUsage::default()
            }),
            Err(GoalError::BudgetExceeded)
        );
        goal.settle_with_id(
            "model-1",
            GoalUsage {
                input_tokens: 10,
                ..GoalUsage::default()
            },
            1_003,
        )
        .unwrap();
        assert_eq!(goal.used.total_tokens(), Some(10));
        goal.validate().unwrap();
    }

    fn tool_call() -> GoalUsage {
        GoalUsage {
            tool_calls: 1,
            ..GoalUsage::default()
        }
    }

    #[test]
    fn delegated_call_does_not_hold_the_parent_segment_lease() {
        let mut goal = goal();
        goal.claim_slice(1_001).unwrap();
        let upper = GoalUsage {
            input_tokens: 100,
            output_tokens: 20,
            model_calls: 1,
            ..GoalUsage::default()
        };
        goal.reserve_independent_with_id("child-call", upper, 1_002)
            .unwrap();
        let lease = goal.lease_epoch;
        goal.finish_slice(
            1,
            1,
            lease,
            &GoalControl::Continue {
                progress: "Delegated the evidence collection".into(),
                next_step: "Read the child result".into(),
            },
            true,
            false,
            1,
            Vec::new(),
            1_003,
        )
        .unwrap();
        assert_eq!(goal.state, GoalState::Queued);
        assert_eq!(goal.reserved, GoalUsage::default());
        assert_eq!(
            goal.independent_reservations.get("child-call"),
            Some(&upper)
        );
        goal.validate().unwrap();
        goal.claim_slice(1_004).unwrap();
        assert_eq!(
            goal.independent_reservations.get("child-call"),
            Some(&upper)
        );
    }

    #[test]
    fn late_delegated_usage_survives_owner_pause_and_source_cancellation() {
        let mut goal = goal();
        let upper = GoalUsage {
            input_tokens: 100,
            model_calls: 1,
            ..GoalUsage::default()
        };
        goal.reserve_independent_with_id("child-call", upper, 1_001)
            .unwrap();
        goal.state = GoalState::Paused(GoalPauseReason::Owner);
        goal.updated_at_unix_ms = 1_002;
        goal.cancel_settled(1_003).unwrap();
        assert_eq!(
            goal.independent_reservations.get("child-call"),
            Some(&upper)
        );
        let actual = GoalUsage {
            input_tokens: 20,
            output_tokens: 10,
            model_calls: 1,
            active_time_ms: 7,
            ..GoalUsage::default()
        };
        assert!(
            goal.settle_independent_with_id("child-call", actual, 1_004)
                .unwrap()
        );
        assert!(
            !goal
                .settle_independent_with_id("child-call", actual, 1_005)
                .unwrap()
        );
        assert_eq!(goal.used, actual);
        assert_eq!(goal.state, GoalState::Cancelled);
        assert!(
            goal.reserve_independent_with_id("new-call", upper, 1_006)
                .is_err()
        );
        assert!(
            goal.settle_independent_with_id("child-call", upper, 1_006)
                .is_err()
        );
        goal.validate().unwrap();
    }

    #[test]
    fn unstarted_delegation_model_refund_is_durable_and_does_not_refund_native_tools() {
        let mut goal = goal();
        let upper = GoalUsage {
            input_tokens: 100,
            model_calls: 1,
            ..GoalUsage::default()
        };
        goal.reserve_independent_with_id("not-sent", upper, 1_001)
            .unwrap();
        goal.reserve_independent_with_id("native", tool_call(), 1_001)
            .unwrap();
        goal.state = GoalState::Paused(GoalPauseReason::Owner);
        assert!(
            goal.release_unstarted_independent_model_with_id("not-sent", 1_002)
                .unwrap()
        );
        assert!(
            !goal
                .release_unstarted_independent_model_with_id("not-sent", 1_003)
                .unwrap()
        );
        assert!(
            goal.release_unstarted_independent_model_with_id("native", 1_003)
                .is_err()
        );
        assert!(
            goal.settle_independent_with_id("not-sent", upper, 1_003)
                .is_err()
        );
        assert_eq!(goal.used, GoalUsage::default());
        assert_eq!(goal.state, GoalState::Paused(GoalPauseReason::Owner));
        goal.validate().unwrap();
        let encoded = serde_json::to_string(&goal).unwrap();
        let decoded: GoalRun = serde_json::from_str(&encoded).unwrap();
        decoded.validate().unwrap();
        assert_eq!(
            decoded.independent_settlements.get("not-sent"),
            Some(&GoalUsage::default())
        );
    }

    #[test]
    fn group_open_children_can_use_original_budget_after_main_only_stop() {
        let mut goal = goal();
        goal.state = GoalState::Paused(GoalPauseReason::Recovery);
        let upper = GoalUsage {
            model_calls: 1,
            input_tokens: 10,
            ..GoalUsage::default()
        };
        // The host's source-group gate distinguishes main-only stop from owner
        // source pause. This allocation cannot claim or resume the main planner.
        goal.reserve_independent_with_id("child-call", upper, 1_001)
            .unwrap();
        assert_eq!(goal.state, GoalState::Paused(GoalPauseReason::Recovery));
        assert_eq!(goal.slice_seq, 0);
        assert_eq!(goal.lease_epoch, 0);
        goal.validate().unwrap();
    }

    #[test]
    fn delegated_provider_overrun_is_recorded_once_and_blocks_new_admission() {
        let mut goal = goal();
        goal.limits.model_tokens = 100;
        let upper = GoalUsage {
            model_calls: 1,
            input_tokens: 80,
            ..GoalUsage::default()
        };
        goal.reserve_independent_with_id("child-call", upper, 1_001)
            .unwrap();
        let actual = GoalUsage {
            model_calls: 1,
            input_tokens: 120,
            ..GoalUsage::default()
        };
        goal.settle_independent_with_id("child-call", actual, 1_002)
            .unwrap();
        assert_eq!(goal.used, actual);
        assert!(goal.independent_reservations.is_empty());
        assert_eq!(
            goal.reserve_independent_with_id("retry", upper, 1_003),
            Err(GoalError::BudgetExceeded)
        );
        assert!(
            !goal
                .settle_independent_with_id("child-call", actual, 1_004)
                .unwrap()
        );
        goal.validate().unwrap();
    }

    fn unlimited_goal() -> GoalRun {
        let mut goal = goal();
        goal.limits.tool_calls = 1_000;
        goal.validate().unwrap();
        goal
    }

    #[test]
    fn removal_cancels_every_non_terminal_state() {
        let reasons = [
            GoalRemovalReason::ConversationRemoved,
            GoalRemovalReason::SubjectRemoved,
            GoalRemovalReason::OwnerDisabled,
            GoalRemovalReason::DeviceUnavailableTimeout,
        ];
        let mut queued = goal();
        let mut running = goal();
        running.claim_slice(1_001).unwrap();
        let mut device = goal();
        device.wait_for_device(1_001).unwrap();
        let mut paused = goal();
        paused.pause_settled(GoalPauseReason::Owner, 1_001).unwrap();
        for (mut goal, reason) in [queued.clone(), running, device, paused]
            .into_iter()
            .zip(reasons)
        {
            let epoch = goal.lease_epoch;
            goal.cancel_for_removal(reason, 2_000).unwrap();
            assert_eq!(goal.state, GoalState::Cancelled);
            assert_eq!(goal.status_reason.as_deref(), Some(reason.as_str()));
            assert_eq!(goal.lease_epoch, epoch + 1);
            assert_eq!(goal.reserved, GoalUsage::default());
            assert_eq!(goal.device_unavailable_since_unix_ms, None);
            goal.validate().unwrap();
            assert_eq!(
                goal.cancel_for_removal(reason, 2_001),
                Err(GoalError::InvalidState)
            );
        }
        // A removal observed with an older clock never moves time backwards.
        queued
            .cancel_for_removal(GoalRemovalReason::ConversationRemoved, 1)
            .unwrap();
        assert_eq!(queued.updated_at_unix_ms, 1_000);
    }

    #[test]
    fn removal_charges_open_reservations_and_fences_the_running_slice() {
        let mut goal = goal();
        goal.claim_slice(1_001).unwrap();
        goal.reserve_with_id("tool-1", tool_call(), 1_002).unwrap();
        goal.reserve_with_id("tool-2", tool_call(), 1_003).unwrap();
        goal.settle_with_id("tool-1", tool_call(), 1_004).unwrap();
        goal.cancel_for_removal(GoalRemovalReason::ConversationRemoved, 1_005)
            .unwrap();
        assert_eq!(goal.used.tool_calls, 2);
        assert_eq!(goal.used.slices, 1);
        assert!(goal.budget_reservations.is_empty());
        assert!(goal.budget_settlements.contains_key("tool-2"));
        // The removed segment cannot settle its reservation as a success.
        assert_eq!(goal.require_fence(1, 1, 1), Err(GoalError::StaleLease));
        assert_eq!(
            goal.settle_with_id("tool-2", GoalUsage::default(), 1_006),
            Err(GoalError::InvalidState)
        );
        assert_eq!(
            goal.reserve_with_id("tool-3", tool_call(), 1_006),
            Err(GoalError::InvalidState)
        );
    }

    #[test]
    fn full_reservations_stop_new_work_but_never_block_termination() {
        let mut goal = unlimited_goal();
        goal.claim_slice(1_001).unwrap();
        for index in 0..MAX_BUDGET_RESERVATIONS / 2 {
            goal.reserve_with_id(&format!("tool-{index}"), tool_call(), 1_002)
                .unwrap();
            goal.reserve_independent_with_id(&format!("child-{index}"), tool_call(), 1_002)
                .unwrap();
        }
        // Full in-flight reservations are a budget stop, not a corrupt state.
        assert_eq!(
            goal.reserve_with_id("overflow", tool_call(), 1_003),
            Err(GoalError::BudgetExceeded)
        );
        assert_eq!(
            goal.reserve_independent_with_id("child-overflow", tool_call(), 1_003),
            Err(GoalError::BudgetExceeded)
        );
        goal.validate().unwrap();
        // Settling one reservation frees room for the next.
        goal.settle_with_id("tool-0", tool_call(), 1_003).unwrap();
        goal.reserve_with_id("tool-next", tool_call(), 1_004)
            .unwrap();
        let mut recovered = goal.clone();
        recovered.recover_interrupted_slice(true, 1_005).unwrap();
        recovered.validate().unwrap();
        // Every open main reservation is charged at its reserved amount even
        // though only the most recent settlements are retained.
        assert_eq!(
            recovered.used.tool_calls,
            u32::try_from(MAX_BUDGET_RESERVATIONS / 2 + 1).unwrap()
        );
        assert_eq!(recovered.budget_settlements.len(), MAX_RETAINED_SETTLEMENTS);
        goal.cancel_for_removal(GoalRemovalReason::OwnerDisabled, 1_005)
            .unwrap();
        goal.validate().unwrap();
        assert_eq!(goal.budget_settlements.len(), MAX_RETAINED_SETTLEMENTS);
        assert_eq!(goal.state, GoalState::Cancelled);
    }

    #[test]
    fn settled_entries_are_compacted_so_only_the_budget_limits_calls() {
        let mut goal = goal();
        let calls = 4 * 512 + 7;
        goal.limits.tool_calls = calls;
        goal.limits.model_calls = calls;
        goal.limits.model_tokens = 10_000_000;
        goal.claim_slice(1_001).unwrap();
        let model_call = |index: u32| GoalUsage {
            input_tokens: u64::from(index % 13) + 1,
            output_tokens: 2,
            model_calls: 1,
            ..GoalUsage::default()
        };
        let mut expected = GoalUsage {
            slices: 1,
            ..GoalUsage::default()
        };
        let mut now = 1_002;
        for index in 0..calls {
            let (id, usage) = if index % 2 == 0 {
                (format!("tool-{index}"), tool_call())
            } else {
                (format!("model-{index}"), model_call(index))
            };
            assert_eq!(goal.reserve_with_id(&id, usage, now), Ok(true));
            assert_eq!(goal.settle_with_id(&id, usage, now), Ok(true));
            expected = expected.checked_add(usage).unwrap();
            now += 1;
        }
        goal.validate().unwrap();
        assert_eq!(goal.used.checked_add(goal.reserved), Some(expected));
        assert_eq!(goal.budget_settlements.len(), MAX_RETAINED_SETTLEMENTS);
        let used = goal.used;
        // A duplicate settlement of a retained id stays idempotent.
        let recent = format!("model-{}", calls - 2);
        let recent_usage = model_call(calls - 2);
        assert_eq!(goal.settle_with_id(&recent, recent_usage, now), Ok(false));
        assert_eq!(
            goal.settle_with_id(&recent, GoalUsage::default(), now),
            Err(GoalError::InvalidState)
        );
        assert_eq!(
            goal.reserve_with_id(&recent, recent_usage, now),
            Err(GoalError::InvalidState)
        );
        // A late settlement of a compacted id has no reservation to charge.
        assert!(!goal.budget_settlements.contains_key("tool-0"));
        assert_eq!(
            goal.settle_with_id("tool-0", tool_call(), now),
            Err(GoalError::InvalidState)
        );
        assert_eq!(goal.used, used);
        // The configured budget, not the ledger, ends the goal.
        let remaining = calls - goal.used.tool_calls;
        for index in 0..remaining {
            let id = format!("extra-{index}");
            goal.reserve_with_id(&id, tool_call(), now).unwrap();
            goal.settle_with_id(&id, tool_call(), now).unwrap();
        }
        assert_eq!(goal.used.tool_calls, calls);
        assert_eq!(
            goal.reserve_with_id("over-budget", tool_call(), now),
            Err(GoalError::BudgetExceeded)
        );
        assert_eq!(
            goal.exhausted_dimension(tool_call()),
            Ok(crate::subagent::budget::BudgetDimension::ToolCalls)
        );
        goal.validate().unwrap();
    }

    #[test]
    fn replace_unstarted_independent_with_id_updates_or_restores_on_budget_error() {
        let mut goal = goal();
        let now = goal.updated_at_unix_ms + 1;
        let first = GoalUsage {
            model_calls: 1,
            input_tokens: 100,
            ..Default::default()
        };
        let second = GoalUsage {
            model_calls: 1,
            input_tokens: 250,
            ..Default::default()
        };
        let too_large = GoalUsage {
            model_calls: 1,
            input_tokens: u64::MAX / 2,
            ..Default::default()
        };
        goal.reserve_independent_with_id("ind-1", first, now)
            .unwrap();
        assert_eq!(
            goal.replace_unstarted_independent_with_id("ind-1", second, now + 1),
            Ok(true)
        );
        assert_eq!(goal.independent_reservations.get("ind-1"), Some(&second));
        assert!(!goal.independent_settlements.contains_key("ind-1"));
        assert_eq!(
            goal.replace_unstarted_independent_with_id("ind-1", too_large, now + 2),
            Err(GoalError::BudgetExceeded)
        );
        assert_eq!(goal.independent_reservations.get("ind-1"), Some(&second));
    }

    #[test]
    fn settled_independent_entries_are_compacted_without_double_charging() {
        let mut goal = goal();
        let calls = 3 * 512 + 1;
        goal.limits.tool_calls = calls;
        let mut now = 1_001;
        for index in 0..calls {
            let id = format!("child-{index}");
            assert_eq!(
                goal.reserve_independent_with_id(&id, tool_call(), now),
                Ok(true)
            );
            assert_eq!(
                goal.settle_independent_with_id(&id, tool_call(), now),
                Ok(true)
            );
            now += 1;
        }
        goal.validate().unwrap();
        assert_eq!(goal.used.tool_calls, calls);
        assert_eq!(goal.independent_settlements.len(), MAX_RETAINED_SETTLEMENTS);
        let recent = format!("child-{}", calls - 1);
        assert_eq!(
            goal.settle_independent_with_id(&recent, tool_call(), now),
            Ok(false)
        );
        assert!(!goal.independent_settlements.contains_key("child-0"));
        assert_eq!(
            goal.settle_independent_with_id("child-0", tool_call(), now),
            Err(GoalError::InvalidState)
        );
        assert_eq!(goal.used.tool_calls, calls);
        // The compacted ledger round-trips through the stored JSON.
        let decoded: GoalRun =
            serde_json::from_str(&serde_json::to_string(&goal).unwrap()).unwrap();
        assert_eq!(decoded, goal);
        assert_eq!(
            decoded
                .independent_settlements
                .iter()
                .next()
                .map(|(id, _)| id.as_str()),
            Some(format!("child-{}", calls - MAX_RETAINED_SETTLEMENTS as u32).as_str())
        );
    }

    #[test]
    fn device_outage_streak_survives_rechecks_and_resets_on_availability() {
        let mut goal = goal();
        goal.wait_for_device(2_000).unwrap();
        assert_eq!(goal.device_unavailable_since_unix_ms, Some(2_000));
        goal.defer_device_recheck(40_000).unwrap();
        assert_eq!(goal.device_unavailable_since_unix_ms, Some(2_000));
        assert!(!goal.device_unavailable_exceeded(38_001, 40_000));
        assert!(goal.device_unavailable_exceeded(38_000, 40_000));
        goal.wake_from(GoalWaitReason::Device, 50_000).unwrap();
        assert!(goal.snapshot_wake.is_none());
        assert_eq!(goal.device_unavailable_since_unix_ms, None);
        goal.wait_for_device(60_000).unwrap();
        assert_eq!(goal.device_unavailable_since_unix_ms, Some(60_000));
        goal.pause_settled(GoalPauseReason::Owner, 61_000).unwrap();
        assert_eq!(goal.device_unavailable_since_unix_ms, None);
        goal.validate().unwrap();
    }

    #[test]
    fn a_goal_follows_the_owner_to_another_model_of_its_gateway_family() {
        let mut followed = goal();
        let mut current = model_binding();
        current.connection_revision += 1;
        current.model_id = "new-model".into();
        current.profile_revision += 1;
        followed.rebind_model(&current).unwrap();
        assert_eq!(followed.model_binding, current);
        assert_eq!(followed.claim_slice(1_001), Ok((1, 1)));
        // Another gateway family is stale and leaves the binding.
        let mut other = goal();
        let mut family = model_binding();
        family.connection_id = "approval:1".into();
        assert_eq!(other.rebind_model(&family), Err(GoalError::StaleRevision));
        assert_eq!(other.model_binding, model_binding());
    }

    #[test]
    fn a_goal_binding_follows_only_its_gateway_family() {
        let goal_binding = model_binding();
        let mut current = model_binding();
        current.model_id = "new-model".into();
        assert!(goal_binding.follows(&current));
        let mut family = model_binding();
        family.connection_id = "approval:1".into();
        assert!(!goal_binding.follows(&family));
    }

    #[test]
    fn slice_identity_and_lease_are_monotonic() {
        let mut goal = goal();
        assert_eq!(goal.claim_slice(1_001), Ok((1, 1)));
        assert_eq!(goal.require_fence(1, 1, 1), Ok(()));
        assert_eq!(goal.require_fence(1, 1, 0), Err(GoalError::StaleLease));
        assert_eq!(goal.claim_slice(1_002), Err(GoalError::InvalidState));
    }

    #[test]
    fn reconciled_orphan_charges_uncertain_budget_and_starts_a_new_slice() {
        let mut goal = goal();
        goal.claim_slice(1_001).unwrap();
        goal.reserve_with_id(
            "model-1",
            GoalUsage {
                input_tokens: 12_000,
                model_calls: 1,
                ..GoalUsage::default()
            },
            1_002,
        )
        .unwrap();
        goal.recover_interrupted_slice(true, 1_003).unwrap();
        assert_eq!(goal.state, GoalState::Queued);
        assert_eq!(goal.used.slices, 1);
        assert_eq!(goal.used.input_tokens, 12_000);
        assert_eq!(goal.reserved, GoalUsage::default());
        assert_eq!(goal.require_fence(1, 1, 1), Err(GoalError::StaleLease));
        assert_eq!(goal.claim_slice(1_004), Ok((2, 3)));
    }

    #[test]
    fn unresolved_orphan_does_not_resume_itself() {
        let mut goal = goal();
        goal.claim_slice(1_001).unwrap();
        goal.recover_interrupted_slice(false, 1_002).unwrap();
        assert_eq!(goal.state, GoalState::Paused(GoalPauseReason::Recovery));
        assert_eq!(goal.claim_slice(1_003), Err(GoalError::InvalidState));
    }

    #[test]
    fn queued_goal_with_unresolved_work_pauses_visibly_without_spending_budget() {
        let mut goal = goal();
        goal.pause_for_unresolved_work(1_001).unwrap();
        assert_eq!(goal.state, GoalState::Paused(GoalPauseReason::Recovery));
        assert_eq!(
            goal.status_reason.as_deref(),
            Some("reconcile_interrupted_work")
        );
        assert_eq!(goal.used, GoalUsage::default());
        assert_eq!(goal.claim_slice(1_002), Err(GoalError::InvalidState));
        goal.validate().unwrap();
    }

    #[test]
    fn offline_device_waits_without_spending_a_slice_or_stall_budget() {
        let mut goal = goal();
        goal.wait_for_device(1_001).unwrap();
        assert_eq!(goal.state, GoalState::Waiting(GoalWaitReason::Device));
        assert_eq!(goal.slice_seq, 0);
        assert_eq!(goal.used, GoalUsage::default());
        assert_eq!(goal.stalled_slices, 0);
        assert_eq!(goal.next_attempt_unix_ms, Some(31_001));
        goal.defer_device_recheck(31_001).unwrap();
        assert_eq!(goal.next_attempt_unix_ms, Some(91_001));
        goal.wake_from(GoalWaitReason::Device, 91_001).unwrap();
        assert_eq!(goal.state, GoalState::Queued);
        assert_eq!(goal.device_wait_attempts, 0);
        assert_eq!(goal.claim_slice(91_002), Ok((1, 1)));
    }

    #[test]
    fn unresolved_background_work_rotates_without_spending_another_slice() {
        let mut goal = goal();
        let (_, epoch) = goal.claim_slice(1_001).unwrap();
        goal.finish_slice(
            1,
            1,
            epoch,
            &GoalControl::Wait {
                reason: GoalWaitReason::Work,
                reference_id: "task-1".into(),
            },
            false,
            false,
            1,
            vec![],
            1_002,
        )
        .unwrap();
        let used = goal.used;
        goal.defer_work_recheck(1_003).unwrap();
        assert_eq!(goal.state, GoalState::Waiting(GoalWaitReason::Work));
        assert_eq!(goal.status_reason.as_deref(), Some("task-1"));
        assert_eq!(goal.next_attempt_unix_ms, Some(6_003));
        assert_eq!(goal.used, used);
        assert_eq!(goal.stalled_slices, 0);
        goal.wake_from(GoalWaitReason::Work, 6_003).unwrap();
        assert_eq!(
            goal.snapshot_wake,
            Some((GoalWaitReason::Work, goal.state_version))
        );
        assert_eq!(goal.state, GoalState::Queued);
        assert_eq!(goal.claim_slice(6_004), Ok((2, 2)));
    }

    #[test]
    fn transient_model_wait_backs_off_without_spending_a_slice() {
        let mut goal = goal();
        goal.wait_for_model(1_001, None).unwrap();
        let first_due = goal.next_attempt_unix_ms.unwrap();
        assert_eq!(goal.state, GoalState::Waiting(GoalWaitReason::Model));
        assert_eq!(goal.model_wait_attempts, 1);
        assert_eq!(goal.used.slices, 0);
        goal.wake_from(GoalWaitReason::Model, first_due).unwrap();
        assert_eq!(goal.model_wait_attempts, 1);
        goal.wait_for_model(first_due + 1, None).unwrap();
        assert_eq!(goal.model_wait_attempts, 2);
        assert!(goal.next_attempt_unix_ms.unwrap() >= first_due + 60_001);
        let second_due = goal.next_attempt_unix_ms.unwrap();
        goal.wake_from(GoalWaitReason::Model, second_due).unwrap();
        assert_eq!(goal.claim_slice(second_due + 1), Ok((1, 1)));
        assert_eq!(goal.model_wait_attempts, 2);
    }

    #[test]
    fn failed_model_segments_settle_the_slice_and_preserve_exponential_backoff() {
        let mut goal = goal();
        let (_, first_epoch) = goal.claim_slice(1_001).unwrap();
        goal.finish_model_wait_slice(1, 1, first_epoch, None, 1, vec![], 1_002)
            .unwrap();
        assert_eq!(goal.state, GoalState::Waiting(GoalWaitReason::Model));
        assert_eq!(goal.used.slices, 1);
        assert_eq!(goal.model_wait_attempts, 1);
        let first_due = goal.next_attempt_unix_ms.unwrap();
        goal.wake_from(GoalWaitReason::Model, first_due).unwrap();
        let (_, second_epoch) = goal.claim_slice(first_due + 1).unwrap();
        goal.finish_model_wait_slice(1, 1, second_epoch, None, 2, vec![], first_due + 2)
            .unwrap();
        assert_eq!(goal.used.slices, 2);
        assert_eq!(goal.model_wait_attempts, 2);
        assert!(goal.next_attempt_unix_ms.unwrap() >= first_due + 60_002);
        goal.validate().unwrap();
    }

    #[test]
    fn permanent_model_rejection_blocks_after_settling_the_slice() {
        let mut goal = goal();
        let (_, epoch) = goal.claim_slice(1_001).unwrap();
        goal.finish_blocked_model_slice(1, 1, epoch, 1, vec![], 1_002)
            .unwrap();
        assert_eq!(goal.state, GoalState::Blocked);
        assert_eq!(goal.used.slices, 1);
        assert_eq!(goal.claim_slice(1_003), Err(GoalError::InvalidState));
        goal.validate().unwrap();
    }

    #[test]
    fn permanent_model_preflight_rejection_spends_no_slice() {
        let mut goal = goal();
        goal.block_model_before_claim(1_001).unwrap();
        assert_eq!(goal.state, GoalState::Blocked);
        assert_eq!(goal.used, GoalUsage::default());
        assert_eq!(goal.slice_seq, 0);
        assert_eq!(goal.claim_slice(1_002), Err(GoalError::InvalidState));
    }

    #[test]
    fn provider_retry_after_can_extend_but_not_outlive_goal_deadline() {
        let mut first_goal = goal();
        first_goal
            .wait_for_model(1_001, Some(1_001 + 3_600_000))
            .unwrap();
        assert_eq!(first_goal.next_attempt_unix_ms, Some(1_001 + 3_600_000));
        let mut goal = goal();
        let deadline = goal.deadline_unix_ms;
        goal.wait_for_model(1_001, Some(deadline + 3_600_000))
            .unwrap();
        assert_eq!(goal.next_attempt_unix_ms, Some(deadline));
    }

    #[test]
    fn new_user_input_fences_running_slice_without_refunding_unknown_usage() {
        let mut goal = goal();
        goal.claim_slice(1_001).unwrap();
        goal.reserve_with_id(
            "model-1",
            GoalUsage {
                input_tokens: 10_000,
                model_calls: 1,
                ..GoalUsage::default()
            },
            1_002,
        )
        .unwrap();
        goal.revise_input(2, 1_003).unwrap();
        goal.validate().unwrap();
        assert_eq!(goal.state, GoalState::Paused(GoalPauseReason::Recovery));
        assert_eq!(goal.used.slices, 1);
        assert_eq!(goal.reserved.slices, 0);
        assert_eq!(goal.reserved.input_tokens, 0);
        assert_eq!(goal.used.input_tokens, 10_000);
        assert_eq!(goal.used.model_calls, 1);
        assert_eq!(goal.require_fence(1, 1, 1), Err(GoalError::StaleRevision));
        assert_eq!(goal.claim_slice(1_004), Err(GoalError::InvalidState));
    }

    #[test]
    fn new_user_input_holds_the_goal_without_revising_its_text() {
        let mut goal = goal();
        goal.state = GoalState::Waiting(GoalWaitReason::User);
        goal.revise_input(2, 1_001).unwrap();
        goal.validate().unwrap();
        assert_eq!(goal.state, GoalState::Waiting(GoalWaitReason::User));
        assert_eq!(goal.goal_revision, 1);
        assert_eq!(goal.goal_text, "Finish the report");
        assert_eq!(goal.claim_slice(1_002), Err(GoalError::InvalidState));
    }

    #[test]
    fn goal_revision_needs_a_reply_after_the_stop_and_keeps_the_budget() {
        let mut goal = goal();
        goal.used.model_calls = 3;
        let (_, epoch) = goal.claim_slice(1_001).unwrap();
        goal.finish_slice(
            1,
            1,
            epoch,
            &GoalControl::Wait {
                reason: GoalWaitReason::User,
                reference_id: "clarify-scope".into(),
            },
            false,
            false,
            1,
            vec![],
            1_002,
        )
        .unwrap();
        assert_eq!(goal.can_propose_revision(1), Err(GoalError::InvalidState));
        goal.revise_input(2, 1_003).unwrap();
        let mut request = GoalOpenRequest::new_revision(
            "revision-request".into(),
            &goal,
            "owner-reply".into(),
            2,
            "Finish the report with the corrected scope".into(),
            model_binding(),
            1_004,
        )
        .unwrap();
        let before = goal.used;
        request
            .approve_revision(
                &mut goal,
                2,
                &model_binding(),
                "revision-decision".into(),
                1_005,
            )
            .unwrap();
        assert_eq!(goal.goal_revision, 2);
        assert_eq!(goal.goal_id, "goal");
        assert_eq!(goal.original_goal_text, "Finish the report");
        assert_eq!(goal.original_source_message_id, "message");
        assert_eq!(goal.used, before);
        assert_eq!(goal.state, GoalState::Queued);
        assert_eq!(request.resulting_goal_id.as_deref(), Some("goal"));
    }

    #[test]
    fn new_input_does_not_erase_budget_pause_or_extend_deadline() {
        let mut goal = goal();
        goal.state = GoalState::Paused(GoalPauseReason::Budget);
        goal.revise_input(2, 1_001).unwrap();
        assert_eq!(goal.state, GoalState::Paused(GoalPauseReason::Budget));
        assert_eq!(
            goal.limits,
            GoalLimits {
                active_time_ms: 7_200_000,
                ..GoalLimits::default()
            }
        );
        goal.revise_input(3, goal.deadline_unix_ms).unwrap();
        assert_eq!(goal.state, GoalState::Failed);
        assert_eq!(goal.deadline_unix_ms, 1_000 + 7 * 86_400_000);
    }

    #[test]
    fn lower_platform_budget_preserves_history_and_blocks_new_reservations() {
        let mut goal = goal();
        goal.used.model_calls = 10;
        let mut policy = crate::goal_budget::initial();
        policy.limits.model_calls = Some(5);
        goal.apply_budget_policy(&policy).unwrap();
        assert_eq!(goal.used.model_calls, 10);
        assert_eq!(
            goal.available_for(GoalUsage {
                model_calls: 1,
                ..GoalUsage::default()
            }),
            Err(GoalError::BudgetExceeded)
        );
        policy.limits.model_calls = None;
        goal.apply_budget_policy(&policy).unwrap();
        assert!(
            goal.available_for(GoalUsage {
                model_calls: 1,
                ..GoalUsage::default()
            })
            .is_ok()
        );
    }

    #[test]
    fn owner_controls_preserve_usage_and_require_a_settled_goal() {
        let mut goal = goal();
        goal.used.model_calls = 10;
        goal.apply_owner_action(GoalOwnerAction::Pause, 1_001)
            .unwrap();
        assert_eq!(goal.state, GoalState::Paused(GoalPauseReason::Owner));
        assert_eq!(
            goal.apply_owner_action(GoalOwnerAction::RetryStalled, 1_002),
            Err(GoalError::InvalidState)
        );
        assert_eq!(goal.used.model_calls, 10);
        goal.apply_owner_action(GoalOwnerAction::Resume, 1_003)
            .unwrap();
        assert_eq!(goal.state, GoalState::Queued);
        goal.claim_slice(1_004).unwrap();
        assert_eq!(
            goal.apply_owner_action(GoalOwnerAction::Cancel, 1_005),
            Err(GoalError::InvalidState)
        );
    }

    #[test]
    fn control_cannot_complete_with_unsettled_actions() {
        let mut goal = goal();
        goal.claim_slice(1_001).unwrap();
        let control = GoalControl::Complete {
            evidence_ids: vec!["receipt".into()],
            summary: "Done".into(),
        };
        assert_eq!(
            goal.finish_slice(1, 1, 1, &control, true, false, 1, vec![], 1_002),
            Err(GoalError::InvalidState)
        );
        goal.finish_slice(1, 1, 1, &control, true, true, 1, vec![], 1_002)
            .unwrap();
        assert_eq!(goal.state, GoalState::Completed);
        assert_eq!(goal.used.slices, 1);
    }

    #[test]
    fn new_run_references_only_a_completed_goal_for_the_same_subject() {
        let mut previous = goal();
        previous.claim_slice(1_001).unwrap();
        previous
            .finish_slice(
                1,
                1,
                1,
                &GoalControl::Complete {
                    evidence_ids: vec!["receipt".into()],
                    summary: "First result".into(),
                },
                true,
                true,
                7,
                vec!["attachment".into()],
                1_002,
            )
            .unwrap();
        let mut next = goal();
        next.goal_id = "next-goal".into();
        next.source_message_id = "next-message".into();
        next.original_source_message_id = "next-message".into();
        next.input_revision = 2;
        let linked = next.clone().with_previous_completed(&previous).unwrap();
        assert_eq!(linked.previous_completion.as_ref().unwrap().goal_id, "goal");
        assert_eq!(linked.previous_completion.as_ref().unwrap().event_seq, 7);
        assert_eq!(
            linked.previous_completion.as_ref().unwrap().summary,
            "First result"
        );
        assert_eq!(
            linked.previous_completion.as_ref().unwrap().evidence_ids,
            vec!["receipt"]
        );
        assert_eq!(
            linked
                .previous_completion
                .as_ref()
                .unwrap()
                .protected_attachment_ids,
            vec!["attachment"]
        );
        assert_eq!(previous.state, GoalState::Completed);
        assert_eq!(previous.used.slices, 1);

        let mut other_subject = previous.clone();
        other_subject.owner_id = "other-owner".into();
        assert_eq!(
            next.clone().with_previous_completed(&other_subject),
            Err(GoalError::InvalidState)
        );
        let mut unfinished = previous;
        unfinished.state = GoalState::Queued;
        assert_eq!(
            next.with_previous_completed(&unfinished),
            Err(GoalError::InvalidState)
        );
    }

    #[test]
    fn continuation_on_the_final_slice_pauses_for_budget() {
        let mut goal = goal();
        goal.limits.slices = 1;
        goal.claim_slice(1_001).unwrap();
        goal.finish_slice(
            1,
            1,
            1,
            &GoalControl::Continue {
                progress: "Inspected the source".into(),
                next_step: "Write it".into(),
            },
            true,
            true,
            1,
            vec![],
            1_002,
        )
        .unwrap();
        assert_eq!(goal.state, GoalState::Paused(GoalPauseReason::Budget));
        assert_eq!(goal.status_reason.as_deref(), Some("budget_exhausted"));
    }

    #[test]
    fn repeated_result_does_not_reset_stalled_slice_count() {
        let mut goal = goal();
        let receipt = "a".repeat(64);
        let control = GoalControl::Continue {
            progress: "Checked the same object".into(),
            next_step: "Check again".into(),
        };
        goal.claim_slice(1_001).unwrap();
        assert!(
            goal.observe_result_fingerprints(std::slice::from_ref(&receipt))
                .unwrap()
        );
        goal.finish_slice(1, 1, 1, &control, true, true, 1, vec![], 1_002)
            .unwrap();
        assert_eq!(goal.stalled_slices, 0);
        goal.claim_slice(1_003).unwrap();
        assert!(!goal.observe_result_fingerprints(&[receipt]).unwrap());
        goal.finish_slice(1, 1, 2, &control, false, true, 2, vec![], 1_004)
            .unwrap();
        assert_eq!(goal.stalled_slices, 1);
        goal.validate().unwrap();
    }

    #[test]
    fn wait_for_device_and_deadline_revise_and_over_reserved_settle_preserve_invariants() {
        // wait_for_device clears model_wait_attempts before entering Waiting(Device).
        let mut g = goal();
        g.model_wait_attempts = 2;
        g.wait_for_device(1_001).unwrap();
        assert_eq!(g.model_wait_attempts, 0);
        g.validate().unwrap();

        // revise_input past deadline clears device_unavailable_since_unix_ms.
        let mut g = goal();
        g.device_unavailable_since_unix_ms = Some(1_000);
        let past_deadline = g.deadline_unix_ms;
        let next_rev = g.input_revision + 1;
        g.revise_input(next_rev, past_deadline).unwrap();
        assert_eq!(g.state, GoalState::Failed);
        assert_eq!(g.device_unavailable_since_unix_ms, None);
        g.validate().unwrap();

        // settle_with_id releases reservation even when actual usage exceeds reserved bound.
        let mut g = goal();
        g.claim_slice(1_001).unwrap();
        let reserved = GoalUsage {
            model_calls: 1,
            input_tokens: 10,
            ..GoalUsage::default()
        };
        let actual = GoalUsage {
            model_calls: 1,
            input_tokens: 25,
            ..GoalUsage::default()
        };
        g.reserve_with_id("over-est", reserved, 1_001).unwrap();
        assert_eq!(g.settle_with_id("over-est", actual, 1_002), Ok(true));
        assert!(g.budget_reservations.is_empty());
        assert_eq!(
            g.reserved,
            GoalUsage {
                slices: 1,
                ..GoalUsage::default()
            }
        );
        assert_eq!(g.used.input_tokens, 25);
        g.validate().unwrap();
    }
}
