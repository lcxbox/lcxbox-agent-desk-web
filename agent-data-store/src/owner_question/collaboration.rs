//! Settlement of closed desktop questions before a claim or a new owner input.
use crate::{
    decision_resume::{self, PENDING, SUPERSEDED},
    entity::agent_decision_resume,
    schedule::{
        ScheduleStoreError as Error,
        session::{OrgMode, ScheduleHostStores, SessionGuard, SessionKey, SessionPatch, timestamp},
    },
};
use desk_agent_protocol::{
    AgentError, AgentErrorKind, desktop_assistance::CollaborationInputKind as Input,
};
use desk_diagnose_core::{
    chat::{ChatRole, OwnerInputKind},
    owner_question::collaboration_pause,
    session::{PersistedAgentSession, TurnState},
};
use sea_orm::ConnectionTrait;

fn unavailable(message: &str) -> AgentError {
    AgentError {
        kind: AgentErrorKind::SessionUnavailable,
        message: message.into(),
        retryable: false,
        safe_for_model: false,
        error_code: None,
    }
}

/// The caller owns the conversation lock, next version and transaction.
pub async fn replace_on<C: ConnectionTrait>(
    txn: &C,
    session: &mut PersistedAgentSession,
    source: Option<Input>,
    now: i64,
) -> Result<(), AgentError> {
    let Some(pause) = collaboration_pause(session) else {
        return Ok(());
    };
    if !matches!(source, Some(Input::OwnerNewRequest | Input::OwnerFollowUp))
        || session
            .owner_question
            .as_ref()
            .is_some_and(|wait| wait.open)
    {
        return Err(unavailable(
            "Answer the pending question in the conversation before sending another collaboration request.",
        ));
    }
    let revision = pause.input_revision;
    let blocked = || {
        unavailable(
            "This question cannot be replaced. Synchronize the conversation or start a new collaboration.",
        )
    };
    let status = release_on(txn, session, None, now)
        .await
        .map_err(|_| blocked())?;
    if status.is_none() {
        return Err(blocked());
    }
    if session.input_revision > revision {
        // A legacy input may have been acknowledged without ever receiving a turn.
        let replacement = session.input_revision.checked_add(1).ok_or_else(blocked)?;
        let count = session.input_revision - revision;
        if session
            .latest_input_seq
            .checked_sub(session.handled_input_seq)
            != Some(count)
        {
            return Err(blocked());
        }
        let mut previous = session.input_revision;
        for msg in session
            .conversation
            .iter_mut()
            .rev()
            .filter(|msg| desk_diagnose_core::permission_resume::is_real_owner_input(msg))
            .take(count as usize)
        {
            if msg.turn_id.is_some() {
                return Err(blocked());
            }
            msg.owner_input_kind = Some(OwnerInputKind::SupersededCollaboration {
                previous,
                replacement,
            });
            previous -= 1;
        }
        if previous != revision {
            return Err(blocked());
        }
    }
    session.terminal_error = None;
    Ok(())
}

async fn release_on<C: ConnectionTrait>(
    txn: &C,
    session: &mut PersistedAgentSession,
    expected: Option<i64>,
    now: i64,
) -> Result<Option<String>, Error> {
    let Some(pause) = collaboration_pause(session) else {
        return Ok(None);
    };
    if session.main_stopped
        || session.turn_state != TurnState::Idle
        || session.execution_state.awaits_work()
        || session.input_revision < pause.input_revision
        || session
            .owner_question
            .as_ref()
            .is_none_or(|w| w.open || w.resumed_from.is_some())
    {
        return Ok(None);
    }
    let stored =
        super::stored_wait(txn, &session.actor_id, &session.conversation_id, &pause.id).await?;
    if !matches!(
        stored.status.as_str(),
        "answered" | "declined" | "timed_out"
    ) {
        return Ok(None);
    }
    let legacy = session.input_revision > pause.input_revision && expected.is_none();
    if legacy
        && !session.conversation.iter().any(|m| {
            m.role == ChatRole::Tool
                && m.turn_id.as_deref() == Some(&pause.turn_id)
                && m.tool_call_id.as_ref() == Some(&pause.call_id)
                && m.message_id == format!("question-result-{}", pause.id)
        })
    {
        return Ok(None);
    }
    match decision_resume::find_on(txn, pause.kind, &pause.id).await? {
        Some(record)
            if record.actor_id == session.actor_id
                && record.device_id == session.device_id
                && record.conversation_id == session.conversation_id
                && record.input_revision == pause.input_revision as i64
                && expected.is_none_or(|id| id == record.id) =>
        {
            if record.state == PENDING {
                if !decision_resume::transition_on(txn, record.id, PENDING, SUPERSEDED, now).await?
                {
                    return Ok(None);
                }
            } else if !legacy || record.state != SUPERSEDED {
                return Ok(None);
            }
        }
        None if legacy => {}
        _ => return Ok(None),
    }
    session.decision_pause = None;
    session.owner_question = None;
    Ok(Some(stored.status))
}

/// A stale scanner cannot settle a newer wait or a claimed continuation.
pub async fn expire_on<C: ConnectionTrait, H: ScheduleHostStores<C>>(
    host: &H,
    txn: &C,
    record: &agent_decision_resume::Model,
    now: i64,
) -> Result<bool, Error> {
    host.lock_conversation(txn, &record.conversation_id).await?;
    let Some(row) = host
        .find_session(
            txn,
            SessionKey::Conversation {
                conversation: &record.conversation_id,
                actor: Some(&record.actor_id),
                device: Some(&record.device_id),
            },
            OrgMode::PersonalOnly,
            true,
        )
        .await?
    else {
        return Ok(false);
    };
    if row.lease_deadline_ms.is_some() {
        return Ok(false);
    }
    let mut session =
        PersistedAgentSession::decode_boxed_json(&row.state_json).map_err(|_| Error::Invalid)?;
    if session.input_revision as i64 != record.input_revision {
        return Ok(false);
    }
    let Some(status) = release_on(txn, &mut session, Some(record.id), now).await? else {
        return Ok(false);
    };
    let mut error = unavailable(if status == "answered" {
        "Your answer was saved. The original desktop observation is unavailable. Observe the desktop again to continue."
    } else {
        "The question closed and the original desktop observation is unavailable. Observe the desktop again to continue."
    });
    error.error_code =
        Some(desk_utils::error::DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED.code());
    session.terminal_error = Some(error);
    session.updated_at = timestamp(now)?.to_rfc3339();
    session.version = row.version.checked_add(1).ok_or(Error::Invalid)?;
    let json = session
        .encode_json_for_storage()
        .map_err(|_| Error::Invalid)?;
    let projection = crate::session_projection::AgentSessionProjection::from_session(&session);
    if host
        .write_session(
            txn,
            SessionGuard {
                id: Some(row.id),
                actor: Some(&row.actor_id),
                device: Some(&row.device_id),
                version: Some(row.version),
                lease_token: Some(row.lease_token),
                lease_deadline_null: true,
                ..SessionGuard::any()
            },
            SessionPatch {
                state_json: Some(&json),
                projection: Some(&projection),
                updated_at_ms: Some(now),
                version: Some(session.version),
                ..Default::default()
            },
        )
        .await?
        != 1
    {
        return Err(Error::Conflict);
    }
    Ok(true)
}
