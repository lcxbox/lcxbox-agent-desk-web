//! Server-owned role and source, outside compressed history.

use serde::{Deserialize, Serialize};

use super::valid_id;
use crate::registry::ToolEffect;

/// What started the main conversation's current work: the context of its
/// delegation group, used to close the tasks it assigned when that source ends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DelegationSource {
    UserInput {
        input_revision: u64,
    },
    WorkbenchOwner {
        workbench_id: String,
        input_revision: u64,
    },
    IssueWork {
        source: Box<crate::issue_authority::IssueWorkSource>,
    },
    Goal {
        goal_id: String,
    },
    ConversationResume {
        schedule_id: String,
        run_id: String,
        input_revision: u64,
    },
    ScheduledOccurrence {
        schedule_id: String,
        occurrence_id: String,
    },
}

impl DelegationSource {
    pub fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::UserInput { input_revision } if *input_revision > 0 => Ok(()),
            Self::WorkbenchOwner {
                workbench_id,
                input_revision,
            } if valid_id(workbench_id) && *input_revision > 0 => Ok(()),
            Self::Goal { goal_id } if valid_id(goal_id) => Ok(()),
            Self::ScheduledOccurrence {
                schedule_id,
                occurrence_id,
            } if valid_id(schedule_id) && valid_id(occurrence_id) => Ok(()),
            Self::ConversationResume {
                schedule_id,
                run_id,
                input_revision,
            } if valid_id(schedule_id) && valid_id(run_id) && *input_revision > 0 => Ok(()),
            Self::IssueWork { source } => source.validate(),
            _ => Err("invalid delegation source"),
        }
    }

    /// The source of the main conversation's current owner input.
    pub fn request_input(session: &crate::session::PersistedAgentSession) -> Self {
        if let Some(source) = session.agent_role.issue_source() {
            return Self::IssueWork {
                source: Box::new(source.clone()),
            };
        }
        let input_revision = session.input_revision;
        match session.agent_role.workbench_id() {
            Some(workbench_id) => Self::WorkbenchOwner {
                workbench_id: workbench_id.into(),
                input_revision,
            },
            None => Self::UserInput { input_revision },
        }
    }

    /// The owner input revision of an input-started source.
    pub fn request_input_revision(&self) -> Option<u64> {
        match self {
            Self::UserInput { input_revision }
            | Self::WorkbenchOwner { input_revision, .. }
            | Self::ConversationResume { input_revision, .. } => Some(*input_revision),
            Self::IssueWork { .. } => Some(1),
            _ => None,
        }
    }

    /// Whether the source's devices are the input's selected targets rather
    /// than one fixed device.
    pub fn uses_request_targets(&self) -> bool {
        self.request_input_revision().is_some() || self.goal_id().is_some()
    }

    pub fn workbench_id(&self) -> Option<&str> {
        match self {
            Self::WorkbenchOwner { workbench_id, .. } => Some(workbench_id),
            Self::IssueWork { source } => Some(&source.workbench_id),
            _ => None,
        }
    }

    pub fn goal_id(&self) -> Option<&str> {
        match self {
            Self::Goal { goal_id } => Some(goal_id),
            _ => None,
        }
    }
}

pub fn validate_task(title: &str, details: &str, criteria: &[String]) -> Result<(), &'static str> {
    if title.trim().is_empty()
        || title.chars().count() > super::MAX_TASK_TITLE_CHARS
        || title.chars().any(char::is_control)
    {
        return Err("invalid task title");
    }
    if details.chars().count() > super::MAX_TASK_DETAILS_CHARS {
        return Err("invalid task details");
    }
    if criteria.len() > super::MAX_ACCEPTANCE_CRITERIA
        || criteria.iter().any(|criterion| {
            criterion.trim().is_empty()
                || criterion.chars().count() > super::MAX_ACCEPTANCE_CRITERION_CHARS
        })
    {
        return Err("invalid task acceptance criteria");
    }
    Ok(())
}

/// The main conversation a subagent belongs to, fixed when it is created. A
/// workbench work's source never changes, so its subagent keeps a copy of
/// the work's workbench and issue source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubAgentIdentity {
    pub subagent_id: String,
    pub root_conversation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workbench_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_source: Option<Box<crate::issue_authority::IssueWorkSource>>,
}

impl SubAgentIdentity {
    /// The identity of a subagent created by `root`.
    pub fn of_root(
        subagent_id: &str,
        root: &crate::session::PersistedAgentSession,
    ) -> Result<Self, &'static str> {
        if !root.agent_role.can_create_subagents() || !valid_id(subagent_id) {
            return Err("only a main conversation creates subagents");
        }
        Ok(Self {
            subagent_id: subagent_id.into(),
            root_conversation_id: root.conversation_id.clone(),
            workbench_id: root.agent_role.workbench_id().map(str::to_owned),
            issue_source: root.agent_role.issue_source().cloned().map(Box::new),
        })
    }

    pub fn validate(&self, child_conversation_id: &str) -> Result<(), &'static str> {
        if !valid_id(&self.subagent_id)
            || !valid_id(&self.root_conversation_id)
            || self.root_conversation_id == child_conversation_id
            || self.workbench_id.as_ref().is_some_and(|id| !valid_id(id))
        {
            return Err("invalid subagent identity");
        }
        if let Some(source) = &self.issue_source {
            source.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentRole {
    #[default]
    Main,
    Coordinator {
        workbench_id: String,
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        issue_source: Option<Box<crate::issue_authority::IssueWorkSource>>,
    },
    SubAgent {
        identity: Box<SubAgentIdentity>,
    },
}

impl AgentRole {
    /// A subagent of `root_conversation_id`, for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn subagent_for_test(root_conversation_id: &str) -> Self {
        Self::SubAgent {
            identity: Box::new(SubAgentIdentity {
                subagent_id: "subagent".into(),
                root_conversation_id: root_conversation_id.into(),
                workbench_id: None,
                issue_source: None,
            }),
        }
    }

    /// The issue subscription this conversation works for, also for a
    /// subagent of an issue work.
    pub fn issue_source(&self) -> Option<&crate::issue_authority::IssueWorkSource> {
        match self {
            Self::Coordinator { issue_source, .. } => issue_source.as_deref(),
            Self::SubAgent { identity } => identity.issue_source.as_deref(),
            Self::Main => None,
        }
    }

    pub fn is_main(&self) -> bool {
        self.subagent().is_none()
    }

    /// Only a main conversation or a workbench work creates subagents.
    pub fn can_create_subagents(&self) -> bool {
        self.is_main()
    }

    /// The workbench of a coordinator or of a subagent of one of its works.
    pub fn workbench_id(&self) -> Option<&str> {
        match self {
            Self::Coordinator { workbench_id, .. } => Some(workbench_id),
            Self::SubAgent { identity } => identity.workbench_id.as_deref(),
            Self::Main => None,
        }
    }

    pub fn workbench_request_id(&self) -> Option<&str> {
        match self {
            Self::Coordinator { request_id, .. } => request_id.as_deref(),
            _ => None,
        }
    }

    /// The conversation whose owner secrets this conversation may use, and
    /// the root conversation or workbench whose deletion removes them. A
    /// subagent uses its root conversation's secrets.
    pub fn secret_scope<'a>(&'a self, conversation_id: &'a str) -> (&'a str, &'a str) {
        let scope = self.subagent().map_or(conversation_id, |identity| {
            identity.root_conversation_id.as_str()
        });
        (scope, self.workbench_id().unwrap_or(scope))
    }

    pub fn subagent(&self) -> Option<&SubAgentIdentity> {
        match self {
            Self::SubAgent { identity } => Some(identity),
            Self::Main | Self::Coordinator { .. } => None,
        }
    }

    pub fn allows_effect(&self, effect: ToolEffect) -> bool {
        if effect == ToolEffect::SubAgentReport {
            return self.subagent().is_some();
        }
        if matches!(effect, ToolEffect::Mutating | ToolEffect::ExternalWrite)
            && matches!(self, Self::Coordinator { .. })
        {
            return false;
        }
        self.is_main()
            || !matches!(
                effect,
                ToolEffect::GoalOpenPlanning
                    | ToolEffect::GoalControl
                    | ToolEffect::SubAgentPlanning
                    | ToolEffect::SubAgentControl
                    | ToolEffect::SubAgentQuery
                    | ToolEffect::SubAgentWait
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn subagent() -> AgentRole {
        AgentRole::SubAgent {
            identity: Box::new(SubAgentIdentity {
                subagent_id: "subagent".into(),
                root_conversation_id: "root".into(),
                workbench_id: None,
                issue_source: None,
            }),
        }
    }

    #[test]
    fn secrets_are_scoped_to_the_root_and_removed_with_the_root_or_workbench() {
        assert_eq!(AgentRole::Main.secret_scope("main"), ("main", "main"));
        assert_eq!(subagent().secret_scope("child"), ("root", "root"));
        let work = AgentRole::Coordinator {
            workbench_id: "workbench".into(),
            request_id: Some("request".into()),
            issue_source: None,
        };
        assert_eq!(work.secret_scope("work"), ("work", "workbench"));
        let work_child = AgentRole::SubAgent {
            identity: Box::new(SubAgentIdentity {
                subagent_id: "subagent".into(),
                root_conversation_id: "work".into(),
                workbench_id: Some("workbench".into()),
                issue_source: None,
            }),
        };
        assert_eq!(work_child.secret_scope("child"), ("work", "workbench"));
    }

    #[test]
    fn a_subagent_differs_from_its_main_agent_only_in_delegation_and_goals() {
        let child = subagent();
        let main = AgentRole::Main;
        for effect in [
            ToolEffect::GoalOpenPlanning,
            ToolEffect::GoalControl,
            ToolEffect::SubAgentPlanning,
            ToolEffect::SubAgentControl,
            ToolEffect::SubAgentQuery,
            ToolEffect::SubAgentWait,
        ] {
            assert!(main.allows_effect(effect), "{effect:?}");
            assert!(!child.allows_effect(effect), "{effect:?}");
        }
        assert!(child.allows_effect(ToolEffect::SubAgentReport));
        assert!(!main.allows_effect(ToolEffect::SubAgentReport));
        for effect in [
            ToolEffect::OwnerQuestion,
            ToolEffect::Mutating,
            ToolEffect::ExternalWrite,
        ] {
            assert!(child.allows_effect(effect), "{effect:?}");
        }
        assert!(!child.can_create_subagents());
        assert!(main.can_create_subagents());
    }

    #[test]
    fn task_text_is_bounded() {
        assert!(validate_task("Check disks", "", &[]).is_ok());
        assert!(validate_task(" ", "", &[]).is_err());
        assert!(validate_task("Check\ndisks", "", &[]).is_err());
        assert!(
            validate_task(
                "Check",
                &"x".repeat(super::super::MAX_TASK_DETAILS_CHARS + 1),
                &[]
            )
            .is_err()
        );
        assert!(validate_task("Check", "", &[" ".into()]).is_err());
        assert!(
            validate_task(
                "Check",
                "",
                &vec!["ok".to_string(); super::super::MAX_ACCEPTANCE_CRITERIA + 1]
            )
            .is_err()
        );
    }
}
