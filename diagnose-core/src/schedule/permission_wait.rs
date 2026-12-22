//! Resolve a loop's permission pause to one durable request, never a new grant.
use crate::{
    dynamic_run::PermissionRequestState, file_scope::DirectoryConsentState,
    session::PersistedAgentSession,
};

/// Prefixes distinguish permission batches from directory consent identifiers.
/// The caller must fence the session/input and persist this reference atomically.
/// The turn that resumes `run_id` after the owner decides `request_id`.
/// Both parts are length-prefixed so distinct pairs never collide.
pub fn resume_turn_id(run_id: &str, request_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    for value in [run_id, request_id] {
        digest.update((value.len() as u64).to_be_bytes());
        digest.update(value.as_bytes());
    }
    format!("permission-resume-{:x}", digest.finalize())
}

pub fn reference(session: &PersistedAgentSession, id: &str) -> Option<String> {
    if id.is_empty() || id.len() > 256 || id.trim() != id || id.chars().any(char::is_control) {
        return None;
    }
    let permissions = session
        .permission_requests
        .iter()
        .filter(|request| {
            request.request_id == id
                && request.input_revision == session.input_revision
                && request.validate().is_ok()
                && !matches!(
                    request.state,
                    PermissionRequestState::Replaced | PermissionRequestState::Withdrawn
                )
        })
        .count();
    let directories = session
        .file_scope
        .records()
        .iter()
        .filter(|record| record.proposal.request_id == id)
        .count();
    match (permissions, directories) {
        (1, 0) => Some(format!("permission:{id}")),
        (0, 1) => Some(format!("directory:{id}")),
        _ => None,
    }
}

/// A complete rejection closes this occurrence immediately. Partial approval
/// remains a decision for the task-specific resume path, never a blanket denial.
pub fn rejected(session: &PersistedAgentSession, stored_reference: &str) -> bool {
    let Some((namespace, id)) = stored_reference.split_once(':') else {
        return false;
    };
    if reference(session, id).as_deref() != Some(stored_reference) {
        return false;
    }
    match namespace {
        "permission" => session.permission_requests.iter().any(|request| {
            request.request_id == id && request.state == PermissionRequestState::Denied
        }),
        "directory" => session.file_scope.records().iter().any(|record| {
            record.proposal.request_id == id
                && matches!(
                    record.state,
                    DirectoryConsentState::Rejected | DirectoryConsentState::Revoked
                )
        }),
        _ => false,
    }
}

/// Close only a quiescent task pause. Callers fence and persist the session and
/// settle the original run in one transaction; this function grants no authority.
pub fn expire(
    session: &mut PersistedAgentSession,
    stored_reference: &str,
    now: &str,
) -> Option<Vec<String>> {
    close(
        session,
        stored_reference,
        now,
        false,
        crate::session::TriggerOrigin::ScheduledTask,
    )
}

/// Cancellation withdraws the pending request but does not count as a failure.
pub fn cancel(
    session: &mut PersistedAgentSession,
    stored_reference: &str,
    now: &str,
) -> Option<Vec<String>> {
    close(
        session,
        stored_reference,
        now,
        true,
        crate::session::TriggerOrigin::ScheduledTask,
    )
}

/// Cancel an original conversation occurrence after the store fences its wait.
pub fn cancel_continuation(
    session: &mut PersistedAgentSession,
    stored_reference: &str,
    now: &str,
) -> Option<Vec<String>> {
    close(
        session,
        stored_reference,
        now,
        true,
        crate::session::TriggerOrigin::ScheduledContinuation,
    )
}

fn close(
    session: &mut PersistedAgentSession,
    stored_reference: &str,
    now: &str,
    cancelled: bool,
    origin: crate::session::TriggerOrigin,
) -> Option<Vec<String>> {
    use crate::session::TurnState;
    let (_, id) = stored_reference.split_once(':')?;
    if session.trigger_origin != origin
        || session.turn_state != TurnState::Idle
        || session.execution_state.awaits_work()
        || session.terminal_error.is_some()
        || !session.pending_auto_triggers.is_empty()
        || !session.unclosed_tool_call_ids().is_empty()
        || session.handled_input_seq != session.latest_input_seq
        || reference(session, id).as_deref() != Some(stored_reference)
        || session
            .terminal_permission_request_id
            .as_deref()
            .is_some_and(|value| value != id)
    {
        return None;
    }
    // Work on a copy so failed validation cannot partially withdraw requests.
    let mut next = session.clone();
    if stored_reference.starts_with("permission:") {
        let request = next
            .permission_requests
            .iter_mut()
            .find(|request| request.request_id == id)?;
        if matches!(
            request.state,
            PermissionRequestState::Pending | PermissionRequestState::NeedsRevalidation
        ) {
            request.state = PermissionRequestState::Withdrawn;
        }
        // Keep decided requests as audit history. Expiry of the run prevents
        // their use; it must not rewrite an owner's recorded decision.
    } else {
        let record = next
            .file_scope
            .records()
            .iter()
            .find(|record| record.proposal.request_id == id)?;
        if !matches!(
            record.state,
            DirectoryConsentState::Rejected | DirectoryConsentState::Revoked
        ) {
            let subject = crate::file_scope::FileScopeSubject {
                actor_id: next.actor_id.clone(),
                device_id: next.device_id.clone(),
                conversation_id: next.conversation_id.clone(),
            };
            next.file_scope
                .revoke(&subject, next.file_scope.revision(), id)
                .ok()?;
        }
    }
    // A held call ends with the run: it never ran.
    let closed_wait_ids = next
        .close_awaiting_permission(if cancelled {
            "not executed: the scheduled task was cancelled before approval"
        } else if rejected(session, stored_reference) {
            "not executed: the owner denied this call"
        } else {
            "not executed: approval expired before this call ran"
        })
        .ok()?;
    next.version = next.version.checked_add(1)?;
    next.finish_turn(
        if cancelled {
            TurnState::Cancelled
        } else {
            TurnState::Failed
        },
        now,
    );
    next.terminal_error = Some(desk_agent_protocol::AgentError {
        kind: if cancelled {
            desk_agent_protocol::AgentErrorKind::Cancelled
        } else {
            desk_agent_protocol::AgentErrorKind::Internal
        },
        message: if cancelled {
            "Scheduled task was cancelled while waiting for approval"
        } else if rejected(session, stored_reference) {
            "Scheduled task approval was denied by the owner"
        } else {
            "Scheduled task approval exceeded the run time limit"
        }
        .into(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    });
    *session = next;
    Some(closed_wait_ids)
}

/// Recognize the exact pause checkpoint saved atomically with a permission event,
/// before the outer loop persisted Idle. The store must still verify that original
/// event; model prose or a request list alone is not a recovery receipt. A
/// running background service of the owner does not hide the pause.
pub fn unfinished_pause(session: &PersistedAgentSession) -> Option<String> {
    use crate::{
        chat::ChatRole,
        session::{TriggerOrigin, TurnState},
    };
    if !matches!(
        session.trigger_origin,
        TriggerOrigin::ScheduledTask | TriggerOrigin::ScheduledContinuation
    ) || !matches!(
        session.turn_state,
        TurnState::Running | TurnState::AwaitingApproval
    ) || session.execution_state.awaits_work()
        || session.terminal_error.is_some()
        || session.terminal_permission_request_id.is_some()
        || !session.pending_auto_triggers.is_empty()
        || !session.unclosed_tool_call_ids().is_empty()
    {
        return None;
    }
    let (index, proposal) = session
        .conversation
        .iter()
        .enumerate()
        .rev()
        .find(|(_, message)| message.role == ChatRole::Assistant)?;
    if proposal.turn_id != session.current_turn_id {
        return None;
    }
    // A held call has no result; the tail holds only results of other calls.
    let tail = &session.conversation[index + 1..];
    if (tail.is_empty() && session.awaiting_permission.is_none())
        || tail.iter().any(|message| message.role != ChatRole::Tool)
    {
        return None;
    }
    let mut matched = None;
    for call in &proposal.tool_calls {
        if call.name == crate::directory_tools::REQUEST_DIRECTORY {
            let (_, input) = crate::directory_tools::parse_with_selector(
                &crate::chat::ToolCall {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    arguments_json: call.arguments_json.clone(),
                },
                session.uses_request_device_tools(),
            )
            .ok()?;
            use sha2::{Digest, Sha256};
            let expected_id = format!(
                "directory-proposal-{:x}",
                Sha256::digest(
                    format!(
                        "{}:{}:{}",
                        session.conversation_id, session.input_revision, call.id
                    )
                    .as_bytes()
                )
            );
            for record in session.file_scope.records() {
                if record.proposal.request_id != expected_id
                    || record.proposal.source
                        != crate::file_scope::DirectoryConsentSource::ModelProposal
                    || input
                        .path
                        .as_ref()
                        .is_some_and(|path| &record.proposal.requested_path != path)
                    || record.proposal.source_directory_handle != input.directory
                    || record.proposal.purpose != input.purpose
                {
                    continue;
                }
                let id = &record.proposal.request_id;
                if reference(session, id).as_deref() != Some(format!("directory:{id}").as_str()) {
                    continue;
                }
                let Ok(expected) = crate::directory_tools::pending_result(id) else {
                    return None;
                };
                let expected = serde_json::from_str::<serde_json::Value>(expected.text()).ok();
                if tail.iter().any(|message| {
                    message.tool_call_id.as_deref() == Some(call.id.as_str())
                        && serde_json::from_str::<serde_json::Value>(&message.text).ok() == expected
                }) {
                    if matched.is_some() {
                        return None;
                    }
                    matched = Some(id.clone());
                }
            }
            continue;
        }
        // A task pauses by holding one exact single-use call.
        let Some(waiting) = session
            .awaiting_permission
            .as_ref()
            .filter(|waiting| waiting.tool_call_id == call.id)
        else {
            continue;
        };
        let original = crate::chat::ToolCall {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments_json: call.arguments_json.clone(),
        };
        for request in &session.permission_requests {
            if request.request_id != waiting.request_id
                || request.input_revision != session.input_revision
                || matches!(
                    request.state,
                    PermissionRequestState::Replaced | PermissionRequestState::Withdrawn
                )
                || request.validate().is_err()
                || request.items.len() != 1
                || request.items[0].suggested_max_uses != 1
                || if crate::resolved_call::requires_proposal(&original.name) {
                    let item = &request.items[0];
                    waiting.issuing_message_id != proposal.message_id
                        || item.item_id != original.id
                        || item.tool_name != original.name
                        || item.canonical_input_json.is_none()
                        || !waiting.actions.iter().any(|a| {
                            a.call_id == original.id
                                && a.device_id == session.device_id
                                && a.input_digest.is_none()
                        })
                } else {
                    !crate::permission_tools::synthesized_request_matches(request, &original)
                }
                || !super::run_approval::unique_original_call(&session.conversation, &original)
            {
                continue;
            }
            if matched.is_some() {
                return None;
            }
            matched = Some(request.request_id.clone());
        }
    }
    matched
}

/// Saves the pause [`unfinished_pause`] recognized as the turn's committed
/// end: the turn is idle on that request, as the outer loop would have saved.
pub fn commit_unfinished_pause(
    session: &mut PersistedAgentSession,
    request_id: String,
    at: String,
) {
    session.finish_turn(crate::session::TurnState::Idle, at);
    session.handled_input_seq = session.latest_input_seq;
    session.terminal_permission_request_id = Some(request_id);
}

/// Check the exact decision bound to a task wait. Directory consent is only a
/// file-scope prerequisite; this predicate grants no capability or dispatch right.
pub fn approved(session: &PersistedAgentSession, stored_reference: &str, now_unix_ms: u64) -> bool {
    let Some((namespace, id)) = stored_reference.split_once(':') else {
        return false;
    };
    if reference(session, id).as_deref() != Some(stored_reference) {
        return false;
    }
    match namespace {
        "permission" => session.permission_requests.iter().any(|request| {
            request.request_id == id
                && request.input_revision == session.input_revision
                && matches!(
                    request.state,
                    PermissionRequestState::Approved | PermissionRequestState::PartiallyApproved
                )
        }),
        "directory" => {
            let subject = crate::file_scope::FileScopeSubject {
                actor_id: session.actor_id.clone(),
                device_id: session.device_id.clone(),
                conversation_id: session.conversation_id.clone(),
            };
            session
                .file_scope
                .approved_directory(&subject, session.file_scope.revision(), id, now_unix_ms)
                .is_ok()
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_scope::{DirectoryConsentSource, DirectoryProposal, FileScopeSubject};
    use desk_agent_protocol::{
        AgentScope,
        computer_use::{ObjectKind, ObjectRef},
    };

    #[test]
    fn reference_requires_one_current_request_and_keeps_directory_namespace_separate() {
        let mut session = PersistedAgentSession::new(
            "conversation",
            "owner",
            "device",
            1,
            AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-09-06T00:00:00Z",
        );
        session.input_revision = 1;
        session.permission_requests.push(serde_json::from_value(serde_json::json!({
            "schema_version":crate::dynamic_run::PERMISSION_REQUEST_SCHEMA_VERSION, "request_id":"request", "input_revision":1, "state":"pending",
            "created_at":"2026-09-06T00:00:00Z", "items":[{
                "item_id":"read", "provider_id":"desktop.session", "tool_name":"inspect_desktop_session",
                "expected_effect":"read_device", "resource_scope":["target:current_device"],
                "operation_scope":["observe"], "suggested_max_uses":1, "reason":"Inspect current device"
            }]
        })).unwrap());
        assert_eq!(
            reference(&session, "request").as_deref(),
            Some("permission:request")
        );
        session.permission_requests[0].state = PermissionRequestState::Approved;
        assert!(
            reference(&session, "request").is_some(),
            "decision may race the pause transaction"
        );
        session.permission_requests[0].state = PermissionRequestState::Withdrawn;
        assert!(reference(&session, "request").is_none());
        session.permission_requests[0].state = PermissionRequestState::Pending;
        session.input_revision = 2;
        assert!(reference(&session, "request").is_none());
        session.input_revision = 1;
        let subject = FileScopeSubject {
            actor_id: "owner".into(),
            device_id: "device".into(),
            conversation_id: "conversation".into(),
        };
        session
            .file_scope
            .propose(
                &subject,
                0,
                DirectoryProposal {
                    source_directory_handle: None,
                    request_id: "directory".into(),
                    requested_path: "/tmp/output".into(),
                    canonical_path: "/tmp/output".into(),
                    directory: ObjectRef {
                        token: "opaque".into(),
                        snapshot_id: "snapshot".into(),
                        object_kind: ObjectKind::Directory,
                        expires_at: "2099-01-01T00:00:00Z".into(),
                    },
                    purpose: "Save report".into(),
                    source: DirectoryConsentSource::ModelProposal,
                },
                0,
            )
            .unwrap();
        assert_eq!(
            reference(&session, "directory").as_deref(),
            Some("directory:directory")
        );
        session.permission_requests[0].request_id = "directory".into();
        assert!(
            reference(&session, "directory").is_none(),
            "ambiguous namespaces cannot pick authority"
        );
        assert!(reference(&session, "directory\n").is_none());
        assert!(reference(&session, "missing").is_none());
    }
}

#[cfg(test)]
mod held_call_tests {
    use super::*;
    use desk_agent_protocol::AgentScope;

    /// A scheduled task waiting on one held call.
    fn waiting() -> PersistedAgentSession {
        let mut session = PersistedAgentSession::new(
            "conversation",
            "owner",
            "device",
            1,
            AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-09-06T00:00:00Z",
        );
        session.input_revision = 1;
        session.trigger_origin = crate::session::TriggerOrigin::ScheduledTask;
        session.permission_requests.push(serde_json::from_value(serde_json::json!({
            "schema_version":crate::dynamic_run::PERMISSION_REQUEST_SCHEMA_VERSION, "request_id":"request", "input_revision":1, "state":"pending",
            "created_at":"2026-09-06T00:00:00Z", "items":[{
                "item_id":"call-1", "provider_id":"desktop.session", "tool_name":"inspect_desktop_session",
                "expected_effect":"read_device", "resource_scope":["target:current_device"],
                "operation_scope":["observe"], "suggested_max_uses":1, "reason":"Inspect current device"
            }]
        })).unwrap());
        session
            .conversation
            .push(crate::chat::ChatMessage::agent_tool_calls(
                "assistant",
                "",
                vec![crate::chat::ToolCallRef {
                    id: "call-1".into(),
                    name: "inspect_desktop_session".into(),
                    arguments_json: "{}".into(),
                }],
            ));
        session.pause_for_permission(crate::session::AwaitingPermission {
            tool_call_id: "call-1".into(),
            request_id: "request".into(),
            ..Default::default()
        });
        session
    }

    #[test]
    fn ending_a_scheduled_wait_closes_its_held_call() {
        for (cancelled, text) in [
            (false, "approval expired"),
            (true, "cancelled before approval"),
        ] {
            let mut session = waiting();
            let ended = if cancelled {
                cancel(&mut session, "permission:request", "2026-09-06T00:01:00Z")
            } else {
                expire(&mut session, "permission:request", "2026-09-06T00:01:00Z")
            };
            assert!(ended.is_some());
            assert!(session.awaiting_permission.is_none());
            let result = session.conversation.last().unwrap();
            assert_eq!(result.tool_call_id.as_deref(), Some("call-1"));
            assert!(result.text.contains(text), "{}", result.text);
            assert!(session.unclosed_tool_call_ids().is_empty());
        }
    }

    /// A running owner service does not hold a wait open; a running
    /// foreground command or an unknown outcome does.
    #[test]
    fn only_awaited_work_keeps_a_wait_from_closing() {
        use crate::session::{ActionIdentity, ExecutionState};
        use desk_agent_protocol::exec::ExecRunMode;
        let service = ActionIdentity::agent_exec(1, "service", "service-generation");
        for (state, closes) in [
            (
                ExecutionState::Executing {
                    action: service.clone(),
                    run_mode: ExecRunMode::Background,
                },
                true,
            ),
            (
                ExecutionState::Executing {
                    action: service.clone(),
                    run_mode: ExecRunMode::Foreground,
                },
                false,
            ),
            (
                ExecutionState::OutcomeUnknown {
                    action: service.clone(),
                    placeholder_message_id: "placeholder".into(),
                    since: "2026-09-06T00:00:30Z".into(),
                },
                false,
            ),
        ] {
            let mut session = waiting();
            session.execution_state = state.clone();
            let ended = cancel(&mut session, "permission:request", "2026-09-06T00:01:00Z");
            assert_eq!(ended.is_some(), closes, "{state:?}");
            assert_eq!(session.awaiting_permission.is_none(), closes);
            assert_eq!(session.execution_state, state);
        }
    }

    #[test]
    fn a_released_held_call_survives_the_new_turn_that_runs_it() {
        let mut session = waiting();
        session.permission_requests[0].state = PermissionRequestState::Approved;
        assert!(session.release_awaiting_permission("request").unwrap().0);
        session
            .begin_turn(
                "turn",
                None,
                None,
                1,
                session.scope_snapshot.clone(),
                "2026-09-06T00:01:00Z",
            )
            .unwrap();
        assert_eq!(
            session
                .released_permission_call
                .as_ref()
                .map(|released| released.tool_call_id.as_str()),
            Some("call-1")
        );
        // The released call has no result yet: the turn runs it.
        assert!(
            !session
                .conversation
                .iter()
                .any(|message| message.tool_call_id.as_deref() == Some("call-1"))
        );
    }
}

#[cfg(test)]
mod resume_turn_tests {
    use super::resume_turn_id;

    #[test]
    fn resume_turn_ids_are_stable_and_length_prefixed() {
        assert_eq!(resume_turn_id("run", "req"), resume_turn_id("run", "req"));
        assert_ne!(resume_turn_id("ab", "c"), resume_turn_id("a", "bc"));
        assert!(resume_turn_id("run", "req").starts_with("permission-resume-"));
    }
}
