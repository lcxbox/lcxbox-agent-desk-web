//! Frozen server observations for model controls; never model-authored versions.
use crate::{
    chat::{ChatMessage, ChatRole, ToolCall},
    model_egress::ModelInputLineage,
    session::PersistedAgentSession,
};
use desk_agent_protocol::AgentError;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ui_references::UiReferenceState;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlObservation {
    pub id: String,
    pub input_revision: u64,
    pub control_revision: u64,
    pub schedule_revision: i64,
    pub envelope_id: String,
    pub provider: String,
    pub tool: String,
    pub priority: u8,
    pub message_id: String,
    pub terminal: bool,
    kind: ObservationKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ObservationKind {
    Task,
    Schedule,
    Report,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenModelControls {
    pub conversation_id: String,
    pub actor_id: String,
    pub device_id: String,
    pub input_revision: u64,
    pub control_revision: u64,
    pub lease_token: u64,
    pub turn_id: Option<String>,
    pub observations: Vec<ControlObservation>,
}

fn unavailable() -> AgentError {
    crate::subagent::invalid(
        "The control has no unambiguous current observation in this model request. Query the task again before controlling it; no action was applied.",
    )
}

impl FrozenModelControls {
    pub fn capture(session: &PersistedAgentSession, messages: &[ChatMessage]) -> Self {
        let mut result = Self {
            conversation_id: session.conversation_id.clone(),
            actor_id: session.actor_id.clone(),
            device_id: session.device_id.clone(),
            input_revision: session.input_revision,
            control_revision: session.control_revision,
            lease_token: session.lease_token,
            turn_id: session.current_turn_id.clone(),
            observations: vec![],
        };
        for message in messages {
            let Some(label) = &message.data_envelope else {
                continue;
            };
            if label.provenance.source_provider_id != crate::dynamic_run::RUN_CONTROL_PROVIDER_ID
                || label.validate().is_err()
                || crate::model_egress::message_content_bytes(message)
                    .ok()
                    .is_none_or(|bytes| label.content.size_bytes() != bytes.len() as u64)
            {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(&message.text) else {
                continue;
            };
            let source = label.provenance.source_tool_name.as_str();
            let (tasks, priority, schedule) = match source {
                source
                    if source
                        == crate::model_message_labels::ServerResultSource::ScheduleQuery
                            .as_str()
                        && message.role == ChatRole::Tool =>
                {
                    (
                        value["tasks"]
                            .as_array()
                            .map(|items| items.iter().collect::<Vec<&Value>>())
                            .unwrap_or_default(),
                        1,
                        true,
                    )
                }
                _ => continue,
            };
            for task in tasks {
                let Some(id) = task[if schedule { "schedule_id" } else { "task_id" }].as_str()
                else {
                    continue;
                };
                let (input, control, revision) = if schedule {
                    let Some(revision) = task["revision"].as_i64().filter(|n| *n > 0) else {
                        continue;
                    };
                    (0, 0, revision)
                } else {
                    let (Some(input), Some(control)) = (
                        task["input_revision"].as_u64().filter(|n| *n > 0),
                        task["control_revision"].as_u64().filter(|n| *n > 0),
                    ) else {
                        continue;
                    };
                    (input, control, 0)
                };
                result.observations.push(ControlObservation {
                    id: id.into(),
                    input_revision: input,
                    control_revision: control,
                    schedule_revision: revision,
                    envelope_id: label.envelope_id.clone(),
                    provider: label.provenance.source_provider_id.clone(),
                    tool: source.into(),
                    priority,
                    message_id: message.message_id.clone(),
                    terminal: matches!(
                        task["state"].as_str(),
                        Some("completed" | "failed" | "cancelled" | "deleted" | "expired")
                    ),
                    kind: if schedule {
                        ObservationKind::Schedule
                    } else {
                        ObservationKind::Task
                    },
                });
            }
        }
        result
    }

    pub fn retain_exported(
        &mut self,
        output: Option<&desk_agent_protocol::data_lineage::DataEnvelope>,
        authorization_id: Option<&str>,
    ) {
        self.observations.retain(|observation| {
            output.is_some_and(|output| {
                let direct = output
                    .provenance
                    .source_envelope_ids
                    .contains(&observation.envelope_id);
                let exported = authorization_id.is_some_and(|id| {
                    output.provenance.source_envelope_ids.contains(
                        &crate::model_egress::model_export_envelope_id(
                            id,
                            &observation.envelope_id,
                            &observation.message_id,
                        ),
                    )
                });
                direct || exported
            })
        });
    }

    /// `references` is the alias table of the session that issued `calls`.
    pub fn retain_called_targets(&mut self, references: &UiReferenceState, calls: &[ToolCall]) {
        let targets = calls
            .iter()
            .filter(|call| is_control(&call.name))
            .flat_map(|call| control_targets(references, call))
            .collect::<Vec<_>>();
        self.observations.retain(|observation| {
            targets
                .iter()
                .any(|(id, kind)| id == &observation.id && *kind == observation.kind)
        });
    }

    fn selected(&self, id: &str, kind: ObservationKind) -> Result<&ControlObservation, AgentError> {
        let matching = self
            .observations
            .iter()
            .filter(|o| o.id == id && o.kind == kind)
            .collect::<Vec<_>>();
        let priority = matching
            .iter()
            .map(|o| o.priority)
            .max()
            .ok_or_else(unavailable)?;
        let mut selected = matching.into_iter().filter(|o| o.priority == priority);
        let first = selected.next().ok_or_else(unavailable)?;
        if selected.any(|o| {
            (o.input_revision, o.control_revision, o.schedule_revision)
                != (
                    first.input_revision,
                    first.control_revision,
                    first.schedule_revision,
                )
        }) {
            return Err(unavailable());
        }
        Ok(first)
    }

    /// `references` is the alias table of the session that issued `call`.
    pub fn validate_audit(
        &self,
        references: &UiReferenceState,
        call: &ToolCall,
        inputs: &[ModelInputLineage],
    ) -> Result<(), AgentError> {
        let targets = control_targets(references, call);
        if targets.is_empty() {
            return Err(unavailable());
        }
        for (id, kind) in targets {
            let selected = self.selected(&id, kind)?;
            // An immediate export edge is acceptable. An ancestor of a summary is not.
            if !inputs.iter().any(|input| {
                input.source_provider_id == selected.provider
                    && input.source_tool_name == selected.tool
                    && (input.envelope_id == selected.envelope_id
                        || input.source_envelope_ids == [selected.envelope_id.clone()])
            }) {
                return Err(unavailable());
            }
        }
        Ok(())
    }
}

/// Targets named by a recorded control call. Model calls are stored as sent, so
/// selector aliases are expanded to the native ids that observations record.
fn control_targets(
    references: &UiReferenceState,
    call: &ToolCall,
) -> Vec<(String, ObservationKind)> {
    let Ok(mut value) = serde_json::from_str::<Value>(&call.arguments_json) else {
        return Vec::new();
    };
    if references.expand_selector_ids(&mut value).is_err()
        || references.expand_record_ids(&mut value).is_err()
    {
        return Vec::new();
    }
    let (key, kind) = if call.name == crate::schedule::management_tools::CANCEL {
        ("schedule_id", ObservationKind::Schedule)
    } else {
        ("request_id", ObservationKind::Task)
    };
    value[key]
        .as_str()
        .map(|id| (id.to_owned(), kind))
        .into_iter()
        .collect()
}

pub fn is_control(name: &str) -> bool {
    name == crate::schedule::management_tools::CANCEL
}

pub fn caller<'a>(
    session: &'a PersistedAgentSession,
    call: &ToolCall,
) -> Result<&'a ChatMessage, AgentError> {
    let mut matching = session.conversation.iter().filter(|message| {
        message.role == ChatRole::Assistant
            && message.turn_id == session.current_turn_id
            && message.tool_calls.iter().any(|raw| {
                raw.id == call.id
                    && raw.name == call.name
                    && crate::subagent::tools::same_arguments(
                        &session.ui_references,
                        &call.name,
                        &raw.arguments_json,
                        &call.arguments_json,
                    )
            })
    });
    let first = matching.next().ok_or_else(unavailable)?;
    if matching.next().is_some() {
        return Err(unavailable());
    }
    Ok(first)
}

pub fn current_binding<'a>(
    session: &PersistedAgentSession,
    caller: &'a ChatMessage,
) -> Result<&'a FrozenModelControls, AgentError> {
    let binding = caller.model_controls.as_ref().ok_or_else(unavailable)?;
    if binding.conversation_id != session.conversation_id
        || binding.actor_id != session.actor_id
        || binding.device_id != session.device_id
        || binding.input_revision != session.input_revision
        || binding.control_revision != session.control_revision
        || binding.lease_token != session.lease_token
        || binding.turn_id != session.current_turn_id
    {
        return Err(unavailable());
    }
    Ok(binding)
}

pub fn observation<'a>(
    session: &'a PersistedAgentSession,
    call: &ToolCall,
    id: &str,
    schedule: bool,
) -> Result<&'a ControlObservation, AgentError> {
    let binding = current_binding(session, caller(session, call)?)?;
    let kind = if schedule {
        ObservationKind::Schedule
    } else {
        ObservationKind::Task
    };
    let selected = binding.selected(id, kind)?;
    if selected.terminal {
        return Err(crate::subagent::invalid(
            "This observed task is terminal and cannot be controlled. Read its result or create a new task for subsequent work; do not retry this control.",
        ));
    }
    Ok(selected)
}

/// Hide only the declared control metadata, leaving business task data intact.
pub(crate) fn project_message(message: &mut ChatMessage) {
    let Some(label) = &message.data_envelope else {
        return;
    };
    if label.provenance.source_provider_id != crate::dynamic_run::RUN_CONTROL_PROVIDER_ID {
        return;
    }
    let Ok(mut value) = serde_json::from_str::<Value>(&message.text) else {
        return;
    };
    match label.provenance.source_tool_name.as_str() {
        name if name == crate::model_message_labels::ServerResultSource::ScheduleQuery.as_str() => {
            if let Some(items) = value["tasks"].as_array_mut() {
                for item in items {
                    if let Some(object) = item.as_object_mut() {
                        object.remove("revision");
                    }
                }
            }
        }
        _ => return,
    }
    message.replace_identifiers(value.to_string());
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::{AgentScope, ExecutionMode};

    fn session() -> PersistedAgentSession {
        let scope = AgentScope {
            granted: vec![],
            mode: ExecutionMode::SuggestOnly,
            expires_at: None,
            policy_name: None,
        };
        let mut session = PersistedAgentSession::new(
            "chat",
            "owner",
            "device",
            1,
            scope.clone(),
            "2026-10-13T00:00:00Z",
        );
        session.surface = crate::session::AgentSessionSurface::AiAgent;
        session.input_revision = 1;
        session
            .begin_turn("turn", None, None, 1, scope, "2026-10-13T00:00:00Z")
            .unwrap();
        session
    }

    fn schedule_list(message_id: &str, schedule_id: &str, revision: i64) -> ChatMessage {
        let owner = crate::model_message_labels::model_bound_user_message(
            "owner".into(),
            "Cancel my disk check".into(),
            desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                connection_id: "gateway".into(),
                connection_revision: 1,
                model_id: "model".into(),
                profile_revision: 1,
            },
        )
        .unwrap();
        let text = serde_json::json!({"tasks":[{"schedule_id":schedule_id,"revision":revision,"state":"active"}]}).to_string();
        let mut message = ChatMessage::tool_result(message_id, "list", &text);
        message.set_label(Some(
            crate::subagent::projection::envelope(
                message_id,
                &text,
                crate::model_message_labels::ServerResultSource::ScheduleQuery.as_str(),
                &[owner.data_envelope.unwrap()],
            )
            .unwrap(),
        ));
        message
    }

    fn cancel(schedule_id: &str) -> ToolCall {
        ToolCall {
            id: "cancel".into(),
            name: crate::schedule::management_tools::CANCEL.into(),
            arguments_json: serde_json::json!({"schedule_id":schedule_id}).to_string(),
        }
    }

    fn commit(session: &mut PersistedAgentSession, input: &[ChatMessage], call: &ToolCall) {
        let mut caller =
            ChatMessage::agent_tool_calls("reply", "", vec![call.to_ref()]).with_turn_id("turn");
        caller.model_controls = Some(Box::new(FrozenModelControls::capture(session, input)));
        session.conversation.push(caller);
    }

    #[test]
    fn a_cancellation_uses_the_schedule_revision_its_request_observed() {
        let id = crate::native_ids::stable(crate::native_ids::Kind::Schedule, &"disk-check");
        let call = cancel(&id);
        assert!(is_control(&call.name));
        let mut observed = session();
        commit(&mut observed, &[schedule_list("list-1", &id, 3)], &call);
        assert_eq!(
            observation(&observed, &call, &id, true)
                .unwrap()
                .schedule_revision,
            3
        );
        // Another schedule was not observed by this request.
        let other = crate::native_ids::stable(crate::native_ids::Kind::Schedule, &"other");
        assert!(observation(&observed, &cancel(&other), &other, true).is_err());
        // Without a listing in the request there is nothing to control.
        let mut blind = session();
        commit(&mut blind, &[], &call);
        assert!(observation(&blind, &call, &id, true).is_err());
        // Conflicting observations of the same schedule are ambiguous.
        let mut conflicting = session();
        commit(
            &mut conflicting,
            &[
                schedule_list("list-1", &id, 3),
                schedule_list("list-2", &id, 4),
            ],
            &call,
        );
        assert!(observation(&conflicting, &call, &id, true).is_err());
        // A later turn cannot reuse the earlier request's binding.
        observed.current_turn_id = Some("next".into());
        assert!(observation(&observed, &call, &id, true).is_err());
    }

    #[test]
    fn only_the_revision_is_hidden_from_the_model() {
        let mut message = schedule_list("list", "schedule", 3);
        project_message(&mut message);
        let value: serde_json::Value = serde_json::from_str(&message.text).unwrap();
        assert!(value["tasks"][0].get("revision").is_none());
        assert_eq!(value["tasks"][0]["state"], "active");
    }
}
