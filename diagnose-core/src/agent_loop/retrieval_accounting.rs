//! One durable read/search account shared by legacy and cross-conversation tools.

use super::*;
use crate::ai_agent::history::{
    ReservationAdmission, RetrievalCallKind, serialized_tool_response_bytes,
};
use crate::chat::ToolCall;

pub(super) struct RetrievalCall {
    pub id: Option<String>,
    pub upper_bytes: u32,
}

pub(super) enum Admission {
    New(RetrievalCall),
    Replay(Box<ChatMessage>),
}

pub(super) struct LegacyToolResult {
    pub message: Box<ChatMessage>,
    pub ok: bool,
    pub replayed: bool,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn dispatch_legacy(
    key: Option<&crate::model_context::ContextPolicyKey>,
    deps: &LoopDeps<'_>,
    session: &mut PersistedAgentSession,
    call: &ToolCall,
    producer_message_id: &str,
    result_message_id: String,
    parent: Option<&DataEnvelope>,
    attachment_read_budget: &mut usize,
    observation: &crate::model_observability::tool::ToolObservation,
) -> Result<LegacyToolResult, AgentError> {
    let focus_rem = crate::conversation_history::MAX_HISTORY_LOOKUPS_PER_FOCUS
        .saturating_sub(session.focus_epoch.history_lookup_calls.saturating_add(1));
    let min_history_bytes =
        if call.name == crate::conversation_history::LOAD_CONVERSATION_HISTORY_TOOL_NAME {
            let expected_remaining = if session.surface == AgentSessionSurface::AiAgent
                && session.uses_owner_agent_data()
                && let Some(data) = session.agent_data.as_ref()
            {
                let budget_rem = data
                    .retrieval_budget
                    .limits
                    .read_calls
                    .saturating_sub(data.retrieval_budget.read_calls.saturating_add(1));
                Some(budget_rem.min(focus_rem))
            } else {
                Some(focus_rem)
            };
            Some(crate::conversation_history::min_settleable_history_bytes(
                &call.id,
                expected_remaining,
            )?)
        } else if call.name == crate::conversation_attachment::READ_ATTACHMENT_TOOL {
            let err_json = crate::model_input::describe_error(&call.name, "budget exhausted");
            Some(serialized_tool_response_bytes(&call.id, &err_json, None).map_err(invalid)?)
        } else {
            None
        };
    let reservation =
        match reserve_with_min_bytes(deps, session, producer_message_id, call, min_history_bytes)
            .await
        {
            Ok(Admission::New(reservation)) => reservation,
            Ok(Admission::Replay(message)) => {
                let ok = message.tool_ok.unwrap_or(true);
                return Ok(LegacyToolResult {
                    message,
                    ok,
                    replayed: true,
                });
            }
            Err(error) if error.safe_for_model => {
                return Ok(LegacyToolResult {
                    message: Box::new(legacy_error(
                        session,
                        call,
                        &result_message_id,
                        parent,
                        &error.message,
                    )?),
                    ok: false,
                    replayed: false,
                });
            }
            Err(error) => return Err(error),
        };
    let result = if call.name == crate::conversation_attachment::READ_ATTACHMENT_TOOL {
        let maximum = reservation.id.as_ref().map(|_| reservation.upper_bytes);
        crate::future::checked_boxed(|| {
            read_conversation_attachment(
                deps,
                session,
                call,
                parent,
                attachment_read_budget,
                maximum,
                observation,
            )
        })
        .await
    } else {
        let entries = &session.model_context_state.entries;
        let entry = match key {
            Some(key) => entries.iter().find(|e| &e.policy_key == key),
            None => {
                if let [only] = entries.as_slice() {
                    Some(only)
                } else {
                    None
                }
            }
        };
        let covered_through = entry
            .and_then(|e| e.checkpoint.as_ref())
            .map(|cp| cp.v1().covered_through_message_id.as_str());
        let exact = crate::conversation_history::exact::requested(call);
        match entry {
            Some(entry) if covered_through.is_some() || (exact && key.is_some()) => {
                let focus_remaining = crate::conversation_history::MAX_HISTORY_BYTES_PER_FOCUS
                    .saturating_sub(session.focus_epoch.history_result_bytes);
                let focus_cap = usize::try_from(focus_remaining).unwrap_or(usize::MAX);
                let reservation_cap = if reservation.id.is_some() {
                    reservation.upper_bytes as usize
                } else {
                    crate::conversation_history::MAX_HISTORY_RESULT_BYTES
                };
                let max_response_bytes = reservation_cap.min(focus_cap);
                let result_locators =
                    crate::result_model_ids::locators(&session.model_conversation());
                let custom_redaction = crate::redaction::custom::installed();
                let remaining_calls = if reservation.id.is_some()
                    && let Some(data) = session.agent_data.as_ref()
                {
                    let budget_rem = data
                        .retrieval_budget
                        .limits
                        .read_calls
                        .saturating_sub(data.retrieval_budget.read_calls);
                    Some(budget_rem.min(focus_rem))
                } else {
                    Some(focus_rem)
                };
                let ctx = crate::conversation_history::HistoryLoadContext {
                    ui_references: Some(&session.ui_references),
                    result_locators: &result_locators,
                    custom_redaction: Some(&custom_redaction),
                    known_secrets: Some(&deps.known_secrets),
                    call_id: if reservation.id.is_some() {
                        &call.id
                    } else {
                        ""
                    },
                    max_response_bytes: Some(max_response_bytes),
                    remaining_calls,
                };
                if exact && key.is_some(){
                    crate::conversation_history::exact::load(call,&session.conversation,deps.model.model_egress_policy()?.as_ref(),covered_through,&ctx,&entry.tools,&session.conversation_id)
                }else{crate::conversation_history::load_history_page_bounded(
                    call,
                    &session.conversation,
                    deps.model.model_egress_policy()?.as_ref(),
                    covered_through,
                    &ctx,
                    current_unix_ms(deps.clock)?,
                )}
            }
            _=>Err(invalid("This conversation has not been compacted; all messages are already in your context.")),
        }
        .and_then(|result| {
            session
                .focus_epoch
                .record_history_result(result.content.len())
                .map_err(invalid)?;
            let mut message =
                ChatMessage::tool_result(&result_message_id, &call.id, result.content);
            message.data_envelope =
                crate::model_message_labels::conversation_history_result_envelope_from_envelopes(
                    parent,
                    &result.source_envelopes,
                    &call.id,
                    &message.text,
                )?;
            Ok(AttachmentReadOutcome {
                message,
                image_payload_accounted_separately: false,
            })
        })
    };
    observation.preflight_result(&result);
    let (mut message, mut ok, mut exclude_image_payload, image_metadata_budget_error) = match result
    {
        Ok(outcome) => {
            let mut message = outcome.message;
            message.message_id = result_message_id.clone();
            message.tool_call_id = Some(call.id.clone());
            (
                message,
                true,
                outcome.image_payload_accounted_separately,
                false,
            )
        }
        Err(error) if error.safe_for_model => (
            legacy_error(session, call, &result_message_id, parent, &error.message)?,
            false,
            false,
            error.message == IMAGE_ATTACHMENT_METADATA_BUDGET_ERROR,
        ),
        Err(error) => return Err(error),
    };
    message.turn_id = session.current_turn_id.clone();
    if !fits_with_policy(&reservation, &message, exclude_image_payload) {
        let mut bounded = legacy_error(
            session,
            call,
            &result_message_id,
            parent,
            if image_metadata_budget_error {
                "budget exhausted"
            } else {
                "Response exceeds the framed byte limit; narrow the source window. No source content was returned."
            },
        )?;
        if !image_metadata_budget_error && !fits(&reservation, &bounded) {
            bounded = legacy_error(
                session,
                call,
                &result_message_id,
                parent,
                "budget exhausted",
            )?;
        }
        message = bounded;
        ok = false;
        exclude_image_payload = false;
    }
    settle_with_policy(session, &reservation, &message, exclude_image_payload)?;
    message.tool_ok = Some(ok);
    Ok(LegacyToolResult {
        message: Box::new(message),
        ok,
        replayed: false,
    })
}

fn legacy_error(
    session: &PersistedAgentSession,
    call: &ToolCall,
    message_id: &str,
    parent: Option<&DataEnvelope>,
    reason: &str,
) -> Result<ChatMessage, AgentError> {
    let mut message = ChatMessage::tool_result(
        message_id,
        &call.id,
        crate::model_input::describe_error(&call.name, reason),
    );
    message.tool_ok = Some(false);
    message.set_label(
        crate::model_message_labels::conversation_history_result_envelope(
            parent,
            &[],
            &call.id,
            &message.text,
        )?,
    );
    message.turn_id = session.current_turn_id.clone();
    Ok(message)
}

pub(super) fn kind(call: &ToolCall) -> Option<RetrievalCallKind> {
    crate::ai_agent::data_tools::retrieval_call_kind(call).or({
        match call.name.as_str() {
            crate::conversation_history::LOAD_CONVERSATION_HISTORY_TOOL_NAME
            | crate::conversation_attachment::READ_ATTACHMENT_TOOL => Some(RetrievalCallKind::Read),
            _ => None,
        }
    })
}

pub(super) async fn reserve(
    deps: &LoopDeps<'_>,
    session: &mut PersistedAgentSession,
    producer_message_id: &str,
    call: &ToolCall,
) -> Result<Admission, AgentError> {
    reserve_with_min_bytes(deps, session, producer_message_id, call, None).await
}

pub(super) async fn reserve_with_min_bytes(
    deps: &LoopDeps<'_>,
    session: &mut PersistedAgentSession,
    producer_message_id: &str,
    call: &ToolCall,
    min_settleable_bytes: Option<u32>,
) -> Result<Admission, AgentError> {
    let kind = kind(call).ok_or_else(|| invalid("tool has no retrieval accounting class"))?;
    let upper_bytes = session
        .agent_data
        .as_ref()
        .map(|data| data.retrieval_budget.limits.response_bytes)
        .unwrap_or_else(|| {
            desk_agent_protocol::ai_agent::limits::RetrievalEpisodeLimits::default().response_bytes
        });
    if session.surface != AgentSessionSurface::AiAgent || !session.uses_owner_agent_data() {
        return Ok(Admission::New(RetrievalCall {
            id: None,
            upper_bytes,
        }));
    }
    desk_agent_protocol::ai_agent::source::validate_source_id(&call.id).map_err(invalid)?;

    let now = current_unix_ms(deps.clock)?;
    let data = session
        .agent_data
        .as_mut()
        .ok_or_else(|| invalid("agent retrieval accounting is unavailable"))?;
    let id = crate::native_ids::stable(
        crate::native_ids::Kind::AgentReadAuthorization,
        &(
            &session.actor_id,
            &session.conversation_id,
            &data.retrieval_budget.episode_id,
            producer_message_id,
            &call.id,
        ),
    );
    let hash = format!(
        "{:x}",
        sha2::Sha256::digest(
            serde_json::to_vec(&(&call.name, &call.arguments_json))
                .map_err(|_| invalid("invalid retrieval input"))?
        )
    );
    let upper_bytes = if let Some(previous) = data
        .retrieval_budget
        .reservations
        .iter()
        .find(|entry| entry.logical_call_id == id)
    {
        previous.reserved_bytes
    } else if kind == RetrievalCallKind::Read {
        let remaining = data
            .retrieval_budget
            .limits
            .read_bytes
            .saturating_sub(data.retrieval_budget.read_bytes);
        let effective_upper = upper_bytes.min(u32::try_from(remaining).unwrap_or(u32::MAX));
        if remaining == 0
            || min_settleable_bytes.is_some_and(|min_bytes| effective_upper < min_bytes)
        {
            return Err(invalid(
                "history read byte budget exhausted; report the unexpanded scope as partial",
            ));
        }
        effective_upper
    } else {
        upper_bytes
    };
    let admission = data
        .retrieval_budget
        .reserve(&id, &hash, kind, upper_bytes, now)
        .map_err(invalid)?;
    if admission == ReservationAdmission::Settled {
        let index = session
            .conversation
            .iter()
            .position(|message| message.message_id == producer_message_id)
            .ok_or_else(|| invalid("retrieval producer is unavailable"))?;
        let result = session.conversation[index + 1..]
            .iter()
            .take_while(|message| message.role == ChatRole::Tool)
            .find(|message| message.tool_call_id.as_deref() == Some(call.id.as_str()))
            .ok_or_else(|| invalid("settled retrieval has no committed response"))?;
        return Ok(Admission::Replay(Box::new(result.clone())));
    }
    if admission == ReservationAdmission::New {
        deps.session_seam.save(session).await?;
    }
    Ok(Admission::New(RetrievalCall {
        id: Some(id),
        upper_bytes,
    }))
}

pub(super) fn settle(
    session: &mut PersistedAgentSession,
    reservation: &RetrievalCall,
    message: &ChatMessage,
) -> Result<(), AgentError> {
    settle_with_policy(session, reservation, message, false)
}

pub(super) fn settle_with_policy(
    session: &mut PersistedAgentSession,
    reservation: &RetrievalCall,
    message: &ChatMessage,
    exclude_image_payload: bool,
) -> Result<(), AgentError> {
    let Some(id) = &reservation.id else {
        return Ok(());
    };
    let actual = serialized_tool_response_bytes(
        message.tool_call_id.as_deref().unwrap_or_default(),
        &message.text,
        (!exclude_image_payload)
            .then_some(message.image_data_urls.first().map(String::as_str))
            .flatten(),
    )
    .map_err(invalid)?;
    if actual > reservation.upper_bytes {
        return Err(invalid(
            "retrieval response exceeds its reserved framed byte limit",
        ));
    }
    session
        .agent_data
        .as_mut()
        .ok_or_else(|| invalid("agent retrieval accounting is unavailable"))?
        .retrieval_budget
        .settle(id, actual)
        .map_err(invalid)
}

pub(super) fn fits(reservation: &RetrievalCall, message: &ChatMessage) -> bool {
    fits_with_policy(reservation, message, false)
}

pub(super) fn fits_with_policy(
    reservation: &RetrievalCall,
    message: &ChatMessage,
    exclude_image_payload: bool,
) -> bool {
    if reservation.id.is_none() {
        return true;
    }
    serialized_tool_response_bytes(
        message.tool_call_id.as_deref().unwrap_or_default(),
        &message.text,
        (!exclude_image_payload)
            .then_some(message.image_data_urls.first().map(String::as_str))
            .flatten(),
    )
    .is_ok_and(|bytes| bytes <= reservation.upper_bytes)
}

fn invalid(message: impl Into<String>) -> AgentError {
    AgentError {
        kind: AgentErrorKind::InvalidInput,
        message: message.into(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}
