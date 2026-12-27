//! Resolve reads admitted to the live coordination lease.

use super::pending_reads::{PendingRead, READ_PENDING};
use super::*;
use desk_agent_protocol::AgentError;
use desk_diagnose_core::{
    chat::{ToolCall, TurnDisposition, classify_model_turn},
    request_devices::RequestDevice,
    seam::{ModelSeam, NullTurnSink},
    subagent,
};
use std::collections::BTreeSet;

#[derive(Default)]
struct ReadChecks {
    skill_loaded: bool,
    pending: Vec<PendingRead>,
    issues: Vec<IssueReadScope>,
}

impl Batch {
    /// One optional read round and a final tool-free decision. Both calls use
    /// the same host model seam, audit and cancellation scope.
    pub async fn route(
        &self,
        model: &impl ModelSeam,
        db: &impl ConnectionTrait,
        mut request: ModelRequest,
        check: impl AsyncFn() -> Result<(), AgentError>,
        read_ports: RequestReadPorts<
            '_,
            impl AsyncFn(
                &request::Model,
                &FrozenRequestInput,
            ) -> Result<Option<Vec<RequestDevice>>, AgentStoreError>,
            impl ExternalIssueReader,
        >,
    ) -> Result<ModelTurn, AgentError> {
        let RequestReadPorts {
            devices: read_devices,
            issues: issue_reader,
        } = read_ports;
        check().await?;
        if let Some(tool) = self.issue_tool(db, issue_reader).await? {
            request.tools.push(tool);
        }
        if request.tools.is_empty() {
            return model.call(request, &mut NullTurnSink).await;
        }
        let turn = model.call(request.clone(), &mut NullTurnSink).await?;
        if !matches!(classify_model_turn(&turn), Ok(TurnDisposition::InvokeTools)) {
            return Ok(turn);
        }
        let mut seen = BTreeSet::new();
        if turn.tool_calls.len() > MAX_ITEMS as usize
            || !turn
                .tool_calls
                .iter()
                .all(|call| subagent::valid_id(&call.id) && seen.insert(&call.id))
        {
            return Err(
                AgentStoreError::Invalid("Invalid coordination tool calls").into_agent_error()
            );
        }
        check().await?;
        let reads = self
            .append_read_results(
                db,
                &mut request,
                turn,
                RequestReadPorts {
                    devices: &read_devices,
                    issues: issue_reader,
                },
            )
            .await
            .map_err(|error| error.into_agent_error())?;
        for source in &reads.issues {
            if !self
                .issue_source_current(db, source)
                .await
                .map_err(|error| error.into_agent_error())?
                || !issue_reader.permitted(&source.access).await?
            {
                return Err(inaccessible());
            }
        }
        let fetched_issues = !reads.issues.is_empty();
        let fetched_pending = !reads.pending.is_empty();
        for original in reads.pending {
            let current = self
                .read_pending(db, &original.request_id, &read_devices)
                .await
                .map_err(|error| error.into_agent_error())?;
            if !current
                .as_ref()
                .is_some_and(|current| current.same_source(&original))
            {
                return Err(inaccessible());
            }
        }
        if reads.skill_loaded || fetched_pending || fetched_issues {
            check().await?;
        }
        model.call(request, &mut NullTurnSink).await
    }

    async fn append_read_results(
        &self,
        db: &impl ConnectionTrait,
        request: &mut ModelRequest,
        turn: ModelTurn,
        read_ports: RequestReadPorts<
            '_,
            impl AsyncFn(
                &request::Model,
                &FrozenRequestInput,
            ) -> Result<Option<Vec<RequestDevice>>, AgentStoreError>,
            impl ExternalIssueReader,
        >,
    ) -> Result<ReadChecks, AgentStoreError> {
        let RequestReadPorts {
            devices: read_devices,
            issues: issue_reader,
        } = read_ports;
        let label = turn
            .provider_meta
            .data_envelope
            .ok_or(AgentStoreError::Inaccessible)?;
        let replay = turn
            .provider_meta
            .replay
            .ok_or(AgentStoreError::Inaccessible)?;
        let mut agent = ChatMessage::agent_tool_calls_with_replay(
            format!("{}-read-calls", self.id),
            turn.text,
            turn.tool_calls.iter().map(ToolCall::to_ref).collect(),
            replay,
        );
        agent.set_label(Some(label.clone()));
        desk_diagnose_core::model_egress::model_output_message_envelope(&agent)
            .map_err(|_| AgentStoreError::Inaccessible)?;
        request.messages.push(agent);

        let mut remaining = MAX_INPUT_BYTES;
        let mut reads = ReadChecks::default();
        let mut skills = desk_diagnose_core::skills::SkillState::default();
        let catalog = desk_diagnose_core::skills::SkillCatalog {
            disabled_bundled: self.disabled_bundled_skills.clone(),
            ..Default::default()
        };
        let mut skill_bytes = 0;
        for (index, call) in turn.tool_calls.iter().enumerate() {
            let mut labels = vec![label.clone()];
            let body = if self.workbench && call.name == desk_agent_protocol::tool_names::SKILL_LOAD
            {
                let mut next = skills.clone();
                match next.apply(0, call, &catalog) {
                    // This catalogue lists bundled skills only, so no receipt
                    // carries a stored skill root.
                    Ok((receipt, _)) => {
                        let projected = next
                            .project(0, None, &self.destination, &catalog)
                            .map_err(|_| AgentStoreError::Inaccessible)?;
                        let bytes = projected
                            .iter()
                            .skip(1)
                            .map(|message| message.text.len())
                            .sum::<usize>();
                        if bytes.saturating_sub(skill_bytes) <= remaining {
                            remaining -= bytes.saturating_sub(skill_bytes);
                            skill_bytes = bytes;
                            skills = next;
                            reads.skill_loaded = true;
                            receipt
                        } else {
                            r#"{"status":"exceeds_batch_context"}"#.into()
                        }
                    }
                    Err(_) => r#"{"status":"unavailable"}"#.into(),
                }
            } else if call.name == READ_PENDING {
                match self
                    .pending_call(db, call, &read_devices)
                    .await?
                    .map(|mut result| {
                        result.body = self.protect(&result.request_id, result.body);
                        result
                    }) {
                    Some(result) if result.body.len() <= remaining => {
                        remaining -= result.body.len();
                        labels.push(result.label.clone());
                        let body = result.body.clone();
                        reads.pending.push(result);
                        body
                    }
                    Some(_) => r#"{"status":"exceeds_batch_context"}"#.into(),
                    None => r#"{"status":"unavailable"}"#.into(),
                }
            } else if call.name == desk_agent_protocol::tool_names::ISSUE_READ {
                match self
                    .issue_call(db, issue_reader, call)
                    .await
                    .map_err(|_| AgentStoreError::Inaccessible)?
                    .map(|mut result| {
                        result.content = self.protect(&result.source.request_id, result.content);
                        result
                    }) {
                    Some(result) if result.content.len() <= remaining => {
                        remaining -= result.content.len();
                        labels.push(result.label);
                        reads.issues.push(result.source);
                        result.content
                    }
                    Some(_) => r#"{"status":"exceeds_batch_context"}"#.into(),
                    None => r#"{"status":"unavailable"}"#.into(),
                }
            } else {
                r#"{"status":"unavailable"}"#.into()
            };
            let id = format!("{}-read-{index}", self.id);
            let mut message = ChatMessage::tool_result(&id, &call.id, &body);
            let tool = match call.name.as_str() {
                desk_agent_protocol::tool_names::SKILL_LOAD => {
                    desk_agent_protocol::tool_names::SKILL_LOAD
                }
                READ_PENDING => READ_PENDING,
                desk_agent_protocol::tool_names::ISSUE_READ => {
                    desk_agent_protocol::tool_names::ISSUE_READ
                }
                _ => "coordination_read",
            };
            message.set_label(Some(
                subagent::projection::envelope(&id, &body, tool, &labels)
                    .map_err(|_| AgentStoreError::Inaccessible)?,
            ));
            request.messages.push(message);
        }
        request.messages.extend(
            skills
                .project(0, None, &self.destination, &catalog)
                .map_err(|_| AgentStoreError::Inaccessible)?
                .into_iter()
                .skip(1),
        );
        request.tools.clear();
        Ok(reads)
    }
}

fn inaccessible() -> AgentError {
    AgentStoreError::Inaccessible.into_agent_error()
}
