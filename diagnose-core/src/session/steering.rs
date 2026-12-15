//! Owner input revisions that share a single planning turn.
use super::{AgentSessionSurface, PersistedAgentSession, TriggerOrigin};
use crate::chat::ChatRole;
use desk_agent_protocol::ai_agent::{SteerMember, SteerTarget};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SteeringRound {
    pub target: SteerTarget,
    // A claim replaces the original turn ID. Unresolved waits stay phase-exact.
    #[serde(default)]
    pub targets_turn: bool,
    pub members: Vec<SteerMember>,
    pub turn_id: Option<String>,
}

impl PersistedAgentSession {
    /// Called before the save that starts a tool or returns to planning.
    /// Progress saves within a phase must leave the target unchanged.
    pub(crate) fn advance_steering_phase(&mut self) {
        self.steering_phase = self.version.saturating_add(1);
        if self
            .steering
            .as_ref()
            .is_some_and(|round| round.turn_id.is_some())
        {
            self.steering = None;
        }
    }

    pub fn steer_target(&self) -> Option<SteerTarget> {
        // Reviewing a proposal resumes the original task even when the decision
        // was automatic. Keep this separate from permission to ask new questions.
        let owner_proposal_resume = self.trigger_origin == TriggerOrigin::ProposalDecision
            && self.owner_request
            && self.agent_role.is_main();
        if self.surface != AgentSessionSurface::AiAgent
            || self.input_revision == 0
            || self.main_stopped
            || self.scheduled_request.is_some()
            || self.focus_epoch.goal_segment.is_some()
            || self.agent_role.workbench_id().is_some()
            || self.agent_role.issue_source().is_some()
            || !(owner_proposal_resume || self.owner_request_turn())
            || self.execution_state.unknown().is_some()
        {
            return None;
        }
        if let Some(round) = &self.steering
            && round.turn_id.is_none()
        {
            return (round.target.control_revision == self.control_revision)
                .then(|| round.target.clone());
        }
        let wait = self
            .decision_pause
            .as_ref()
            .map(|pause| &pause.id)
            .or_else(|| {
                self.awaiting_permission
                    .as_ref()
                    .map(|call| &call.request_id)
            })
            .or_else(|| {
                self.released_permission_call
                    .as_ref()
                    .map(|call| &call.request_id)
            })
            .or_else(|| self.subagent_wait.as_ref().map(|wait| &wait.wait_id));
        let anchor = if let Some(id) = wait {
            id.clone()
        } else {
            if !self.turn_state.is_active() {
                return None;
            }
            let turn_id = self.current_turn_id.as_ref()?;
            if self.conversation.last().is_some_and(|m| {
                m.turn_id.as_ref() == Some(turn_id)
                    && m.role == ChatRole::Assistant
                    && m.tool_calls.is_empty()
            }) {
                return None;
            }
            if let Some(round) = &self.steering
                && round.turn_id.as_ref() == Some(turn_id)
                && round.target.control_revision == self.control_revision
            {
                return Some(round.target.clone());
            }
            self.steering_permission_id
                .as_ref()
                .unwrap_or(turn_id)
                .clone()
        };
        Some(SteerTarget {
            input_revision: self.input_revision,
            control_revision: self.control_revision,
            phase_version: self.steering_phase,
            anchor,
        })
    }

    /// An open planning round keeps its original anchor across claims and
    /// subsequent adjustments, even after its first model call was released.
    pub fn is_turn_target(&self, target: &SteerTarget) -> bool {
        self.current_turn_id.as_ref() == Some(&target.anchor)
            || self.steering_permission_id.as_ref() == Some(&target.anchor)
            || self
                .steering
                .as_ref()
                .is_some_and(|r| r.targets_turn && &r.target == target)
    }

    /// Called under the conversation lock, before the input version advances.
    pub fn accept_adjustment(
        &mut self,
        expected: &SteerTarget,
        request_id: &str,
        message_id: &str,
    ) -> Result<(), &'static str> {
        if self.steer_target().as_ref() != Some(expected) {
            return Err("The selected work has changed. Refresh the conversation.");
        }
        if self.adjustment_budget_group_id.is_none() {
            self.adjustment_budget_group_id = self.delegation_group_id.clone();
        }
        let input_revision = self
            .input_revision
            .checked_add(1)
            .ok_or("input revision exhausted")?;
        let targets_turn = self.is_turn_target(expected);
        if self
            .steering
            .as_ref()
            .is_some_and(|round| round.turn_id.is_some())
        {
            self.steering = None;
        }
        let round = self.steering.get_or_insert_with(|| {
            Box::new(SteeringRound {
                target: expected.clone(),
                targets_turn,
                members: vec![],
                turn_id: None,
            })
        });
        round.members.push(SteerMember {
            main_request_id: request_id.to_owned(),
            client_message_id: message_id.to_owned(),
            input_revision,
        });
        Ok(())
    }

    /// After a step begins the open round is cleared. Its user messages
    /// keep the shared turn ID across approval decisions and restarts.
    pub fn preceding_adjustments<'a>(&'a self, driver: &str) -> Vec<(u64, &'a str)> {
        if let Some(round) = &self.steering
            && round
                .members
                .last()
                .is_some_and(|member| member.client_message_id == driver)
        {
            return round
                .members
                .iter()
                .take(round.members.len() - 1)
                .map(|member| (member.input_revision, member.client_message_id.as_str()))
                .collect();
        }
        let Some(index) = self
            .conversation
            .iter()
            .position(|m| m.message_id == driver)
        else {
            return vec![];
        };
        let Some(turn) = self.conversation[index].turn_id.as_ref() else {
            return vec![];
        };
        self.conversation[..index]
            .iter()
            .rev()
            .filter(|m| {
                m.role == ChatRole::User
                    && m.turn_id.as_ref() == Some(turn)
                    && !crate::permission_resume::is_resume_control_message(m)
            })
            .zip((1..self.input_revision).rev())
            .map(|(message, revision)| (revision, message.message_id.as_str()))
            .collect()
    }

    pub fn bind_adjustments(&mut self, turn_id: &str) -> Result<(), &'static str> {
        let Some(round) = &mut self.steering else {
            return Ok(());
        };
        if round.turn_id.is_some() {
            return Ok(());
        }
        for member in &round.members {
            let message = self
                .conversation
                .iter_mut()
                .find(|m| m.role == ChatRole::User && m.message_id == member.client_message_id)
                .ok_or("missing adjustment")?;
            message.turn_id = Some(turn_id.to_owned());
        }
        round.turn_id = Some(turn_id.to_owned());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{chat::ChatMessage, session::TurnState};
    use desk_agent_protocol::AgentScope;

    fn running() -> PersistedAgentSession {
        let mut s = PersistedAgentSession::new(
            "chat",
            "owner",
            "dev",
            1,
            AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-12-13T00:00:00Z",
        );
        s.surface = AgentSessionSurface::AiAgent;
        s.turn_state = TurnState::Running;
        s.current_turn_id = Some("a".into());
        s.input_revision = 1;
        s
    }

    #[test]
    fn proposal_resume_keeps_only_the_original_owner_task_steerable() {
        let mut s = running();
        s.adopt_trigger(TriggerOrigin::User, "a");
        let before_review = s.steer_target().unwrap();
        s.current_turn_id = Some("resume".into());
        s.adopt_trigger(TriggerOrigin::ProposalDecision, "resume");
        assert!(!s.owner_request_turn());
        let target = s.steer_target().unwrap();
        assert_eq!(target.anchor, "resume");
        assert!(s.accept_adjustment(&before_review, "b", "b").is_err());
        s.accept_adjustment(&target, "b", "b").unwrap();
        s.input_revision += 1;
        s.accept_adjustment(&target, "c", "c").unwrap();
        assert_eq!(s.steering.as_ref().unwrap().members.len(), 2);
        s.main_stopped = true;
        assert!(s.steer_target().is_none());

        for origin in [
            TriggerOrigin::ScheduledTask,
            TriggerOrigin::IssueSubscription,
        ] {
            let mut other = running();
            other.adopt_trigger(origin, "a");
            other.adopt_trigger(TriggerOrigin::ProposalDecision, "resume");
            assert!(other.steer_target().is_none());
        }
    }

    #[test]
    fn consecutive_inputs_keep_individual_identity_across_receipt_order() {
        let mut s = running();
        let target = s.steer_target().unwrap();
        for id in ["c", "b", "d"] {
            s.accept_adjustment(&target, id, id).unwrap();
            s.conversation
                .push(ChatMessage::text(id, ChatRole::User, id));
            s.input_revision += 1;
            s.version += 1;
            assert_eq!(s.steer_target(), Some(target.clone()));
        }
        s.current_turn_id = Some("next".into());
        s.bind_adjustments("next").unwrap();
        assert!(
            s.conversation
                .iter()
                .all(|m| m.turn_id.as_deref() == Some("next"))
        );
        let round = s.steering.as_ref().unwrap();
        assert_eq!(
            round
                .members
                .iter()
                .map(|m| (m.client_message_id.as_str(), m.input_revision))
                .collect::<Vec<_>>(),
            [("c", 2), ("b", 3), ("d", 4)]
        );
        assert_eq!(s.steer_target(), Some(target.clone()));
        assert_eq!(s.preceding_adjustments("d"), [(2, "c"), (3, "b")]);
        s.advance_steering_phase();
        assert_eq!(s.preceding_adjustments("d"), [(3, "b"), (2, "c")]);
        assert!(s.accept_adjustment(&target, "e", "e").is_err());
    }

    #[test]
    fn no_target_after_stop_or_final_answer_and_stale_clicks_cannot_change_work() {
        let mut s = running();
        let target = s.steer_target().unwrap();
        s.version += 1;
        assert_eq!(s.steer_target(), Some(target.clone()));
        s.advance_steering_phase();
        assert!(s.accept_adjustment(&target, "b", "b").is_err());
        assert!(s.steering.is_none());
        s.main_stopped = true;
        assert!(s.steer_target().is_none());
        s.main_stopped = false;
        s.conversation
            .push(ChatMessage::text("answer", ChatRole::Assistant, "done").with_turn_id("a"));
        assert!(s.steer_target().is_none());
        s.turn_state = TurnState::Idle;
        assert!(s.steer_target().is_none());
    }
}
