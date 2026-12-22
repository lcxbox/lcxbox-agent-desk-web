//! Publish an exact, undispatched operation for owner approval. The call is
//! held like a main conversation call: once approved, the claim releases it
//! and the server runs it without the model repeating it.
use super::*;

// The approval transition uses the original turn inputs and its observation handle.
#[allow(clippy::too_many_arguments)]
pub(super) async fn pause<F: FnMut() -> String>(
    deps: &LoopDeps<'_>,
    held_session: &mut crate::session::PersistedAgentSession,
    call: &crate::chat::ToolCall,
    remaining: &[crate::chat::ToolCall],
    request: crate::dynamic_run::PermissionRequest,
    mint: &mut F,
    sink: &mut dyn TurnSink,
    observation: &crate::model_observability::tool::ToolObservation,
    prior_ui_writes: &[crate::session::PriorUiWriteState],
) -> Result<LoopOutcome, AgentError> {
    // Publish from a staged copy. Validation or persistence failure must not
    // leave an in-memory pending request for the outer error path to save.
    let mut staged = held_session.clone_boxed();
    let session = &mut *staged;
    let invalid = || AgentError {
        kind: AgentErrorKind::Internal,
        message: "invalid exact permission candidate".into(),
        retryable: false,
        safe_for_model: false,
        error_code: None,
    };
    request.validate().map_err(|_| invalid())?;
    let mut originals = session.conversation.iter().flat_map(|message| {
        message
            .tool_calls
            .iter()
            .filter(|original| original.id == call.id)
            .map(move |original| (message, original))
    });
    let (parent, original) = originals.next().ok_or_else(invalid)?;
    // `call` is resolved in this process from that stored call; the request's
    // canonical input below binds the exact approved arguments.
    if parent.role != ChatRole::Assistant
        || originals.next().is_some()
        || original.name != call.name
    {
        return Err(invalid());
    }
    let issuing_message_id = parent.message_id.clone();
    let parent = parent.data_envelope.clone();
    let canonical = crate::permission_tools::canonical_tool_permission_input_json(
        &call.name,
        serde_json::from_str(&call.arguments_json).map_err(|_| invalid())?,
    )
    .map_err(|_| invalid())?;
    if session.trigger_origin != crate::session::TriggerOrigin::ScheduledTask
        || request.state != crate::dynamic_run::PermissionRequestState::Pending
        || request.input_revision != session.input_revision
        || request.items.len() != 1
        || request.items[0].item_id != call.id
        || request.items[0].tool_name != call.name
        || request.items[0].suggested_max_uses != 1
        || request.items[0].canonical_input_json.as_deref() != Some(canonical.as_str())
        || !session.unclosed_tool_call_ids().contains(&call.id)
    {
        return Err(invalid());
    }
    // The step's later calls stay pending: an approval continues the step.
    let _ = mint;
    let mut marker = permission_proposal::step_marker(
        session,
        &call.id,
        &request.request_id,
        &issuing_message_id,
        remaining,
        prior_ui_writes,
    );
    marker.bind_action(session, &request, call)?;
    session.pause_for_permission(marker);
    let event_seq = session.last_event_seq.checked_add(1).ok_or_else(invalid)?;
    let event = crate::dynamic_run::PermissionRequestedEvent {
        approval_mode_revision: None,
        event: crate::dynamic_run::AgentRunEvent {
            schema_version: crate::dynamic_run::AGENT_RUN_EVENT_SCHEMA_VERSION,
            event_id: stable_lineage_id(
                "permission-event",
                &format!(
                    "{}:{event_seq}:{}",
                    session.conversation_id, request.request_id
                ),
            ),
            run_id: session.conversation_id.clone(),
            event_seq,
            input_revision: session.input_revision,
            kind: crate::dynamic_run::AgentRunEventKind::PermissionRequested,
            correlation_id: Some(request.request_id.clone()),
            source_envelope_ids: parent
                .map(|label| vec![label.envelope_id])
                .unwrap_or_default(),
            result_envelope_ids: Vec::new(),
            created_at: request.created_at.clone(),
        },
        request: request.clone(),
    };
    event.validate().map_err(|_| invalid())?;
    session
        .add_permission_request(request.clone())
        .map_err(|_| invalid())?;
    session.last_event_seq = event_seq;
    deps.session_seam
        .save_permission_request(session, &event)
        .await?;
    if let Some(alias) = crate::model_observability::ObservationAlias::permission_request(
        &session.conversation_id,
        &request.request_id,
    ) {
        observation.bind(alias);
    }
    observation.permission(crate::model_observability::PermissionOutcome::Waiting);
    if let Some((wait_alias, wait)) = crate::model_observability::permission::classify_ui_wait_call(
        session,
        &call.id,
        prior_ui_writes,
        true,
        crate::model_observability::UiWaitOutcomeKind::Pending,
    ) {
        if observation.is_active() {
            observation.record_ui_wait(wait, crate::model_observability::ObservationPhase::Stage);
        } else {
            let now_ms = crate::model_observability::tool::now_ms();
            crate::model_observability::permission::link_permission_request(
                session,
                &call.id,
                &request.request_id,
                now_ms,
                |event| deps.model.submit_deferred_observation(session, event),
            );
            crate::model_observability::permission::submit_ui_wait_patch(
                wait_alias,
                wait,
                now_ms,
                |event| deps.model.submit_deferred_observation(session, event),
            );
        }
    }
    finish_tool(session, &call.id, true, sink);
    sink.on_permission_requested(&request.request_id, 1);
    std::mem::swap(held_session, &mut staged);
    Ok(LoopOutcome::PermissionRequested {
        request_id: request.request_id,
    })
}
