//! Owner agent data a subagent receives from its main conversation: the
//! personalization and retrieval consent the main conversation had when it
//! sent the subagent's input, under the subagent's own retrieval scope.

use super::{
    data_control::AgentDataSession, history::AgentRetrievalBudget,
    memory_access::MemoryAccessScope, scheduled_retrieval::TaskAgentDataSeed,
};
use crate::{
    native_ids::{self, Kind},
    session::PersistedAgentSession,
};
use desk_agent_protocol::ai_agent::{history::HistoryAccessScope, limits::AgentDataLimits};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegatedAgentSeed {
    pub limits: Box<AgentDataLimits>,
    pub source_device_ref: String,
    pub source_instance_id: Option<String>,
    pub owner: TaskAgentDataSeed,
    pub history_scope: Option<Box<HistoryAccessScope>>,
    pub memory_scope: Option<Box<MemoryAccessScope>>,
}

impl DelegatedAgentSeed {
    /// The main conversation's agent data, when its current turn may use
    /// it. A temporary conversation, an external source such as an issue
    /// subscription, or a task definition without an owner chat input gives
    /// the child none.
    pub fn capture(root: &PersistedAgentSession) -> Option<Box<Self>> {
        if !root.agent_role.is_main() || !super::data_access::eligible_origin(root) {
            return None;
        }
        let data = root.agent_data.as_deref()?;
        if data.current_actor_input_seq == 0 {
            return None;
        }
        Some(Box::new(Self {
            limits: data.limits.clone(),
            source_device_ref: data.source_device_ref.clone(),
            source_instance_id: data.source_instance_id.clone(),
            owner: TaskAgentDataSeed {
                actor_input_seq: data.current_actor_input_seq,
                input_recorded_at_unix_ms: data.current_input_recorded_at_unix_ms,
                input_timezone: data.current_input_timezone.clone(),
                instructions: data.instructions.clone(),
                memory_state_generation: data.memory_state_generation,
                control_generation: data.control_generation,
            },
            history_scope: data.history_access_scope.clone(),
            memory_scope: data.memory_access_scope.clone(),
        }))
    }

    /// Replace the subagent's agent data at a new activation. Each activation
    /// has its own retrieval episode and budget; like a main conversation's,
    /// the scopes name the subagent's conversation and carry no task id.
    pub fn bind(
        seed: Option<&Self>,
        session: &mut PersistedAgentSession,
    ) -> Result<(), &'static str> {
        if session.agent_role.subagent().is_none() {
            return Err("delegated agent data requires a subagent");
        }
        let Some(seed) = seed else {
            session.agent_data = None;
            return Ok(());
        };
        let episode = native_ids::stable(
            Kind::RetrievalEpisode,
            &(
                "subagent-retrieval-v1",
                &session.actor_id,
                &session.conversation_id,
                session.latest_input_seq,
            ),
        );
        let conversation_id = session.conversation_id.clone();
        let mut history = seed.history_scope.clone();
        if let Some(scope) = &mut history {
            scope.root_conversation_id = conversation_id.clone();
            scope.task_id = None;
            scope.retrieval_episode_id = episode.clone();
            scope.validate()?;
        }
        let mut memory = seed.memory_scope.clone();
        if let Some(scope) = &mut memory {
            scope.root_conversation_id = conversation_id;
            scope.task_id = None;
            scope.retrieval_episode_id = episode.clone();
            scope.validate()?;
        }
        let data = AgentDataSession {
            limits: seed.limits.clone(),
            temporary: false,
            source_device_ref: seed.source_device_ref.clone(),
            source_instance_id: seed.source_instance_id.clone(),
            current_actor_input_seq: seed.owner.actor_input_seq,
            current_input_recorded_at_unix_ms: seed.owner.input_recorded_at_unix_ms,
            current_input_timezone: seed.owner.input_timezone.clone(),
            instructions: seed.owner.instructions.clone(),
            memory_state_generation: seed.owner.memory_state_generation,
            control_generation: seed.owner.control_generation,
            current_memories: Vec::new(),
            retrieval_budget: AgentRetrievalBudget::with_limits(
                episode,
                seed.limits.retrieval.episode,
            )?,
            retrieval_task_id: None,
            history_access_scope: history,
            memory_access_scope: memory,
            history_dependencies: Vec::new(),
            read_uses: Vec::new(),
        };
        data.validate()?;
        session.agent_data = Some(Box::new(data));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{registry::ToolEffect, session::TriggerOrigin};
    use desk_agent_protocol::ai_agent::user_instructions::AgentDataSettings;

    fn main_session() -> PersistedAgentSession {
        let mut session = crate::ai_agent::test_support::personal_session("owner", "root", "");
        let settings = AgentDataSettings {
            automatic_memory_enabled: true,
            model_history_search_enabled: true,
            ..Default::default()
        };
        let data = session.agent_data.as_mut().unwrap();
        data.history_access_scope = super::super::data_access::owner_history_scope(
            "owner",
            "root",
            "",
            1,
            100,
            "episode-1",
            1,
            &settings,
            "UTC",
            false,
        )
        .unwrap();
        data.memory_access_scope = super::super::memory_access::owner_memory_scope(
            "owner",
            "root",
            "",
            1,
            100,
            "episode-1",
            1,
            &settings,
            false,
        )
        .unwrap();
        session.input_revision = 1;
        session.trigger_origin = TriggerOrigin::User;
        session.bind_agent_input_targets(&[]).unwrap();
        session
    }

    fn child() -> PersistedAgentSession {
        let mut child =
            PersistedAgentSession::subagent_for_test("sa_child", "owner", "", "root", &[]);
        child.trigger_origin = TriggerOrigin::SubAgentMailbox;
        child
    }

    #[test]
    fn a_child_uses_its_main_conversations_owner_data_in_its_own_scope() {
        let main = main_session();
        let seed = DelegatedAgentSeed::capture(&main).expect("owner input may use its data");
        let mut child = child();
        DelegatedAgentSeed::bind(Some(&seed), &mut child).unwrap();
        let data = child.agent_data.as_deref().unwrap();
        let root = main.agent_data.as_deref().unwrap();
        assert_eq!(data.instructions, root.instructions);
        assert_eq!(data.current_actor_input_seq, root.current_actor_input_seq);
        // Like a main conversation, the subagent's scope has no task id.
        assert_eq!(data.retrieval_task_id, None);
        let history = data.history_access_scope.as_deref().unwrap();
        let memory = data.memory_access_scope.as_deref().unwrap();
        for (root_id, task, episode) in [
            (
                &history.root_conversation_id,
                &history.task_id,
                &history.retrieval_episode_id,
            ),
            (
                &memory.root_conversation_id,
                &memory.task_id,
                &memory.retrieval_episode_id,
            ),
        ] {
            assert_eq!(root_id, "sa_child");
            assert_eq!(*task, None);
            assert_eq!(episode, &data.retrieval_budget.episode_id);
        }
        assert_ne!(
            data.retrieval_budget.episode_id,
            root.retrieval_budget.episode_id
        );
        assert!(super::super::data_access::eligible_origin(&child));
        assert!(super::super::data_access::usable_history_scope(&child, 200).is_some());
        assert!(super::super::memory_access::usable_memory_scope(&child, 200).is_some());
        let stored = child.encode_json_for_storage().unwrap();
        assert_eq!(PersistedAgentSession::decode_json(&stored).unwrap(), child);

        // Each activation has its own retrieval budget.
        let mut next = child.clone();
        next.begin_subagent_activation().unwrap();
        DelegatedAgentSeed::bind(Some(&seed), &mut next).unwrap();
        assert_ne!(
            next.agent_data
                .as_deref()
                .unwrap()
                .retrieval_budget
                .episode_id,
            data.retrieval_budget.episode_id
        );
        // An activation without a seed carries no owner data.
        DelegatedAgentSeed::bind(None, &mut next).unwrap();
        assert!(next.agent_data.is_none());
        assert!(!super::super::data_access::eligible_origin(&next));
        // Later activations keep the first input revision and read back.
        for _ in 0..2 {
            next.begin_subagent_activation().unwrap();
            assert_eq!(next.input_revision, 1);
            let stored = next.encode_json_for_storage().unwrap();
            assert_eq!(PersistedAgentSession::decode_json(&stored).unwrap(), next);
        }
    }

    #[test]
    fn only_a_main_turn_that_may_use_owner_data_seeds_a_child() {
        assert!(DelegatedAgentSeed::capture(&main_session()).is_some());
        let mut temporary = main_session();
        let data = temporary.agent_data.as_mut().unwrap();
        data.temporary = true;
        data.history_access_scope = None;
        data.memory_access_scope = None;
        assert!(DelegatedAgentSeed::capture(&temporary).is_none());
        let mut subscription = main_session();
        subscription.trigger_origin = TriggerOrigin::IssueSubscription;
        assert!(DelegatedAgentSeed::capture(&subscription).is_none());
        let mut without_input = main_session();
        without_input.agent_data = None;
        assert!(DelegatedAgentSeed::capture(&without_input).is_none());
    }

    #[test]
    fn a_child_has_owner_data_tools_but_not_delegation_or_goal_proposals() {
        let child = child();
        for allowed in [
            ToolEffect::MemoryQuery,
            ToolEffect::MemoryWrite,
            ToolEffect::AgentHistory,
        ] {
            assert!(child.agent_role.allows_effect(allowed), "{allowed:?}");
        }
        for denied in [
            ToolEffect::GoalOpenPlanning,
            ToolEffect::GoalControl,
            ToolEffect::SubAgentPlanning,
            ToolEffect::SubAgentControl,
        ] {
            assert!(!child.agent_role.allows_effect(denied), "{denied:?}");
        }
    }
}
