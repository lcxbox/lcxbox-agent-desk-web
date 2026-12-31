//! Durable input selection and subject checks for the single-instance backend.

#[cfg(test)]
mod tests;

use super::*;
use desk_agent_protocol::data_lineage::DestinationIdentity;
use desk_diagnose_core::{
    context_attachment::{ContextAttachment, MAX_CONTEXT_ATTACHMENTS},
    input_read_context::{validate_current_objects, validate_objects},
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy)]
pub struct InputSubject<'a> {
    pub run_id: &'a str,
    pub actor_id: &'a str,
    pub device_id: &'a str,
    pub client_conversation_id: Option<&'a str>,
}

impl<'a> From<&'a AppendUserFollowupParams> for InputSubject<'a> {
    fn from(params: &'a AppendUserFollowupParams) -> Self {
        Self {
            run_id: &params.run_id,
            actor_id: &params.actor_id,
            device_id: &params.device_id,
            client_conversation_id: params.client_conversation_id.as_deref(),
        }
    }
}

pub(super) fn decode_session(
    row: &agent_session::Model,
    subject: InputSubject<'_>,
) -> Result<Box<PersistedAgentSession>, AgentError> {
    let mut session = PersistedAgentSession::decode_boxed_json(&row.state_json)
        .map_err(|_| internal("invalid input session"))?;
    if row.conversation_id != subject.run_id
        || row.actor_id != subject.actor_id
        || row.device_id != subject.device_id
        || session.conversation_id != subject.run_id
        || session.actor_id != subject.actor_id
        || session.device_id != subject.device_id
        || session.client_conversation_id.as_deref() != subject.client_conversation_id
        || session.surface != AgentSessionSurface::AiAgent
        || row.version < 0
        || session.handled_input_seq > session.latest_input_seq
    {
        return Err(internal("input session subject mismatch"));
    }
    // Existing SQLite sessions use the row version as the CAS authority.
    session.version = row.version;
    Ok(session)
}

#[derive(Serialize, Deserialize)]
struct StoredInput {
    #[serde(flatten)]
    event: UserFollowupEvent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    read_context: Option<ReadContextSelection>,
}

pub(super) fn payload_version(selection: Option<&ReadContextSelection>) -> i32 {
    match selection {
        Some(selection) if !selection.terminal_outputs.is_empty() => 6,
        Some(selection) if !selection.live_targets.is_empty() => {
            desk_diagnose_core::input_read_context::live_read::INPUT_PAYLOAD_VERSION
        }
        Some(selection) if !selection.object_attachments.is_empty() => 3,
        Some(_) => 2,
        None => i32::from(AGENT_RUN_EVENT_SCHEMA_VERSION),
    }
}

pub(super) fn encode_event(
    event: &UserFollowupEvent,
    selection: Option<&ReadContextSelection>,
) -> Result<String, AgentError> {
    serde_json::to_string(&StoredInput {
        event: event.clone(),
        read_context: selection.cloned(),
    })
    .map_err(|_| internal("invalid input event"))
}

pub(super) fn decode_event(
    row: &agent_run_event::Model,
) -> Result<(UserFollowupEvent, Option<ReadContextSelection>), AgentError> {
    let stored: StoredInput =
        serde_json::from_str(&row.payload_json).map_err(|_| internal("invalid stored input"))?;
    let followup = &stored.event;
    let event = &followup.event;
    followup
        .validate()
        .map_err(|_| internal("invalid input event contract"))?;
    if row.payload_schema_version != payload_version(stored.read_context.as_ref())
        || row.kind != AgentRunEventKind::UserFollowup.as_str()
        || row.kind != event.kind.as_str()
        || row.event_id != event.event_id
        || row.run_id != event.run_id
        || row.event_seq <= 0
        || row.event_seq as u64 != event.event_seq
        || row.input_revision <= 0
        || row.input_revision as u64 != event.input_revision
        || row.input_seq != i64::try_from(followup.input_seq).ok()
        || followup.input_seq == 0
        || row.actor_id.as_deref() != Some(followup.actor_id.as_str())
        || row.correlation_id.as_deref() != Some(followup.message_id.as_str())
        || row.correlation_id != event.correlation_id
        || serde_json::from_str::<Vec<String>>(&row.source_envelope_ids_json)
            .map_err(|_| internal("invalid input sources"))?
            != event.source_envelope_ids
        || serde_json::from_str::<Vec<String>>(&row.result_envelope_ids_json)
            .map_err(|_| internal("invalid input results"))?
            != event.result_envelope_ids
        || parse_time(&event.created_at)? != row.created_at
    {
        return Err(internal("input event columns or schema mismatch"));
    }
    if let Some(selection) = &stored.read_context {
        selection.validate()?;
    }
    Ok((stored.event, stored.read_context))
}

pub(super) fn validate_replay(
    row: &agent_run_event::Model,
    params: &AppendUserFollowupParams,
    session: &PersistedAgentSession,
) -> Result<(), AgentError> {
    let (event, selection) = decode_event(row)?;
    let mut expected = params.message.clone();
    expected.turn_id = None;
    let mut messages = session
        .conversation
        .iter()
        .filter(|message| message.message_id == expected.message_id);
    let mut stored = messages
        .next()
        .ok_or_else(|| internal("original input message missing"))?
        .clone();
    if messages.next().is_some() {
        return Err(internal("ambiguous original message"));
    }
    stored.turn_id = None;
    stored.clear_collaboration_disposition_for_replay(event.event.input_revision);
    if row.event_id != params.event_id
        || event.event.run_id != params.run_id
        || event.actor_id != params.actor_id
        || event.client_timezone != params.client_timezone
        || session.device_id != params.device_id
        || session.actor_id != params.actor_id
        || session.conversation_id != params.run_id
        || session.surface != params.surface
        || session.client_conversation_id != params.client_conversation_id
        || event.message_id != params.message.message_id
        || params.message.data_envelope.as_ref() != Some(&event.message_envelope)
        || stored != expected
        || !ReadContextSelection::matches_receipt(selection, params.read_context.as_ref())
        || !session.matches_message_uploads(&params.message.message_id, &params.upload_ids)
        || !super::device_uploads::matches_message_device_uploads(
            session,
            &params.message.message_id,
            &params.device_upload_inputs,
        )
        || !event.matches_targets(&params.target_refs, session)
        || event.input_seq > session.latest_input_seq
        || event.event.input_revision > session.input_revision
        || event.event.event_seq > session.last_event_seq
    {
        desk_agent_data_store::main_request::steering::stream::note_receipt_conflict();
        return Err(internal(
            "input receipt conflicts with the accepted message or context",
        ));
    }
    Ok(())
}

pub(super) fn validate_selection(
    session: &PersistedAgentSession,
    selection: &ReadContextSelection,
    message: &ChatMessage,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<(), AgentError> {
    selection.validate()?;
    if selection
        .expires_at
        .as_ref()
        .is_some_and(|expiry| parse_time(expiry).map_or(true, |expiry| expiry <= now))
    {
        return Err(internal("original read context expired"));
    }
    if selection.terminal_outputs.is_empty()
        && selection.object_attachments.is_empty()
        && selection.live_targets.is_empty()
    {
        return Ok(());
    }
    let destinations = &message
        .data_envelope
        .as_ref()
        .ok_or_else(|| internal("input envelope missing"))?
        .allowed_destinations;
    let [destination @ DestinationIdentity::Model { .. }] = destinations.as_slice() else {
        return Err(internal("object input has no exact model destination"));
    };
    selection.validate_terminal(
        session,
        destination,
        u64::try_from(now.timestamp_millis()).map_err(|_| internal("invalid input time"))?,
    )?;
    desk_diagnose_core::input_read_context::live_read::validate_input(
        selection,
        message,
        destination,
        u64::try_from(now.timestamp_millis()).map_err(|_| internal("invalid input time"))?,
    )?;
    if !selection.live_targets.is_empty() {
        let now_unix_ms =
            u64::try_from(now.timestamp_millis()).map_err(|_| internal("invalid input time"))?;
        let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
        desk_diagnose_core::input_read_context::live_read::validate_durable_selection(
            selection,
            session,
            &registry,
            destination,
            now_unix_ms,
            now_unix_ms,
        )?;
    }
    validate_current_objects(
        session,
        &selection.object_attachments,
        destination,
        u64::try_from(now.timestamp_millis()).map_err(|_| internal("invalid input time"))?,
    )
}

impl SignalAgentRunEventStore {
    /// Read only the result bound to this accepted input. No model or task is
    /// started, and later owner inputs cannot replace its original completion.
    pub(crate) async fn handled_outcome(
        &self,
        params: &AppendUserFollowupParams,
        accepted: &UserFollowupAck,
    ) -> Result<Option<desk_diagnose_core::agent_loop::LoopOutcome>, AgentError> {
        validate_append_params(params)?;
        let subject = InputSubject::from(params);
        let txn = self
            .db
            .begin()
            .await
            .map_err(|_| internal("input outcome storage unavailable"))?;
        if crate::agent_subagent_store::deleted_on(&txn, subject.run_id)
            .await
            .map_err(|_| internal("input outcome deletion state unavailable"))?
        {
            return Err(internal("input outcome conversation was deleted"));
        }
        let row = agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq(subject.run_id))
            .one(&txn)
            .await
            .map_err(|_| internal("input outcome session unavailable"))?
            .ok_or_else(|| internal("input outcome session expired"))?;
        let session = decode_session(&row, subject)?;
        let event = agent_run_event::Entity::find()
            .filter(agent_run_event::Column::EventId.eq(&accepted.event_id))
            .one(&txn)
            .await
            .map_err(|_| internal("input outcome receipt unavailable"))?
            .ok_or_else(|| internal("input outcome receipt missing"))?;
        let actual = super::ack_from_existing(&event, params, &session)?;
        if actual.event_seq != accepted.event_seq
            || actual.input_seq != accepted.input_seq
            || actual.input_revision != accepted.input_revision
        {
            return Err(internal("input outcome receipt changed"));
        }
        let outcome = if actual.already_handled {
            Some(
                desk_diagnose_core::agent_loop::committed_input_outcome(
                    &session,
                    &params.message.message_id,
                )
                .ok_or_else(|| internal("accepted input settled without its committed result"))?,
            )
        } else {
            None
        };
        txn.commit()
            .await
            .map_err(|_| internal("input outcome storage unavailable"))?;
        Ok(outcome)
    }

    pub async fn select_objects(
        &self,
        subject: InputSubject<'_>,
        event_id: &str,
        ids: &[String],
        reference: Option<&desk_agent_protocol::computer_use::ObjectRef>,
        now: u64,
    ) -> Result<(Vec<ContextAttachment>, Vec<ContextAttachment>), AgentError> {
        let canonical: std::collections::BTreeSet<_> = ids.iter().collect();
        if ids.len() > MAX_CONTEXT_ATTACHMENTS
            || ids.len() != canonical.len()
            || ids.iter().any(|id| id.trim().is_empty() || id.len() > 512)
        {
            return Err(internal("invalid selected attachment IDs"));
        }
        let txn = self
            .db
            .begin()
            .await
            .map_err(|_| internal("input selection storage unavailable"))?;
        let row = agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq(subject.run_id))
            .one(&txn)
            .await
            .map_err(|_| internal("input session storage unavailable"))?;
        let Some(row) = row else {
            if ids.is_empty() {
                return Ok((vec![], vec![]));
            }
            return Err(internal("selected attachment session missing"));
        };
        let session = decode_session(&row, subject)?;
        let previous = agent_run_event::Entity::find()
            .filter(agent_run_event::Column::EventId.eq(event_id))
            .one(&txn)
            .await
            .map_err(|_| internal("input event storage unavailable"))?;
        let mut terminal_outputs = Vec::new();
        let objects = if let Some(row) = previous {
            let (event, selection) = decode_event(&row)?;
            if event.event.run_id != subject.run_id || event.actor_id != subject.actor_id {
                return Err(internal("input selection subject mismatch"));
            }
            let mut selection = selection.unwrap_or_default();
            let objects = std::mem::take(&mut selection.object_attachments);
            terminal_outputs = selection.replay_terminal_outputs(event_id, reference)?;
            if objects
                .iter()
                .map(|object| &object.attachment_id)
                .collect::<std::collections::BTreeSet<_>>()
                != canonical
            {
                return Err(internal("retry changed the original object selection"));
            }
            objects
        } else {
            canonical
                .into_iter()
                .map(|id| {
                    desk_diagnose_core::input_read_context::selected_object_attachment(
                        &session.context_attachments,
                        id,
                        now,
                    )
                    .cloned()
                })
                .collect::<Result<Vec<_>, _>>()?
        };
        validate_objects(&objects)?;
        txn.commit()
            .await
            .map_err(|_| internal("input selection storage unavailable"))?;
        Ok((objects, terminal_outputs))
    }

    /// Only the current original input may resume; a later follow-up fences it.
    pub async fn original_read_context(
        &self,
        subject: InputSubject<'_>,
        input_revision: u64,
    ) -> Result<Option<ReadContextSelection>, AgentError> {
        let txn = self
            .db
            .begin()
            .await
            .map_err(|_| internal("input context storage unavailable"))?;
        let row = agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq(subject.run_id))
            .one(&txn)
            .await
            .map_err(|_| internal("input context storage unavailable"))?
            .ok_or_else(|| internal("input session unavailable"))?;
        let session = decode_session(&row, subject)?;
        if session.input_revision != input_revision {
            return Err(internal("original input revision changed"));
        }
        let selection = original_on(&txn, &session).await?;
        txn.commit()
            .await
            .map_err(|_| internal("input context storage unavailable"))?;
        Ok(selection)
    }
}

pub(crate) async fn original_on(
    txn: &crate::config::connection::DatabaseTransaction,
    session: &PersistedAgentSession,
) -> Result<Option<ReadContextSelection>, AgentError> {
    Ok(original_with_time_on(txn, session).await?.0)
}

async fn original_with_time_on(
    txn: &crate::config::connection::DatabaseTransaction,
    session: &PersistedAgentSession,
) -> Result<(Option<ReadContextSelection>, sea_orm::prelude::DateTimeUtc), AgentError> {
    if let Some(context) = crate::schedule_store::ScheduleStore::scheduled_context_on(txn, session)
        .await
        .map_err(|_| internal("scheduled input context changed"))?
    {
        return Ok(context);
    }
    if let Some((selection, created_at)) =
        crate::agent_subagent_store::task_context_on(txn, session)
            .await
            .map_err(|_| internal("delegated input context changed"))?
    {
        return Ok((selection, created_at));
    }
    let rows = agent_run_event::Entity::find()
        .filter(agent_run_event::Column::RunId.eq(&session.conversation_id))
        .filter(
            agent_run_event::Column::InputRevision
                .eq(to_i64("input_revision", session.input_revision)?),
        )
        .filter(agent_run_event::Column::Kind.eq(AgentRunEventKind::UserFollowup.as_str()))
        .limit(2)
        .all(txn)
        .await
        .map_err(|_| internal("input context storage unavailable"))?;
    let [row] = rows.as_slice() else {
        return Err(internal("original input missing or ambiguous"));
    };
    let (event, selection) = decode_event(row)?;
    let message = session
        .conversation
        .iter()
        .find(|message| message.message_id == event.message_id)
        .cloned()
        .ok_or_else(|| internal("original message missing"))?;
    let subject = InputSubject {
        run_id: &session.conversation_id,
        actor_id: &session.actor_id,
        device_id: &session.device_id,
        client_conversation_id: session.client_conversation_id.as_deref(),
    };
    let params = AppendUserFollowupParams {
        client_timezone: event.client_timezone,
        temporary_conversation: None,
        event_id: row.event_id.clone(),
        run_id: subject.run_id.into(),
        client_conversation_id: subject.client_conversation_id.map(str::to_string),
        actor_id: subject.actor_id.into(),
        device_id: subject.device_id.into(),
        target_refs: if session.device_id.is_empty() {
            event
                .targets
                .into_iter()
                .map(|target| target.reference)
                .collect()
        } else {
            Vec::new()
        },
        surface: AgentSessionSurface::AiAgent,
        policy_revision: session.policy_revision,
        current_scope: session.scope_snapshot.clone(),
        read_context: selection.clone(),
        message,
        created_at: event.event.created_at,
        entered_secret_refs: Vec::new(),
        upload_ids: Vec::new(),
        explicit_skills: Vec::new(),
        device_upload_inputs: session
            .device_uploads
            .iter()
            .filter(|upload| upload.message_id == event.message_id)
            .map(|upload| desk_agent_protocol::ai_agent::DeviceUploadInput {
                device_ref: upload.device_ref.clone(),
                file_name: upload.file_name.clone(),
            })
            .collect(),
        verified_device_uploads: Vec::new(),
    };
    validate_replay(row, &params, session)?;

    let mut selection = selection;
    if let Some(reads) = &mut selection {
        let members = session.preceding_adjustments(&params.message.message_id);
        if !members.is_empty() {
            let previous = agent_run_event::Entity::find()
                .filter(agent_run_event::Column::RunId.eq(&session.conversation_id))
                .filter(
                    agent_run_event::Column::InputRevision
                        .is_in(members.iter().map(|(rev, _)| *rev as i64)),
                )
                .filter(agent_run_event::Column::Kind.eq(AgentRunEventKind::UserFollowup.as_str()))
                .all(txn)
                .await
                .map_err(|_| internal("adjustment input storage unavailable"))?;
            for row in &previous {
                let (event, earlier) = decode_event(row)?;
                if !members.contains(&(event.event.input_revision, event.message_id.as_str()))
                    || event.actor_id != session.actor_id
                {
                    return Err(internal("invalid adjustment input"));
                }
                if let Some(earlier) = earlier {
                    reads.include_terminal_outputs(earlier.terminal_outputs);
                }
            }
            if previous.len() != members.len() {
                return Err(internal("adjustment input missing"));
            }
        }
    }
    Ok((selection, row.created_at))
}

impl SignalAgentRunEventStore {
    /// Recheck the durable input and current attachment state around device I/O.
    pub async fn validate_object_read(
        &self,
        subject: InputSubject<'_>,
        target_device_id: &str,
        input_revision: u64,
        original: &ReadContextSelection,
        destination: &DestinationIdentity,
        now: u64,
    ) -> Result<(), AgentError> {
        if !subject.device_id.is_empty() && subject.device_id != target_device_id {
            return Err(internal(
                "object read device differs from the fixed agent target",
            ));
        }
        let txn = self
            .db
            .begin()
            .await
            .map_err(|_| internal("object read storage unavailable"))?;
        let row = agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq(subject.run_id))
            .one(&txn)
            .await
            .map_err(|_| internal("object read storage unavailable"))?
            .ok_or_else(|| internal("object read session missing"))?;
        let session = decode_session(&row, subject)?;
        if subject.device_id.is_empty()
            && !target_device_id.is_empty()
            && (!session.admits_agent_device(target_device_id)
                || !desk_agent_data_store::device_roster::permits_current_target(
                    &txn,
                    &session,
                    target_device_id,
                )
                .await
                .map_err(|error| error.into_agent_error())?)
        {
            return Err(internal(
                "object read device is outside the original request",
            ));
        }
        // A child reads the objects its main conversation selected when it
        // delegated, while the owner still keeps them in that conversation.
        if let Some(identity) = session.agent_role.subagent() {
            let current = crate::agent_subagent_store::task_context_on(&txn, &session)
                .await
                .map_err(|_| internal("object read storage unavailable"))?
                .and_then(|(selection, _)| selection);
            if session.input_revision != input_revision
                || current.as_ref() != Some(original)
                || !original.terminal_outputs.is_empty()
                || !original.live_targets.is_empty()
                || original.expires_at.as_ref().is_some_and(|expiry| {
                    parse_time(expiry)
                        .ok()
                        .and_then(|time| u64::try_from(time.timestamp_millis()).ok())
                        .is_none_or(|expiry| expiry <= now)
                })
            {
                return Err(internal("delegated object input changed or expired"));
            }
            let root_row = agent_session::Entity::find()
                .filter(agent_session::Column::ConversationId.eq(&identity.root_conversation_id))
                .filter(agent_session::Column::ActorId.eq(&session.actor_id))
                .one(&txn)
                .await
                .map_err(|_| internal("object read storage unavailable"))?
                .ok_or_else(|| internal("delegating conversation missing"))?;
            let root = PersistedAgentSession::decode_boxed_json(&root_row.state_json)
                .map_err(|_| internal("invalid delegating conversation"))?;
            if root.conversation_id != identity.root_conversation_id
                || root.actor_id != session.actor_id
                || !root.agent_role.is_main()
            {
                return Err(internal("delegating conversation changed"));
            }
            desk_diagnose_core::input_read_context::validate_current_device_objects(
                &root,
                &original.object_attachments,
                destination,
                now,
                target_device_id,
            )?;
            return txn
                .commit()
                .await
                .map_err(|_| internal("object read storage unavailable"));
        }
        let (stored, input_created_at) = original_with_time_on(&txn, &session).await?;
        if session.input_revision != input_revision
            || stored.as_ref() != Some(original)
            || original.expires_at.as_ref().is_some_and(|expiry| {
                parse_time(expiry)
                    .ok()
                    .and_then(|time| u64::try_from(time.timestamp_millis()).ok())
                    .is_none_or(|expiry| expiry <= now)
            })
        {
            return Err(internal("original object input changed or expired"));
        }
        if original.terminal_outputs.iter().any(|item| {
            !session.conversation.iter().any(|m| {
                m.tool_call_id.as_ref() == Some(&item.attachment_id) && m.tool_ok == Some(true)
            })
        }) {
            original.validate_terminal(&session, destination, now)?;
        }
        if subject.device_id.is_empty()
            && (!session.has_admitted_personal_input()
                || !original.is_selectable_input()
                || !matches!(destination, DestinationIdentity::Model { .. })
                || session
                    .authorization_requirement()
                    .and_then(|message| message.data_envelope.as_ref())
                    .is_none_or(|envelope| {
                        !desk_diagnose_core::model_egress::bound_to(
                            &envelope.allowed_destinations,
                            destination,
                        )
                    }))
        {
            return Err(internal("targetless read input or destination changed"));
        }
        if desk_diagnose_core::input_read_context::live_read::has_device_targets(
            original,
            target_device_id,
        ) {
            let input_created_at_unix_ms = u64::try_from(input_created_at.timestamp_millis())
                .map_err(|_| internal("original live input time is invalid"))?;
            desk_diagnose_core::input_read_context::live_read::validate_input_on(
                original,
                desk_diagnose_core::permission_resume::latest_user_requirement(
                    &session.conversation,
                )
                .ok_or_else(|| internal("original live input missing"))?,
                destination,
                now,
                Some(target_device_id),
            )?;
            let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
            desk_diagnose_core::input_read_context::live_read::validate_durable_selection_on(
                original,
                &session,
                &registry,
                destination,
                input_created_at_unix_ms,
                now,
                Some(target_device_id),
            )?;
        }
        desk_diagnose_core::input_read_context::validate_current_device_objects(
            &session,
            &original.object_attachments,
            destination,
            now,
            target_device_id,
        )?;
        txn.commit()
            .await
            .map_err(|_| internal("object read storage unavailable"))
    }
}
