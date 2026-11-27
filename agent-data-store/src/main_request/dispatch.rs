//! The coordinator may give a work its own subagent. The work's original
//! request becomes the subagent's first task, verbatim; the work keeps its
//! objective and devices.

use super::*;
use desk_diagnose_core::subagent::{self, tools::AssignRequest};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FirstDispatch {}

impl FirstDispatch {
    pub(super) fn validate(&self) -> bool {
        true
    }

    /// The subagent's name and first task, when the coordinator dispatched
    /// this work.
    pub fn request_from(
        row: &request::Model,
        session: &PersistedAgentSession,
    ) -> Result<Option<(String, AssignRequest)>, AgentStoreError> {
        let Some(proposal) = row.first_dispatch_json.as_deref() else {
            return Ok(None);
        };
        if session.agent_role.workbench_id() != Some(row.conversation_id.as_str())
            || session.agent_role.workbench_request_id() != Some(row.request_id.as_str())
            || session.actor_id != row.actor_id
            || session.input_revision != 1
            || session.latest_input_seq != 1
            || row.input_revision.is_some()
        {
            return Err(AgentStoreError::Inaccessible);
        }
        let proposal: Self =
            serde_json::from_str(proposal).map_err(|_| AgentStoreError::Inaccessible)?;
        let input = FrozenRequestInput::decode(row)?;
        if !proposal.validate() {
            return Err(AgentStoreError::Inaccessible);
        }
        let details = input.ask.question;
        let title: String = details
            .trim()
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .filter(|c| !c.is_control())
            .take(subagent::MAX_TASK_TITLE_CHARS)
            .collect();
        let acceptance_criteria = vec![
            "Address the original request and report the outcome or what remains unresolved."
                .into(),
        ];
        subagent::role::validate_task(&title, &details, &acceptance_criteria)
            .map_err(AgentStoreError::Invalid)?;
        let name = title
            .chars()
            .take(subagent::MAX_SUBAGENT_NAME_CHARS)
            .collect();
        Ok(Some((
            name,
            AssignRequest {
                subagent_id: String::new(),
                title,
                details,
                acceptance_criteria,
            },
        )))
    }
}
