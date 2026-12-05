//! Interrupted reads have unavailable results, not proof of non-execution.
use super::*;
use crate::entity::agent_exec_task;
use desk_agent_protocol::capability_provider::CapabilityEffect;
use desk_diagnose_core::{model_message_labels::ServerResultSource, registry::ToolEffect};

const READ_UNAVAILABLE: &str = "The executor stopped before a durable read result was available. The result is unavailable; this does not establish whether the read completed. Do not automatically retry this interrupted turn.";

pub(super) async fn close_untracked_on(
    txn: &DatabaseTransaction,
    session: &mut PersistedAgentSession,
    matched: &mut BTreeSet<String>,
) -> Result<(), DbErr> {
    let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
    let internal_tools: Vec<_> =
        desk_diagnose_core::capability_disclosure::capability_discovery_tool_registry()
            .into_iter()
            .chain(desk_diagnose_core::schedule::proposal::registry())
            .collect();
    let turn = session.current_turn_id.clone().ok_or_else(invalid)?;
    // A continued step's calls keep the message of the turn that issued them.
    // Exactly the released step's own calls of that message are collected.
    let released = session
        .released_step_calls()
        .map(|(issuing, ids)| (issuing.to_owned(), ids));
    let calls: Vec<_> = session
        .conversation
        .iter()
        .filter(|message| message.role == ChatRole::Assistant)
        .flat_map(|message| {
            let turn_match = message.turn_id.as_deref() == Some(turn.as_str());
            let step_ids = released
                .as_ref()
                .filter(|(issuing, _)| *issuing == message.message_id)
                .map(|(_, ids)| ids);
            message
                .tool_calls
                .iter()
                .filter(move |call| {
                    turn_match || step_ids.is_some_and(|ids| ids.contains(&call.id))
                })
                .map(move |call| {
                    (
                        message.data_envelope.clone(),
                        call.clone(),
                        step_ids.is_some() && !turn_match,
                    )
                })
        })
        .filter(|(_, call, _)| !matched.contains(&call.id))
        .collect();
    crate::agent_exec_store::close_task_controls_on(txn, session).await?;
    let open: BTreeSet<_> = session.unclosed_tool_call_ids().into_iter().collect();
    for (parent, call, step_call) in calls {
        // Task tools never run again: an open one was closed above from the
        // original task rows, and a saved result stays.
        if desk_diagnose_core::session::task_control_recovery::is_task_control(&call.name) {
            if !matched.insert(call.id) {
                return Err(invalid());
            }
            continue;
        }
        // A service this scheduled turn refused before any authorization has
        // no preparation (it would be matched) and no command task. Its saved
        // refusal, or the skip note of a step whose earlier call did not run,
        // stays; an unsaved one is written again.
        if session.refuses_service_call(&call.id) {
            if session
                .conversation
                .iter()
                .flat_map(|message| &message.tool_calls)
                .filter(|other| other.id == call.id)
                .count()
                != 1
                || agent_exec_task::Entity::find()
                    .filter(agent_exec_task::Column::ConversationId.eq(&session.conversation_id))
                    .filter(agent_exec_task::Column::ToolCallId.eq(&call.id))
                    .one(txn)
                    .await?
                    .is_some()
            {
                return Err(invalid());
            }
            if open.contains(&call.id) {
                if !session
                    .close_refused_service(&call.id)
                    .map_err(|_| invalid())?
                {
                    return Err(invalid());
                }
            } else {
                let mut results = session.conversation.iter().filter(|message| {
                    message.tool_call_id.as_deref() == Some(call.id.as_str())
                        && matches!(message.role, ChatRole::Tool | ChatRole::UntrustedOutput)
                });
                if !results.next().is_some_and(|message| {
                    matches!(
                        message.text.as_str(),
                        desk_diagnose_core::exec_tools::SCHEDULED_SERVICE_REFUSED
                            | desk_diagnose_core::exec_tools::PRIOR_COMMAND_NOT_RUN
                    )
                }) || results.next().is_some()
                {
                    return Err(invalid());
                }
            }
            if !matched.insert(call.id) {
                return Err(invalid());
            }
            continue;
        }
        // A step call that already has its result was written by the core.
        if step_call && !open.contains(&call.id) {
            if !matched.insert(call.id) {
                return Err(invalid());
            }
            continue;
        }
        if session.agent_role.subagent().is_some() && !open.contains(&call.id) {
            if !matched.insert(call.id) {
                return Err(invalid());
            }
            continue;
        }
        let capability = registry.capability_for_tool(&call.name);
        // Server tools the shared loop answers itself, without an action
        // row: capability discovery and the schedule tools a scheduled turn
        // may call. A saved result stays; an unsaved one is unavailable.
        let internal = internal_tools.iter().any(|tool| {
            tool.name() == call.name
                && match tool.effect {
                    ToolEffect::CapabilityDiscovery | ToolEffect::ScheduleQuery => true,
                    ToolEffect::SchedulePlanning => {
                        call.name == desk_diagnose_core::schedule::management_tools::CANCEL
                    }
                    _ => false,
                }
        });
        let readable = capability.is_some_and(|capability| {
            matches!(
                capability.wire.effect,
                CapabilityEffect::ReadDevice
                    | CapabilityEffect::ReadFile
                    | CapabilityEffect::ReadExternal
                    | CapabilityEffect::CaptureScreen
            )
        });
        let mutation =
            capability.is_some_and(|capability| capability.wire.effect.is_side_effecting());
        // A mutation without a preparation record was never dispatched: the
        // main turn prepares a capability before it sends anything. Children
        // close it only as unknown evidence; completion facts retain it as
        // incomplete. Neither replays.
        let unavailable_mutation = mutation && session.agent_role.subagent().is_some();
        let unissued_mutation = mutation && session.agent_role.is_main();
        if (!internal && !readable && !unavailable_mutation && !unissued_mutation)
            || session
                .conversation
                .iter()
                .flat_map(|message| &message.tool_calls)
                .filter(|other| other.id == call.id)
                .count()
                != 1
            || !matched.insert(call.id.clone())
        {
            return Err(invalid());
        }
        if agent_exec_task::Entity::find()
            .filter(agent_exec_task::Column::ConversationId.eq(&session.conversation_id))
            .filter(agent_exec_task::Column::ToolCallId.eq(&call.id))
            .one(txn)
            .await?
            .is_some()
        {
            return Err(invalid());
        }
        if !open.contains(&call.id) {
            continue;
        }
        let id = stable_id(
            "scheduled-read-unavailable",
            &format!(
                "{}:{turn}:{}:{}",
                session.conversation_id, session.lease_token, call.id
            ),
        );
        if session
            .conversation
            .iter()
            .any(|message| message.message_id == id)
        {
            return Err(invalid());
        }
        let (text, source): (&'static str, _) = if unissued_mutation {
            (
                "Not executed: the original scheduled executor lost its lease before dispatch; do not retry automatically.",
                ServerResultSource::RecoveredUnissuedAction,
            )
        } else if internal {
            (
                "The executor stopped before this tool's result was saved. The result is unavailable; do not automatically retry this interrupted turn.",
                ServerResultSource::RecoverToolCall,
            )
        } else if unavailable_mutation {
            (
                READ_UNAVAILABLE,
                ServerResultSource::ChildMutationResultUnavailable,
            )
        } else {
            (
                READ_UNAVAILABLE,
                ServerResultSource::ScheduledReadUnavailable,
            )
        };
        let mut result = ChatMessage::tool_result(id, &call.id, text);
        result.turn_id = Some(turn.clone());
        result = result
            .with_content(
                &desk_diagnose_core::model_content::ModelContent::constant(text),
                desk_diagnose_core::model_content::Labelling {
                    issuing: parent.as_ref(),
                    call_id: &call.id,
                    source,
                    request_only: false,
                },
            )
            .map_err(|_| invalid())?;
        session.conversation.push(result);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_diagnose_core::chat::ToolCallRef;

    /// A continued step's issuing message keeps the turn that issued it. Its
    /// earlier calls already have results and are not collected; only the
    /// released step's own calls are, and only an unanswered one is closed.
    #[tokio::test]
    async fn a_released_step_collects_only_its_own_calls() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let mut session = PersistedAgentSession::new(
            "run-1",
            "1",
            "device-1",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-11-22T00:00:00Z",
        );
        let call = |id: &str, name: &str| ToolCallRef {
            id: id.into(),
            name: name.into(),
            arguments_json: "{}".into(),
        };
        let mut step = ChatMessage::agent_tool_calls_with_replay(
            "step",
            "",
            vec![
                call("write", "create_text_file"),
                call("held", "read_text_file"),
                call("next", "read_text_file"),
            ],
            desk_diagnose_core::replay::ReplayDisposition::legacy_unknown(),
        );
        step.turn_id = Some("turn-1".into());
        session.conversation.push(step);
        for (id, call) in [("write-result", "write"), ("held-result", "held")] {
            let mut result = ChatMessage::tool_result(id, call, "done");
            result.turn_id = Some("turn-1".into());
            session.conversation.push(result);
        }
        session.current_turn_id = Some("turn-2".into());
        session.released_permission_call =
            Some(Box::new(desk_diagnose_core::session::AwaitingPermission {
                tool_call_id: "held".into(),
                request_id: "request-1".into(),
                issuing_message_id: "step".into(),
                pending_call_ids: vec!["next".into()],
                dispatching: Some("next".into()),
                ..Default::default()
            }));
        let txn = crate::db::begin_write(&db, crate::entity::agent_session::Entity)
            .await
            .unwrap();
        let mut matched = BTreeSet::new();
        close_untracked_on(&txn, &mut session, &mut matched)
            .await
            .unwrap();
        assert_eq!(
            matched,
            BTreeSet::from(["held".to_owned(), "next".to_owned()])
        );
        assert!(session.unclosed_tool_call_ids().is_empty());
    }
}
