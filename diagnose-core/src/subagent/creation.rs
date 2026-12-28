//! The source evidence of a main conversation's delegation group: the
//! authentic owner input or published occurrence and the model binding,
//! stored outside compressed history.

use desk_agent_protocol::{AgentError, data_lineage::DestinationIdentity};
use serde::{Deserialize, Serialize};

use super::{
    DelegationSource,
    budget::{Allowance, DelegationLimits},
    group::{DelegationGroup, SourceAdmission},
};
use crate::{
    chat::{ChatMessage, ChatRole},
    input_read_context::ReadContextSelection,
    session::{AgentSessionSurface, PersistedAgentSession},
};

mod scheduled;
pub use scheduled::ScheduledCreationSource;

pub const DEFAULT_GROUP_MODEL_CALLS: u64 = 1000;
pub const DEFAULT_GROUP_TOOL_CALLS: u64 = 2000;
pub const MAX_CREATION_ENVELOPE_BYTES: usize = 512 * 1024;
pub const PENDING_SAFETY_REVIEW_OWNER_PLACEHOLDER: &str = "[pending safety review]";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreationEnvelope {
    pub root_conversation_id: String,
    pub actor_id: String,
    pub device_id: String,
    pub targets: Vec<crate::dynamic_run::AgentInputTarget>,
    pub main_request_id: Option<String>,
    pub source: DelegationSource,
    pub parent_input_revision: u64,
    pub parent_control_revision: u64,
    /// Authentic owner input or the exact published occurrence input, never model task text.
    pub owner_requirement: ChatMessage,
    pub scheduled_source: Option<ScheduledCreationSource>,
    pub original_read_context: Option<ReadContextSelection>,
    pub model_destination: DestinationIdentity,
    /// The main conversation's agent data for this source, if it may use any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_seed: Option<Box<crate::ai_agent::delegated_retrieval::DelegatedAgentSeed>>,
}

#[derive(Default)]
pub struct AcceptedOwnerSource<'a> {
    pub targets: &'a [crate::dynamic_run::AgentInputTarget],
    pub main_request_id: Option<&'a str>,
}

impl CreationEnvelope {
    /// Called for the original isolated occurrence before its first model call.
    /// The store supplies occurrence evidence under the current run fence.
    pub fn capture_scheduled(
        session: &PersistedAgentSession,
        source: ScheduledCreationSource,
        model_destination: DestinationIdentity,
    ) -> Result<Self, AgentError> {
        let definition = source.validate()?.clone();
        let run_id = &source.provenance.scheduled_run_id;
        let original = session
            .conversation
            .first()
            .ok_or_else(|| super::invalid("scheduled delegation input missing"))?;
        if !session.agent_role.is_main()
            || session.surface != AgentSessionSurface::AiAgent
            || session.trigger_origin != crate::session::TriggerOrigin::ScheduledTask
            || session.turn_state != crate::session::TurnState::Running
            || session.version != 1
            || session.lease_token == 0
            || session.conversation.len() != 1
            || session.input_revision != 1
            || session.latest_input_seq != 1
            || session.active_control_connection_id.is_some()
            || &session.conversation_id != run_id
            || session.current_request_id.as_deref() != Some(run_id.as_str())
            || session.current_turn_id.as_deref() != Some(format!("{run_id}-turn").as_str())
            || original.message_id != format!("{run_id}:input")
            || original.role != ChatRole::User
            || !original.tool_calls.is_empty()
            || original.tool_call_id.is_some()
            || !original.image_data_urls.is_empty()
            || !session.permission_requests.is_empty()
        {
            return Err(super::invalid(
                "scheduled delegation requires the original isolated claim",
            ));
        }
        let owner_requirement = crate::schedule::published_input::model_bound_published_input(
            run_id,
            &original.text,
            &definition,
            model_destination.clone(),
        )?;
        if original.data_envelope.is_some() && original != &owner_requirement {
            return Err(super::invalid(
                "scheduled delegation cannot relabel another input",
            ));
        }
        let envelope = Self {
            root_conversation_id: session.conversation_id.clone(),
            actor_id: session.actor_id.clone(),
            device_id: session.device_id.clone(),
            targets: vec![crate::dynamic_run::AgentInputTarget::fixed(
                session.device_id.clone(),
            )],
            main_request_id: None,
            source: DelegationSource::ScheduledOccurrence {
                schedule_id: source.provenance.schedule_id.clone(),
                occurrence_id: run_id.clone(),
            },
            parent_input_revision: session.input_revision,
            parent_control_revision: session.control_revision,
            owner_requirement,
            scheduled_source: Some(source),
            original_read_context: None,
            model_destination,
            agent_seed: crate::ai_agent::delegated_retrieval::DelegatedAgentSeed::capture(session),
        };
        envelope.validate()?;
        Ok(envelope)
    }

    /// What a subagent may read of this source's selections: the objects the
    /// owner selected with this input stay readable while the main
    /// conversation keeps them. Consent and live handles stay in the original
    /// conversation.
    pub fn child_read_context(&self) -> Option<ReadContextSelection> {
        let mut selection = self.original_read_context.clone().or_else(|| {
            Some(ReadContextSelection {
                external_issues: Vec::new(),
                external_issue_sources: Vec::new(),
                tool_names: Vec::new(),
                expires_at: None,
                terminal_outputs: Vec::new(),
                object_attachments: Vec::new(),
                live_targets: Vec::new(),
            })
        })?;
        selection.live_targets.clear();
        Some(selection)
    }

    pub fn capture(
        session: &PersistedAgentSession,
        source: DelegationSource,
        owner_requirement: ChatMessage,
        original_read_context: Option<ReadContextSelection>,
        admitted: AcceptedOwnerSource<'_>,
    ) -> Result<Self, AgentError> {
        if !session.agent_role.is_main()
            || session.surface != AgentSessionSurface::AiAgent
            || source.workbench_id() != session.agent_role.workbench_id()
            || (source.workbench_id().is_some()
                && session.agent_role.workbench_request_id() != admitted.main_request_id)
            || (session.device_id.is_empty()
                && !crate::dynamic_run::AgentInputTarget::matches_request(
                    admitted.targets,
                    session,
                ))
        {
            return Err(super::invalid(
                "only a main agent can open a delegation group",
            ));
        }
        let destinations = &owner_requirement
            .data_envelope
            .as_ref()
            .ok_or_else(|| super::invalid("owner input has no model destination"))?
            .allowed_destinations;
        let [model_destination @ DestinationIdentity::Model { .. }] = destinations.as_slice()
        else {
            return Err(super::invalid(
                "owner input does not bind one model destination",
            ));
        };
        let envelope = Self {
            root_conversation_id: session.conversation_id.clone(),
            actor_id: session.actor_id.clone(),
            device_id: session.device_id.clone(),
            targets: if session.device_id.is_empty() {
                admitted.targets.to_vec()
            } else {
                vec![crate::dynamic_run::AgentInputTarget::fixed(
                    session.device_id.clone(),
                )]
            },
            // The approved goal has its own identity, even when a queued request opened it.
            main_request_id: if source.goal_id().is_some() {
                None
            } else {
                admitted.main_request_id.map(str::to_owned)
            },
            source,
            parent_input_revision: session.input_revision,
            parent_control_revision: session.control_revision,
            model_destination: model_destination.clone(),
            owner_requirement,
            original_read_context,
            scheduled_source: None,
            agent_seed: crate::ai_agent::delegated_retrieval::DelegatedAgentSeed::capture(session),
        };
        envelope.validate()?;
        Ok(envelope)
    }

    /// Captures a placeholder delegation source while the owner's input is
    /// pending content-safety review. The placeholder keeps the same message
    /// identity, model destination and `group_id()` without persisting
    /// unreviewed owner text.
    pub fn capture_pending_safety_review(
        session: &PersistedAgentSession,
        source: DelegationSource,
        original_message: &ChatMessage,
        original_read_context: Option<ReadContextSelection>,
        admitted: AcceptedOwnerSource<'_>,
    ) -> Result<Self, AgentError> {
        if original_message.role != ChatRole::User
            || !original_message.tool_calls.is_empty()
            || original_message.tool_call_id.is_some()
            || !original_message.image_data_urls.is_empty()
            || crate::permission_resume::is_resume_control_message(original_message)
        {
            return Err(super::invalid(
                "pending delegation creation requires a plain user message",
            ));
        }
        let destinations = &original_message
            .data_envelope
            .as_ref()
            .ok_or_else(|| super::invalid("owner input has no model destination"))?
            .allowed_destinations;
        let [model_destination @ DestinationIdentity::Model { .. }] = destinations.as_slice()
        else {
            return Err(super::invalid(
                "owner input does not bind one model destination",
            ));
        };
        let mut placeholder = crate::model_message_labels::model_bound_user_message(
            original_message.message_id.clone(),
            PENDING_SAFETY_REVIEW_OWNER_PLACEHOLDER.to_owned(),
            model_destination.clone(),
        )?;
        placeholder.turn_id = original_message.turn_id.clone();
        placeholder.owner_input_kind = original_message.owner_input_kind;
        placeholder.safety_review_status = Some(crate::chat::MessageSafetyReviewStatus::Pending);
        Self::capture(
            session,
            source,
            placeholder,
            original_read_context,
            admitted,
        )
    }

    pub fn is_pending_safety_review(&self) -> bool {
        self.owner_requirement.safety_review_status
            == Some(crate::chat::MessageSafetyReviewStatus::Pending)
    }

    pub fn validate(&self) -> Result<(), AgentError> {
        self.source.validate().map_err(super::invalid)?;
        crate::dynamic_run::AgentInputTarget::validate_all(&self.targets)
            .map_err(super::invalid)?;
        self.model_destination
            .validate()
            .map_err(|_| super::invalid("invalid delegation model binding"))?;
        let message = &self.owner_requirement;
        let label = message
            .data_envelope
            .as_ref()
            .ok_or_else(|| super::invalid("owner input label missing"))?;
        label
            .validate()
            .map_err(|_| super::invalid("invalid owner input label"))?;
        if !super::valid_id(&self.root_conversation_id)
            || self.actor_id.is_empty()
            || (!self.device_id.is_empty()
                && self.targets.as_slice()
                    != [crate::dynamic_run::AgentInputTarget::fixed(
                        self.device_id.clone(),
                    )])
            || self.main_request_id.as_ref().is_some_and(|id| {
                self.source.request_input_revision().is_none()
                    || !crate::native_ids::is(crate::native_ids::Kind::AgentMainRequest, id)
            })
            || self.source.workbench_id().is_some_and(|workbench| {
                !self.device_id.is_empty()
                    || self
                        .targets
                        .iter()
                        .any(|target| target.member_generation.is_none())
                    || self.main_request_id.as_ref().is_none_or(|request| {
                        crate::native_ids::workbench_work_conversation(
                            &self.actor_id,
                            workbench,
                            request,
                        ) != self.root_conversation_id
                    })
            })
            || (self.device_id.is_empty() && !self.source.uses_request_targets())
            || self.parent_input_revision == 0
            || self.parent_control_revision == 0
            || self.parent_input_revision > i64::MAX as u64
            || self.parent_control_revision > i64::MAX as u64
            || self
                .source
                .request_input_revision()
                .is_some_and(|revision| revision != self.parent_input_revision)
            || !matches!(self.model_destination, DestinationIdentity::Model { .. })
            || message.role != ChatRole::User
            || !message.tool_calls.is_empty()
            || message.tool_call_id.is_some()
            || !message.image_data_urls.is_empty()
            || message.text.trim().is_empty()
            || !super::valid_id(&message.message_id)
            || crate::permission_resume::is_resume_control_message(message)
            || label.provenance.source_object_id.as_deref() != Some(message.message_id.as_str())
            || !label.provenance.source_envelope_ids.is_empty()
            || label.allowed_destinations.as_slice() != [self.model_destination.clone()]
            || label.content.size_bytes() != message.text.len() as u64
            || !match &label.content {
                desk_agent_protocol::data_lineage::ContentRef::Message { message_id, .. } => {
                    *message_id == message.message_id
                }
                desk_agent_protocol::data_lineage::ContentRef::ImmutableBlob { .. } => true,
                _ => false,
            }
        {
            return Err(super::invalid(
                "delegation creation does not contain authentic owner input",
            ));
        }
        match (&self.source, &self.scheduled_source) {
            (
                DelegationSource::ScheduledOccurrence {
                    schedule_id,
                    occurrence_id,
                },
                Some(source),
            ) => {
                let definition = source.validate()?;
                if schedule_id != &source.provenance.schedule_id
                    || occurrence_id != &source.provenance.scheduled_run_id
                    || occurrence_id != &self.root_conversation_id
                    || self.parent_input_revision != 1
                    || definition.target_device_id != self.device_id
                    || self.original_read_context.is_some()
                {
                    return Err(super::invalid(
                        "scheduled delegation publication binding changed",
                    ));
                }
                crate::schedule::published_input::validate_published_input(
                    message,
                    occurrence_id,
                    definition,
                    &self.model_destination,
                )?;
            }
            (DelegationSource::ScheduledOccurrence { .. }, None) | (_, Some(_)) => {
                return Err(super::invalid(
                    "delegation source evidence does not match its kind",
                ));
            }
            (DelegationSource::IssueWork { source }, None) => {
                let expected = source.purpose_message(&self.model_destination)?;
                if self.main_request_id.as_deref() != Some(source.request_id.as_str())
                    || message.message_id != expected.message_id
                    || message.text != expected.text
                    || message.data_envelope != expected.data_envelope
                    || self.original_read_context.as_ref().is_none_or(|selection| {
                        selection.external_issue_sources.as_slice() != [source.reference.clone()]
                            || selection.external_issues.len() != 1
                            || selection.external_issues[0].tool_ref() != source.reference.tool_ref
                    })
                    || (source.work_kind == crate::issue_authority::IssueWorkKind::Analysis
                        && !self.targets.is_empty())
                {
                    return Err(super::invalid(
                        "subscription delegation differs from its original purpose or source",
                    ));
                }
            }
            (_, None) => {
                if label.provenance.source_provider_id != "ai-agent-user"
                    || label.provenance.source_tool_name
                        != crate::model_message_labels::sources::USER_MESSAGE
                {
                    return Err(super::invalid(
                        "delegation source is not authentic owner input",
                    ));
                }
            }
        }
        if let Some(selection) = &self.original_read_context {
            selection.validate()?;
        }
        if serde_json::to_vec(self)
            .map_err(|_| super::invalid("invalid creation envelope"))?
            .len()
            > MAX_CREATION_ENVELOPE_BYTES
        {
            return Err(super::invalid("delegation creation context is too large"));
        }
        Ok(())
    }

    /// Native task intake supplies a frozen target independently from later
    /// owner selections. Retain the original owner and model lineage. The
    /// run's group follows the conversation's current control revision: a
    /// stop and a queue resume advance it without new owner input, and calls
    /// from before the stop stay refused by their own turn fences.
    pub fn for_conversation_resume(
        &self,
        session: &PersistedAgentSession,
    ) -> Result<Self, AgentError> {
        if self.is_pending_safety_review() {
            return Err(super::invalid(
                "delegation source is still pending safety review",
            ));
        }
        let binding = session
            .scheduled_request
            .as_ref()
            .ok_or_else(|| super::invalid("native timer input is missing"))?;
        binding.validate(session).map_err(super::invalid)?;
        if self.actor_id != session.actor_id
            || self.device_id != session.device_id
            || self.root_conversation_id != session.conversation_id
            || self.parent_input_revision != session.input_revision
        {
            return Err(super::invalid(
                "native timer source differs from its original owner",
            ));
        }
        let mut creation = self.clone();
        creation.parent_control_revision = session.control_revision;
        creation.source = DelegationSource::ConversationResume {
            schedule_id: binding.schedule_id.clone(),
            run_id: binding.run_id.clone(),
            input_revision: session.input_revision,
        };
        creation.targets = vec![binding.execution_target.clone()];
        creation.original_read_context = binding.original_read_context.clone();
        creation.validate()?;
        Ok(creation)
    }

    /// The group id is the unique identity of this delegation source, so a
    /// concurrent initialization on any instance converges on one group.
    pub fn group_id(&self) -> Result<String, AgentError> {
        self.validate()?;
        Ok(crate::native_ids::stable(
            crate::native_ids::Kind::DelegationGroup,
            &(
                &self.root_conversation_id,
                &self.actor_id,
                &self.device_id,
                &self.source,
                &self.main_request_id,
                self.parent_input_revision,
                self.parent_control_revision,
            ),
        ))
    }

    pub fn new_group(
        &self,
        goal: Option<&crate::goal::GoalRun>,
    ) -> Result<DelegationGroup, AgentError> {
        self.validate()?;
        let mut limits = DelegationLimits {
            total: Allowance {
                model_calls: DEFAULT_GROUP_MODEL_CALLS,
                tool_calls: DEFAULT_GROUP_TOOL_CALLS,
                tokens: None,
            },
            max_context_tokens: crate::MAX_MODEL_CONTEXT_TOKENS as u64,
        };
        match (&self.source, goal) {
            (DelegationSource::Goal { goal_id }, Some(goal))
                if goal_id == &goal.goal_id
                    && goal.conversation_id == self.root_conversation_id
                    && goal.owner_id == self.actor_id
                    && goal.device_id == self.device_id
                    && (!self.device_id.is_empty()
                        || self.targets.as_slice()
                            == std::slice::from_ref(&goal.execution_target))
                    && goal.input_revision == self.parent_input_revision =>
            {
                goal.validate()
                    .map_err(|_| super::invalid("invalid delegation goal source"))?;
                let binding =
                    crate::goal::GoalModelBinding::from_destination(&self.model_destination)
                        .map_err(|_| super::invalid("invalid source model binding"))?;
                if !goal.model_binding.follows(&binding) {
                    return Err(super::invalid("source model binding changed"));
                }
                limits.total.model_calls = limits
                    .total
                    .model_calls
                    .min(u64::from(goal.limits.model_calls));
                limits.total.tool_calls = limits
                    .total
                    .tool_calls
                    .min(u64::from(goal.limits.tool_calls));
                limits.total.tokens = goal.effective_budget_limits().model_tokens;
            }
            (DelegationSource::Goal { .. }, _) | (_, Some(_)) => {
                return Err(super::invalid("delegation goal source mismatch"));
            }
            (DelegationSource::ScheduledOccurrence { .. }, None) => {
                let source = self
                    .scheduled_source
                    .as_ref()
                    .ok_or_else(|| super::invalid("scheduled source missing"))?;
                let definition = source.validate()?;
                limits.total.tool_calls = limits
                    .total
                    .tool_calls
                    .min(u64::from(definition.budget.max_calls_per_run));
                limits.total.tokens = Some(definition.budget.max_model_tokens_per_run);
            }
            _ => {}
        }
        let group = DelegationGroup {
            group_id: self.group_id()?,
            root_conversation_id: self.root_conversation_id.clone(),
            actor_id: self.actor_id.clone(),
            device_id: self.device_id.clone(),
            source: self.source.clone(),
            source_epoch: 1,
            source_admission: SourceAdmission::Open,
            parent_input_revision: self.parent_input_revision,
            parent_control_revision: self.parent_control_revision,
            parent_active: true,
            limits,
            budget: Default::default(),
            version: 1,
        };
        group.validate().map_err(super::invalid)?;
        Ok(group)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chat::MessageSafetyReviewStatus,
        model_message_labels::{model_bound_user_message, sources::USER_MESSAGE},
    };
    use desk_agent_protocol::AgentScope;

    fn model_destination() -> DestinationIdentity {
        DestinationIdentity::Model {
            connection_id: "conn-1".into(),
            connection_revision: 1,
            model_id: "model-1".into(),
            profile_revision: 1,
        }
    }

    fn main_session() -> PersistedAgentSession {
        let mut session = PersistedAgentSession::new(
            "conv-1",
            "owner-1",
            "dev-1",
            1,
            AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-12-28T00:00:00Z",
        );
        session.surface = AgentSessionSurface::AiAgent;
        session.input_revision = 2;
        session.control_revision = 3;
        session
    }

    #[test]
    fn pending_safety_review_envelope_validates_hides_text_and_keeps_group_id() {
        let session = main_session();
        let source = DelegationSource::UserInput {
            input_revision: session.input_revision,
        };
        let mut original = model_bound_user_message(
            "msg-1".into(),
            "sensitive unreviewed owner text".into(),
            model_destination(),
        )
        .unwrap();
        original.turn_id = Some("turn-9".into());
        original.image_data_urls.clear();
        original.reasoning = Some("must not copy".into());

        let pending = CreationEnvelope::capture_pending_safety_review(
            &session,
            source.clone(),
            &original,
            None,
            AcceptedOwnerSource::default(),
        )
        .unwrap();
        let real = CreationEnvelope::capture(
            &session,
            source,
            original.clone(),
            None,
            AcceptedOwnerSource::default(),
        )
        .unwrap();

        pending.validate().unwrap();
        assert!(pending.is_pending_safety_review());
        assert!(!real.is_pending_safety_review());
        assert_eq!(
            pending.owner_requirement.text,
            PENDING_SAFETY_REVIEW_OWNER_PLACEHOLDER
        );
        assert_eq!(pending.owner_requirement.message_id, original.message_id);
        assert_eq!(pending.owner_requirement.turn_id, original.turn_id);
        assert!(pending.owner_requirement.reasoning.is_none());
        assert_eq!(
            pending.owner_requirement.safety_review_status,
            Some(MessageSafetyReviewStatus::Pending)
        );
        let label = pending.owner_requirement.data_envelope.as_ref().unwrap();
        assert_eq!(label.provenance.source_provider_id, "ai-agent-user");
        assert_eq!(label.provenance.source_tool_name, USER_MESSAGE);
        assert_eq!(
            label.content.size_bytes(),
            PENDING_SAFETY_REVIEW_OWNER_PLACEHOLDER.len() as u64
        );
        assert_eq!(pending.group_id().unwrap(), real.group_id().unwrap());
        let json = serde_json::to_string(&pending).unwrap();
        assert!(!json.contains("sensitive unreviewed owner text"));
        assert!(!json.contains("must not copy"));
        assert!(pending.for_conversation_resume(&session).is_err());
    }
}
