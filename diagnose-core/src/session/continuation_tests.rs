//! Continuation bindings, the owner stop mark and native waits.
use super::*;
use desk_agent_protocol::exec::ExecRunMode;

fn personal() -> PersistedAgentSession {
    let mut session = PersistedAgentSession::new(
        "conversation",
        "owner",
        "",
        1,
        AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-12-01T00:00:00Z",
    );
    session.surface = AgentSessionSurface::AiAgent;
    session.input_revision = 1;
    session.focus_epoch.input_revision = 1;
    session
        .bind_agent_request_targets(vec!["d1".into()])
        .unwrap();
    session.chain_id = "chain".into();
    session
}

fn trigger(session: &PersistedAgentSession, kind: WorkKind, event_id: &str) -> PendingWorkTrigger {
    PendingWorkTrigger {
        work_id: 1,
        kind,
        execution_id: format!("{event_id}-generation"),
        tool_call_id: format!("{event_id}-call"),
        event_id: event_id.into(),
        chain_id: session.chain_id.clone(),
        since: "2026-12-01T00:00:00Z".into(),
        binding: TriggerBinding::for_session(session, kind),
    }
}

#[test]
fn only_a_personal_main_command_continuation_is_bound() {
    let session = personal();
    assert_eq!(
        TriggerBinding::for_session(&session, WorkKind::AgentExec),
        Some(TriggerBinding {
            input_revision: 1,
            control_revision: session.control_revision,
        })
    );
    assert_eq!(
        TriggerBinding::for_session(&session, WorkKind::CapabilityProvider),
        None
    );
    assert_eq!(
        TriggerBinding::for_session(&session, WorkKind::ComputerAction),
        None
    );
    let child = PersistedAgentSession::subagent_for_test(
        "child",
        "owner",
        "",
        "conversation",
        &[crate::dynamic_run::AgentInputTarget::fixed("d1".into())],
    );
    assert_eq!(
        TriggerBinding::for_session(&child, WorkKind::AgentExec),
        None
    );
}

#[test]
fn a_bound_trigger_is_current_only_for_its_input_and_control_revisions() {
    let session = personal();
    let command = trigger(&session, WorkKind::AgentExec, "command");
    assert!(command.is_current(&session));

    let mut newer_input = session.clone();
    newer_input.input_revision = 2;
    assert!(!command.is_current(&newer_input));
    let mut newer_control = session.clone();
    newer_control.control_revision += 1;
    assert!(!command.is_current(&newer_control));
    let mut stopped = session.clone();
    stopped.stopped_at = Some(stopped.control_revision);
    assert!(!command.is_current(&stopped));
    let mut new_chain = session.clone();
    new_chain.chain_id = "next".into();
    assert!(!command.is_current(&new_chain));

    // A missing binding is stale only in the personal main command branch.
    let mut unbound = command.clone();
    unbound.binding = None;
    assert!(!unbound.is_current(&session));
    let provider = trigger(&session, WorkKind::CapabilityProvider, "provider");
    let computer = trigger(&session, WorkKind::ComputerAction, "computer");
    assert!(provider.binding.is_none() && computer.binding.is_none());
    assert!(provider.is_current(&session));
    assert!(computer.is_current(&session));
    assert!(provider.is_current(&newer_input));
    assert!(!provider.is_current(&new_chain));

    let mut child = PersistedAgentSession::subagent_for_test(
        "child",
        "owner",
        "",
        "conversation",
        &[crate::dynamic_run::AgentInputTarget::fixed("d1".into())],
    );
    child.chain_id = "mailbox-turn".into();
    let child_command = trigger(&child, WorkKind::AgentExec, "child");
    assert!(child_command.binding.is_none());
    assert!(child_command.is_current(&child));
}

#[test]
fn a_main_stop_marks_the_session_until_an_owner_input_clears_it() {
    let mut session = personal();
    assert!(session.stopped_at.is_none());
    stop::stop_main_session(&mut session, "2026-12-01T00:00:01Z").unwrap();
    assert!(session.main_stopped);
    assert!(session.stopped_at.is_some());
    // The mark survives a JSON round trip; a fresh session omits it.
    let decoded: PersistedAgentSession =
        serde_json::from_str(&serde_json::to_string(&session).unwrap()).unwrap();
    assert_eq!(decoded.stopped_at, session.stopped_at);
    assert!(
        !serde_json::to_string(&personal())
            .unwrap()
            .contains("stopped_at")
    );
    session.clear_stop_mark();
    assert!(session.stopped_at.is_none());

    // A subagent stop does not mark its main conversation's stop.
    let mut child = PersistedAgentSession::subagent_for_test(
        "child",
        "owner",
        "d1",
        "conversation",
        &[crate::dynamic_run::AgentInputTarget::fixed("d1".into())],
    );
    stop::stop_subagent_session(&mut child, "2026-12-01T00:00:01Z").unwrap();
    assert!(child.stopped_at.is_none());
}

#[test]
fn native_waits_cover_decisions_approvals_releases_and_subagent_waits() {
    let session = personal();
    assert!(!session.has_native_wait());

    let mut paused = session.clone();
    paused.terminal_permission_request_id = Some("request".into());
    assert!(paused.has_native_wait());
    let mut decision = session.clone();
    decision.decision_pause = Some(crate::proposal_review::DecisionPause {
        kind: crate::proposal_review::DecisionKind::Directory,
        id: "dir".into(),
        turn_id: "turn".into(),
        call_id: "call".into(),
        input_revision: 1,
        requested_at_unix_ms: 1,
    });
    assert!(decision.has_native_wait());
    let mut awaiting = session.clone();
    awaiting.awaiting_permission = Some(Box::default());
    assert!(awaiting.has_native_wait());

    // A released call waits while it is open; closed, it holds nothing.
    let mut released = session.clone();
    released
        .conversation
        .push(crate::chat::ChatMessage::agent_tool_calls(
            "step",
            "",
            vec![crate::chat::ToolCallRef {
                id: "released".into(),
                name: "exec_command".into(),
                arguments_json: "{}".into(),
            }],
        ));
    released.released_permission_call = Some(Box::new(AwaitingPermission {
        tool_call_id: "released".into(),
        request_id: "request".into(),
        ..Default::default()
    }));
    assert!(released.has_native_wait());
    released
        .conversation
        .push(crate::chat::ChatMessage::tool_result(
            "done", "released", "ok",
        ));
    assert!(!released.has_native_wait());

    let mut pending = session.clone();
    pending
        .permission_requests
        .push(crate::dynamic_run::PermissionRequest {
            schema_version: crate::dynamic_run::PERMISSION_REQUEST_SCHEMA_VERSION,
            request_id: "request".into(),
            input_revision: 1,
            state: crate::dynamic_run::PermissionRequestState::Pending,
            items: vec![],
            created_at: "2026-12-01T00:00:00Z".into(),
            input_source: None,
            group: None,
        });
    assert!(pending.has_native_wait());
    // A request of an earlier input no longer waits.
    pending.input_revision = 2;
    assert!(!pending.has_native_wait());

    let wait = crate::subagent::wait::SubAgentWait {
        wait_id: "wait".into(),
        tool_call_id: "call".into(),
        result_message_id: "result".into(),
        target: crate::subagent::wait::WaitTarget::Updates { task_ids: vec![] },
    };
    let mut main_wait = session.clone();
    main_wait.subagent_wait = Some(wait.clone());
    assert!(main_wait.has_native_wait());
    // A subagent waiting for its device is not a native wait of its own.
    let mut child = PersistedAgentSession::subagent_for_test(
        "child",
        "owner",
        "",
        "conversation",
        &[crate::dynamic_run::AgentInputTarget::fixed("d1".into())],
    );
    child.subagent_wait = Some(wait);
    assert!(!child.has_native_wait());
}

#[test]
fn only_a_running_service_awaits_no_work() {
    let service = ActionIdentity::agent_exec(1, "service", "service-generation");
    let command = ActionIdentity::agent_exec(2, "command", "command-generation");
    assert!(!ExecutionState::None.awaits_work());
    let mut state = ExecutionState::Executing {
        action: service.clone(),
        run_mode: ExecRunMode::Background,
    };
    assert!(!state.awaits_work());
    assert!(!state.running_awaited());
    assert!(state.is_running());
    state.insert(ExecutionState::Executing {
        action: command,
        run_mode: ExecRunMode::Foreground,
    });
    assert!(state.awaits_work());
    assert!(state.running_awaited());
    let unknown = ExecutionState::OutcomeUnknown {
        action: service.clone(),
        placeholder_message_id: "placeholder".into(),
        since: "now".into(),
    };
    assert!(unknown.awaits_work());
    assert!(!unknown.running_awaited());
    let interrupted = ExecutionState::from_states(vec![
        ExecutionState::Executing {
            action: service,
            run_mode: ExecRunMode::Background,
        },
        ExecutionState::Interrupted {
            since: "now".into(),
        },
    ]);
    assert!(interrupted.awaits_work());
}
