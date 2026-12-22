//! Inline observations and pre-send failures persist only a completion digest.
//! A terminal fact survives even if its result body was never delivered.
use super::*;

pub(in crate::capability_grant_store) fn close(
    session: &mut PersistedAgentSession,
    outbox: &agent_capability_dispatch_outbox::Model,
    work: &agent_action_item::Model,
    payload: &CapabilityDispatchPayload,
) -> Result<Option<String>, DbErr> {
    if work.result_schema_version != Some(1) {
        return Ok(None);
    }
    let Some(key) = decode_prepared_payload(work)?.proposal else {
        return Ok(None);
    };
    let completion: CapabilityDispatchCompletion =
        serde_json::from_str(work.result_json.as_deref().ok_or_else(invalid)?)
            .map_err(json_error)?;
    let text = match (completion.outcome, work.status.as_str()) {
        (CapabilityDispatchOutcome::Succeeded, CAPABILITY_WORK_SUCCEEDED)
            if payload.tool_name == "browser_take_snapshot"
                && outbox.computer_binding_json.is_none() =>
        {
            "The browser observation completed, but its contents are unavailable. Do not repeat automatically."
        }
        (CapabilityDispatchOutcome::Failed, CAPABILITY_WORK_FAILED) => {
            "The original action failed. Details are unavailable. Do not retry automatically."
        }
        _ => return Err(invalid()),
    };
    if outbox.state != DISPATCH_OUTBOX_COMPLETED
        || completion.dispatch_id != payload.dispatch_id
        || completion.call_id != payload.call_id
        || completion.generation != payload.generation
        || work.actor_id != session.actor_id
        || work.conversation_id != session.conversation_id
        || !key.admits_target(session, &work.target_device_id)
        || work.manual_resolved_at.is_some()
        || outbox.computer_acceptance_json.is_some()
        || outbox.computer_background_json.is_some()
        || session
            .execution_state
            .tasks()
            .into_iter()
            .any(|task| task.work_id == work.id)
    {
        return Err(invalid());
    }
    let id = key.call_id();
    if !session
        .unclosed_tool_call_ids()
        .iter()
        .any(|call| call == id)
    {
        if !session
            .conversation
            .iter()
            .any(|m| m.tool_call_id.as_deref() == Some(id))
        {
            return Err(invalid());
        }
        return Ok(Some(id.into()));
    }
    let parent = key
        .parent(session, &payload.tool_name)
        .map_err(|_| invalid())?;
    let mut message = ChatMessage::tool_result(
        format!("terminal-unavailable:{}", payload.dispatch_id),
        id,
        text,
    );
    message.turn_id = Some(work.turn_id.clone());
    let message=message.with_content(
        &desk_diagnose_core::model_content::ModelContent::constant(text),
        desk_diagnose_core::model_content::Labelling{
            issuing:Some(parent),call_id:id,
            source:desk_diagnose_core::model_message_labels::ServerResultSource::ScheduledUnboundAction,
            request_only:false,
        }).map_err(|_|invalid())?;
    session.conversation.push(message);
    Ok(Some(id.into()))
}
