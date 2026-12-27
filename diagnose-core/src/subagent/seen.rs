//! Ephemeral acknowledgements of complete task rows in one provider attempt.
//! Only an accepted reply's first save may consume the matching mailbox entries.

use super::{AgentRole, SubAgentTaskState, model_ids};
use crate::tool_names::{SUBAGENT_LIST, SUBAGENT_WAIT};
use crate::{
    chat::{ChatMessage, ChatRole, ModelTurn},
    seam::ModelRequest,
    session::PersistedAgentSession,
};
use desk_agent_protocol::ai_agent::subagent::AiAgentSubAgentTaskPage;
use serde_json::Value;

const MAX_SEEN: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeenTask {
    pub subagent_id: String,
    pub task_id: String,
    pub revision: u64,
    pub state: SubAgentTaskState,
    caller_id: String,
    result_id: String,
}

fn is_list_tasks_call(name: &str, arguments_json: &str) -> bool {
    name == SUBAGENT_LIST
        && serde_json::from_str::<Value>(arguments_json)
            .ok()
            .and_then(|value| {
                value
                    .get("target")
                    .and_then(Value::as_str)
                    .map(|t| t == "tasks")
            })
            == Some(true)
}

fn list_result(message: &ChatMessage) -> bool {
    message.role == ChatRole::Tool
        && message.tool_ok == Some(true)
        && model_ids::is_receipt(message)
        && message.data_envelope.as_ref().is_some_and(|label| {
            label.provenance.source_tool_name == SUBAGENT_LIST
                && label.content.size_bytes() == message.text.len() as u64
        })
}

/// Hosts supply the final protocol's ordered tool results, after redaction.
/// Compare each item against the full allowed projection, preserving the
/// original caller and result identity even when a provider reuses a call id.
pub fn sent_tasks<'a>(
    request: &ModelRequest,
    wire_results: impl Iterator<Item = (&'a str, &'a str)>,
) -> Vec<SeenTask> {
    let Some(references) = request.ui_references.as_ref() else {
        return Vec::new();
    };
    if request.use_case != crate::model_profile::ModelUseCase::Agent
        || !request.messages.iter().any(list_result)
    {
        return Vec::new();
    }
    // Earlier turns often contain many pages. Do not spend the bounded
    // candidate set on those pages when the caller belongs to a later turn.
    let turn = request
        .messages
        .iter()
        .rev()
        .find_map(|message| message.turn_id.as_deref());
    let mut results = wire_results;
    let mut caller = None;
    let mut seen = Vec::new();
    for message in &request.messages {
        if message.role == ChatRole::Assistant {
            caller = Some(message);
        }
        if message.role != ChatRole::Tool {
            continue;
        }
        let Some((call_id, text)) = results.next() else {
            return Vec::new();
        };
        if message.tool_call_id.as_deref() != Some(call_id) {
            return Vec::new();
        }
        let Some(caller) = caller.filter(|caller| {
            list_result(message)
                && caller.turn_id.as_deref() == turn
                && caller.tool_calls.iter().any(|call| {
                    call.id == call_id && is_list_tasks_call(&call.name, &call.arguments_json)
                })
        }) else {
            continue;
        };
        let Ok(page) = serde_json::from_str::<AiAgentSubAgentTaskPage>(&message.text) else {
            continue;
        };
        let mut expected = message.clone();
        references.project_message(&mut expected);
        let (Ok(expected), Ok(sent)) = (
            serde_json::from_str::<Value>(&expected.text),
            serde_json::from_str::<Value>(text),
        ) else {
            continue;
        };
        for (index, item) in page.items.into_iter().enumerate() {
            if matches!(
                item.state,
                SubAgentTaskState::InProgress | SubAgentTaskState::Done | SubAgentTaskState::Unable
            ) && expected["items"][index].is_object()
                && expected["items"][index] == sent["items"][index]
            {
                seen.push(SeenTask {
                    caller_id: caller.message_id.clone(),
                    result_id: message.message_id.clone(),
                    subagent_id: item.subagent_id,
                    task_id: item.task_id,
                    revision: item.revision,
                    state: item.state,
                });
                if seen.len() == MAX_SEEN {
                    return seen;
                }
            }
        }
    }
    seen
}

/// Keep only direct list results of this turn. Tool messages themselves may
/// have no turn id. No state from a previous attempt survives this call.
pub(crate) fn accepted_tasks(session: &PersistedAgentSession, turn: &ModelTurn) -> Vec<SeenTask> {
    if turn.provider_meta.seen_tasks.is_empty()
        || session.agent_role != AgentRole::Main
        || !session.owner_request_turn()
        || session.current_turn_id.is_none()
        || session.delegation_group_id.is_none()
        || session.subagent_wait.is_some()
        || turn
            .tool_calls
            .iter()
            .any(|call| call.name == SUBAGENT_WAIT)
    {
        return Vec::new();
    }
    turn.provider_meta
        .seen_tasks
        .iter()
        .filter(|item| {
            let Some(caller) = session.conversation.iter().position(|m| {
                m.message_id == item.caller_id
                    && m.role == ChatRole::Assistant
                    && m.turn_id == session.current_turn_id
            }) else {
                return false;
            };
            session.conversation[caller + 1..]
                .iter()
                .take_while(|m| m.role != ChatRole::Assistant)
                .any(|result| {
                    result.message_id == item.result_id
                        && list_result(result)
                        && session.conversation[caller].tool_calls.iter().any(|call| {
                            is_list_tasks_call(&call.name, &call.arguments_json)
                                && Some(&call.id) == result.tool_call_id.as_ref()
                        })
                })
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests;
