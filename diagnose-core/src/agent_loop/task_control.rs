//! `read_task_output` and `stop_task`: act on one of the session's own command
//! tasks through the runtime, which resolves the task from its durable records
//! of this conversation and refuses another conversation's task.
use super::*;

/// Record a model-safe argument or runtime error as the call's result.
fn append_task_error(
    deps: &LoopDeps<'_>,
    session: &mut crate::session::PersistedAgentSession,
    call: &crate::chat::ToolCall,
    message_id: String,
    error: &AgentError,
    source: ServerResultSource,
) -> Result<(), AgentError> {
    let content = match source {
        // Parsing reads only the call, so the error registers under it.
        ServerResultSource::ToolCallError => call_text(
            call,
            issuing_label(session, call).as_ref(),
            format!("{} error: {}", call.name, error.message),
        ),
        _ => crate::model_content::ModelContent::builder()
            .text(if call.name == crate::tool_names::COMMAND_STOP {
                "command_stop error: "
            } else {
                "command_read_output error: "
            })
            .unverified(&crate::model_content::Unverified::new(
                error.message.clone(),
            ))
            .build(),
    };
    append_mutating_result(deps, session, call, message_id, &content, source)
}

fn passed(observation: &crate::model_observability::tool::ToolObservation) {
    for stage in [
        crate::model_observability::Stage::Reference,
        crate::model_observability::Stage::Preflight,
    ] {
        observation.stage(stage, crate::model_observability::StageOutcome::Passed);
    }
}

/// A runtime label must describe exactly the returned bytes.
fn checked_envelope(
    deps: &LoopDeps<'_>,
    call: &crate::chat::ToolCall,
    output: &crate::seam::ToolRunOutput,
    envelope: Option<DataEnvelope>,
) -> Result<Option<DataEnvelope>, AgentError> {
    if output.image_data_url.is_some() || output.document_preview.is_some() {
        return Err(invalid_original_result());
    }
    match envelope {
        Some(envelope) => {
            envelope.validate().map_err(|_| invalid_original_result())?;
            if envelope.content.size_bytes() != output.content.len() as u64 {
                return Err(invalid_original_result());
            }
            Ok(Some(envelope))
        }
        None => deps.tools.read_data_envelope(call, output),
    }
}

/// A complete read occupies the original command event's unique delivery position.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_read<F: FnMut() -> String>(
    deps: &LoopDeps<'_>,
    session: &mut crate::session::PersistedAgentSession,
    call: &crate::chat::ToolCall,
    remaining_calls: &[crate::chat::ToolCall],
    mint: &mut F,
    sink: &mut dyn TurnSink,
    observation: &crate::model_observability::tool::ToolObservation,
) -> Result<Option<LoopOutcome>, AgentError> {
    let request = match crate::wait_tools::parse_read_task_output(call) {
        Ok(request) => request,
        Err(error) => {
            observation.input_error(&error);
            append_task_error(
                deps,
                session,
                call,
                mint(),
                &error,
                ServerResultSource::ToolCallError,
            )?;
            deps.session_seam.save(session).await?;
            return Ok(None);
        }
    };
    passed(observation);
    sink.on_tool_started(&call.name, &call.id, &call.arguments_json);
    match deps
        .tools
        .command_read_output(session, &request.task_id, request.max_bytes)
        .await
    {
        Ok(crate::seam::TaskOutputRead {
            output,
            data_envelope,
            completion,
        }) => {
            if let Some(completion) = completion
                && let Some(active) = session.execution_state.task(&request.task_id)
            {
                if *active != completion.action
                    || completion.action.action_request_id != request.task_id
                {
                    return Err(invalid_original_result());
                }
                let crate::seam::CommandCompletion {
                    action,
                    original_call_id,
                    failed,
                    mut output,
                    event_id,
                    data_envelope,
                } = *completion;
                let label = checked_envelope(deps, call, &output, data_envelope)?;
                let status = crate::chat::device_result_status(
                    crate::command_confirmation::COMMAND_TOOL,
                    &output.content,
                    failed,
                );
                let authorization = output.authorization.take();
                append_reviewed_tool_result(
                    deps,
                    session,
                    event_id.clone(),
                    &call.id,
                    output,
                    label,
                )
                .await?;
                let message = session
                    .conversation
                    .last_mut()
                    .ok_or_else(invalid_original_result)?;
                if message.raw_result.as_ref().is_some_and(|r| !r.restorable) {
                    message.message_id = mint();
                    finish_tool(session, &call.id, false, sink);
                    deps.session_seam.save(session).await?;
                    return Ok(None);
                }
                if let Some(anchor) = session.action_anchor(&action, &original_call_id) {
                    let original = &mut session.conversation[anchor];
                    original.tool_status = Some(status);
                    original.authorization = authorization.or(original.authorization);
                }
                session.execution_state.remove(&action);
                finish_tool(session, &call.id, true, sink);
                deps.session_seam.save(session).await?;
                let _ = deps.tools.ack_delivery(&event_id).await;
                return Ok(None);
            }
            let data_envelope = checked_envelope(deps, call, &output, data_envelope)?;
            let failure =
                append_reviewed_tool_result(deps, session, mint(), &call.id, output, data_envelope)
                    .await?;
            if let Some(failure) = failure {
                return finish_tool_output_safety_failure(
                    deps,
                    session,
                    &call.id,
                    remaining_calls,
                    mint,
                    sink,
                    failure,
                )
                .await
                .map(Some);
            }
            finish_tool(session, &call.id, true, sink);
        }
        Err(error) if error.safe_for_model => {
            append_task_error(
                deps,
                session,
                call,
                mint(),
                &error,
                ServerResultSource::ExecutionStatus,
            )?;
            finish_tool(session, &call.id, false, sink);
        }
        Err(error) => {
            deps.session_seam.save(session).await?;
            return Err(error);
        }
    }
    deps.session_seam.save(session).await?;
    Ok(None)
}

/// Run a `stop_task` call. A task that settles within the runtime's stop wait
/// is settled here: its result becomes this call's result under its stable
/// delivery id, and that delivery is acknowledged only once the whole
/// tool-call group is saved (`deferred_acks`), so the stop does not also start
/// an automatic continuation.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_stop<F: FnMut() -> String>(
    deps: &LoopDeps<'_>,
    session: &mut crate::session::PersistedAgentSession,
    call: &crate::chat::ToolCall,
    remaining_calls: &[crate::chat::ToolCall],
    mint: &mut F,
    deferred_acks: &mut Vec<String>,
    sink: &mut dyn TurnSink,
    observation: &crate::model_observability::tool::ToolObservation,
) -> Result<Option<LoopOutcome>, AgentError> {
    let task_id = match crate::wait_tools::parse_stop_task(call) {
        Ok(task_id) => task_id,
        Err(error) => {
            observation.input_error(&error);
            append_task_error(
                deps,
                session,
                call,
                mint(),
                &error,
                ServerResultSource::ToolCallError,
            )?;
            deps.session_seam.save(session).await?;
            return Ok(None);
        }
    };
    passed(observation);
    sink.on_tool_started(&call.name, &call.id, &call.arguments_json);
    match deps.tools.command_stop(session, &task_id).await {
        Ok(StopTaskOutcome::Stopped {
            action,
            original_call_id,
            failed,
            output,
            event_id,
            data_envelope,
        }) => {
            let data_envelope = checked_envelope(deps, call, &output, data_envelope)?;
            if action.action_request_id != task_id
                || session
                    .execution_state
                    .task(&task_id)
                    .is_some_and(|active| active != &action)
            {
                return Err(invalid_original_result());
            }
            if let Some(anchor) = session.action_anchor(&action, &original_call_id) {
                let original = &mut session.conversation[anchor];
                original.tool_status = Some(crate::chat::device_result_status(
                    crate::command_confirmation::COMMAND_TOOL,
                    &output.content,
                    failed,
                ));
                original.authorization = output.authorization.or(original.authorization);
            }
            session.execution_state.remove(&action);
            let mut output = output;
            output.authorization = None;
            let failure = append_reviewed_tool_result(
                deps,
                session,
                event_id.clone(),
                &call.id,
                output,
                data_envelope,
            )
            .await?;
            deferred_acks.push(event_id);
            if let Some(failure) = failure {
                return finish_tool_output_safety_failure(
                    deps,
                    session,
                    &call.id,
                    remaining_calls,
                    mint,
                    sink,
                    failure,
                )
                .await
                .map(Some);
            }
            finish_tool(session, &call.id, true, sink);
        }
        Ok(StopTaskOutcome::StopRequested) => {
            append_mutating_result(
                deps,
                session,
                call,
                mint(),
                &crate::model_content::ModelContent::server_text(
                    crate::wait_tools::stop_requested_content(&task_id),
                ),
                ServerResultSource::ExecutionStatus,
            )?;
            finish_tool(session, &call.id, true, sink);
        }
        Err(error) if error.safe_for_model => {
            append_task_error(
                deps,
                session,
                call,
                mint(),
                &error,
                ServerResultSource::ExecutionStatus,
            )?;
            finish_tool(session, &call.id, false, sink);
        }
        Err(error) => {
            deps.session_seam.save(session).await?;
            return Err(error);
        }
    }
    deps.session_seam.save(session).await?;
    Ok(None)
}
