//! How a finished work result joins its conversation. Both hosts load the
//! durable task row and the session, then apply this decision inside their
//! session version CAS.

use desk_agent_protocol::data_lineage::DataEnvelope;
use desk_diagnose_core::{
    chat::{ChatMessage, ChatRole, ToolCall},
    session::{PersistedAgentSession, WorkKind},
};

#[cfg(test)]
mod tests;

/// What the durable task row says about the request that started the work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompletionOrigin<'a> {
    pub kind: WorkKind,
    /// The task row ran as a background service; never the session
    /// projection, which no longer shows a task once it became unknown.
    pub service: bool,
    pub input_revision: u64,
    /// The control revision the work was dispatched under, when its origin
    /// records one. A different one retires a command and keeps any other
    /// result from continuing.
    pub control_revision: Option<u64>,
    /// The device a command was dispatched to.
    pub device_id: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionDelivery {
    /// Leave the result queued; the publisher retries after the turn or wait.
    Busy,
    /// Retire the task from the projection without writing to the conversation.
    Archive,
    /// Write the result without a continuation.
    Write,
    /// Write the result and queue a continuation of the current request.
    WriteAndContinue,
}

/// Whether the session holds a result back for now: the active turn still
/// owns it, or it waits natively. `turn_owned` is the host's view that the
/// active turn still owns the session (a live lease). An ordinary main
/// conversation whose turn left a tool group open holds back even after its
/// lease expired: orphan recovery closes that group first, so a late result
/// cannot split it. A command result under a scheduled binding does not wait
/// for the binding's own decision: deferring it would keep the run from
/// reaching that wait.
pub fn holds_back(session: &PersistedAgentSession, turn_owned: bool, command: bool) -> bool {
    (session.turn_state.is_active()
        && (turn_owned
            || (session.agent_role.is_main() && !session.unclosed_tool_call_ids().is_empty())))
        || (!(command && session.scheduled_request.is_some()) && session.has_native_wait())
}

/// Whether a command's unknown outcome waits instead of entering the session:
/// it would split an open group or a native wait just as a result would, and
/// an owner service's unknown outcome waits for a scheduled binding's release
/// like its result.
pub fn holds_back_unknown(
    session: &PersistedAgentSession,
    turn_owned: bool,
    service: bool,
) -> bool {
    holds_back(session, turn_owned, true) || (service && session.scheduled_request.is_some())
}

/// Decide a result that is not yet in the conversation.
pub fn decide(
    session: &PersistedAgentSession,
    origin: Option<CompletionOrigin<'_>>,
    turn_owned: bool,
) -> CompletionDelivery {
    let command = origin.is_some_and(|origin| origin.kind == WorkKind::AgentExec);
    if holds_back(session, turn_owned, command) {
        return CompletionDelivery::Busy;
    }
    let Some(origin) = origin else {
        return if super::awaiting_owner_turn(session) {
            CompletionDelivery::Write
        } else {
            CompletionDelivery::WriteAndContinue
        };
    };
    // A scheduled binding holds the conversation. An owner service's result
    // waits until the binding is released; a command retired by a stop is
    // archived; the run's own command result is written, its settlement needs
    // no continuation.
    if session.scheduled_request.is_some() {
        if origin.service {
            return CompletionDelivery::Busy;
        }
        if command
            && origin
                .control_revision
                .is_some_and(|revision| revision != session.control_revision)
        {
            return CompletionDelivery::Archive;
        }
        if command {
            return CompletionDelivery::Write;
        }
    }
    let main = session.agent_role.is_main();
    // A subagent's continuation follows the turn that dispatched the work.
    if !main {
        return CompletionDelivery::WriteAndContinue;
    }
    if command && origin.service && session.stopped_at.is_some() {
        return CompletionDelivery::Write;
    }
    if command
        && !origin.service
        && (session.main_stopped
            || origin
                .control_revision
                .is_some_and(|revision| revision != session.control_revision))
    {
        return CompletionDelivery::Archive;
    }
    if session.main_stopped || super::awaiting_owner_turn(session) {
        return CompletionDelivery::Write;
    }
    let admitted = origin
        .device_id
        .is_none_or(|device| session.admits_agent_device(device));
    let same_input = origin.input_revision == session.input_revision
        && origin
            .control_revision
            .is_none_or(|revision| revision == session.control_revision);
    let continues = if same_input {
        admitted
    } else {
        // A newer owner request continues with a command's result under its
        // own authority, while it still admits the command's device. An
        // external source gains nothing from a superseded request. An
        // admitted input that has not started yet sees the result in its own
        // first turn; a continuation would run its requirement on the old
        // chain.
        command
            && origin.device_id.is_some()
            && admitted
            && session.has_admitted_personal_input()
            && session.agent_role.issue_source().is_none()
    };
    if continues {
        CompletionDelivery::WriteAndContinue
    } else {
        CompletionDelivery::Write
    }
}

/// Whether `message` sits at one of a command result's positions: the
/// original call, or a stop or complete read naming the task, which records the
/// task's terminal result when the stop observed it.
pub fn at_result_position(
    session: &PersistedAgentSession,
    message: &ChatMessage,
    call_id: &str,
    task_id: &str,
) -> bool {
    if !matches!(message.role, ChatRole::Tool | ChatRole::UntrustedOutput)
        || message
            .background_task_id
            .as_deref()
            .is_some_and(|id| id != task_id)
    {
        return false;
    }
    let Some(result_call) = message.tool_call_id.as_deref() else {
        return false;
    };
    if result_call == call_id {
        return true;
    }
    let index = session
        .conversation
        .iter()
        .position(|candidate| std::ptr::eq(candidate, message))
        .unwrap_or(session.conversation.len());
    session.conversation[..index]
        .iter()
        .rev()
        .filter(|candidate| candidate.role == ChatRole::Assistant)
        .find_map(|candidate| {
            candidate
                .tool_calls
                .iter()
                .find(|call| call.id == result_call)
        })
        .is_some_and(|call| {
            use desk_diagnose_core::wait_tools::*;
            let call = ToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments_json: call.arguments_json.clone(),
            };
            let named = match call.name.as_str() {
                desk_agent_protocol::tool_names::COMMAND_STOP => parse_stop_task(&call),
                desk_agent_protocol::tool_names::COMMAND_READ_OUTPUT => {
                    parse_read_task_output(&call).map(|req| req.task_id)
                }
                _ => return false,
            };
            named.is_ok_and(|name| {
                session
                    .ui_references
                    .matches_background_task(&name, task_id)
            })
        })
}

/// A result's original receipt is already in the conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivered {
    No,
    Yes,
    /// The event id is present with other bytes, label or position.
    Conflict,
}

/// Find a delivered result by its event id. It counts only at one of its two
/// positions with the original bytes and receipt label.
pub fn delivered(
    session: &PersistedAgentSession,
    event_id: &str,
    call_id: &str,
    task_id: &str,
    text: &str,
    envelope: Option<&DataEnvelope>,
) -> Delivered {
    let mut found = session
        .conversation
        .iter()
        .filter(|message| message.message_id == event_id);
    let Some(message) = found.next() else {
        return Delivered::No;
    };
    if found.next().is_none()
        && at_result_position(session, message, call_id, task_id)
        && desk_diagnose_core::conversation_attachment::delivery::matches_original(
            message, text, envelope,
        )
    {
        Delivered::Yes
    } else {
        Delivered::Conflict
    }
}
