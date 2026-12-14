use super::*;
use desk_diagnose_core::{
    chat::{ChatMessage, ToolCallRef},
    session::{AgentSessionSurface, TurnState},
};

/// A personal main conversation whose input 2 admitted devices `d1` and `d2`.
fn personal() -> PersistedAgentSession {
    let mut session = PersistedAgentSession::new(
        "conversation",
        "owner",
        "",
        1,
        desk_agent_protocol::AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-12-01T00:00:00Z",
    );
    session.surface = AgentSessionSurface::AiAgent;
    session.input_revision = 2;
    session
        .bind_agent_request_targets(vec!["d1".into(), "d2".into()])
        .unwrap();
    session
}

fn command<'a>(session: &PersistedAgentSession, device: &'a str) -> CompletionOrigin<'a> {
    CompletionOrigin {
        kind: WorkKind::AgentExec,
        service: false,
        input_revision: session.input_revision,
        control_revision: Some(session.control_revision),
        device_id: Some(device),
    }
}

fn service<'a>(session: &PersistedAgentSession, device: &'a str) -> CompletionOrigin<'a> {
    CompletionOrigin {
        service: true,
        ..command(session, device)
    }
}

/// The owner's newer input 3, admitted and claimed, on `devices`.
fn superseded(mut session: PersistedAgentSession, devices: &[&str]) -> PersistedAgentSession {
    session.input_revision = 3;
    session
        .bind_agent_request_targets(devices.iter().map(|device| device.to_string()).collect())
        .unwrap();
    session
}

fn open_call(session: &mut PersistedAgentSession) {
    session.conversation.push(ChatMessage::agent_tool_calls(
        "step",
        "",
        vec![ToolCallRef {
            id: "open".into(),
            name: "wait_for_task".into(),
            arguments_json: "{}".into(),
        }],
    ));
}

#[test]
fn an_active_turn_is_busy_while_it_owns_the_session_or_left_a_group_open() {
    let mut session = personal();
    let origin = command(&session, "d1");
    session.turn_state = TurnState::Running;
    assert_eq!(
        decide(&session, Some(origin), true),
        CompletionDelivery::Busy
    );
    // An expired lease with nothing open lets the result in.
    assert_eq!(
        decide(&session, Some(origin), false),
        CompletionDelivery::WriteAndContinue
    );
    // An expired lease over an open tool group waits for orphan recovery.
    open_call(&mut session);
    assert_eq!(
        decide(&session, Some(origin), false),
        CompletionDelivery::Busy
    );
    session.turn_state = TurnState::Idle;
    assert_ne!(
        decide(&session, Some(origin), false),
        CompletionDelivery::Busy
    );
}

/// Under a scheduled binding the run's own command result is written even
/// while the run waits; an owner service's result stays queued until the
/// binding is released; a command retired by a stop is archived.
#[test]
fn a_scheduled_binding_writes_its_commands_and_defers_owner_services() {
    let mut session = personal();
    session.awaiting_permission = Some(Box::default());
    let origin = command(&session, "d1");
    assert_eq!(
        decide(&session, Some(origin), false),
        CompletionDelivery::Busy
    );
    session.scheduled_request = Some(Box::new(
        desk_diagnose_core::ai_agent::scheduled_retrieval::ScheduledRequestBinding {
            schedule_id: "schedule".into(),
            run_id: "run".into(),
            execution_target: desk_diagnose_core::dynamic_run::AgentInputTarget::fixed("d1".into()),
            original_read_context: None,
            recorded_at_unix_ms: 1,
        },
    ));
    assert_eq!(
        decide(&session, Some(origin), false),
        CompletionDelivery::Write
    );
    assert_eq!(
        decide(&session, Some(service(&session, "d1")), false),
        CompletionDelivery::Busy
    );
    let mut retired = origin;
    retired.control_revision = Some(session.control_revision + 1);
    assert_eq!(
        decide(&session, Some(retired), false),
        CompletionDelivery::Archive
    );
    session.scheduled_request = None;
    session.awaiting_permission = None;
    assert_eq!(
        decide(&session, Some(service(&session, "d1")), false),
        CompletionDelivery::WriteAndContinue
    );
}

#[test]
fn an_owner_services_unknown_outcome_waits_for_a_binding_release() {
    let mut session = personal();
    assert!(!holds_back_unknown(&session, false, true));
    session.scheduled_request = Some(Box::new(
        desk_diagnose_core::ai_agent::scheduled_retrieval::ScheduledRequestBinding {
            schedule_id: "schedule".into(),
            run_id: "run".into(),
            execution_target: desk_diagnose_core::dynamic_run::AgentInputTarget::fixed("d1".into()),
            original_read_context: None,
            recorded_at_unix_ms: 1,
        },
    ));
    assert!(holds_back_unknown(&session, false, true));
    assert!(!holds_back_unknown(&session, false, false));
    open_call(&mut session);
    session.turn_state = TurnState::Running;
    assert!(holds_back_unknown(&session, true, false));
}

#[test]
fn a_native_wait_holds_the_result_back() {
    let session = personal();
    let origin = command(&session, "d1");
    let mut paused = session.clone();
    paused.terminal_permission_request_id = Some("request".into());
    assert_eq!(
        decide(&paused, Some(origin), false),
        CompletionDelivery::Busy
    );
    let mut waiting = session.clone();
    waiting.subagent_wait = Some(desk_diagnose_core::subagent::wait::SubAgentWait {
        wait_id: "wait".into(),
        tool_call_id: "call".into(),
        result_message_id: "result".into(),
        target: desk_diagnose_core::subagent::wait::WaitTarget::Updates { task_ids: vec![] },
    });
    assert_eq!(
        decide(&waiting, Some(origin), false),
        CompletionDelivery::Busy
    );
}

#[test]
fn after_a_stop_a_service_writes_and_a_command_is_archived() {
    let mut session = personal();
    let command = command(&session, "d1");
    let service = service(&session, "d1");
    desk_diagnose_core::session::stop::stop_main_session(&mut session, "2026-12-01T00:00:01Z")
        .unwrap();
    assert_eq!(
        decide(&session, Some(service), false),
        CompletionDelivery::Write
    );
    assert_eq!(
        decide(&session, Some(command), false),
        CompletionDelivery::Archive
    );

    // A queue resume keeps the mark: the service still only writes, and the
    // command's control revision is gone.
    session.main_stopped = false;
    session.control_revision += 1;
    assert_eq!(
        decide(&session, Some(service), false),
        CompletionDelivery::Write
    );
    assert_eq!(
        decide(&session, Some(command), false),
        CompletionDelivery::Archive
    );

    // After a new owner input clears the mark, the service continues it.
    let mut owner = superseded(session, &["d1"]);
    owner.clear_stop_mark();
    assert_eq!(
        decide(&owner, Some(service), false),
        CompletionDelivery::WriteAndContinue
    );
    assert_eq!(
        decide(&owner, Some(command), false),
        CompletionDelivery::Archive
    );
}

#[test]
fn the_same_input_continues_while_it_admits_the_device() {
    let session = personal();
    assert_eq!(
        decide(&session, Some(command(&session, "d1")), false),
        CompletionDelivery::WriteAndContinue
    );
    assert_eq!(
        decide(&session, Some(command(&session, "d9")), false),
        CompletionDelivery::Write
    );
    let provider = CompletionOrigin {
        kind: WorkKind::CapabilityProvider,
        service: false,
        input_revision: session.input_revision,
        control_revision: None,
        device_id: None,
    };
    assert_eq!(
        decide(&session, Some(provider), false),
        CompletionDelivery::WriteAndContinue
    );
    // A session without an agent origin keeps its existing continuation.
    assert_eq!(
        decide(&session, None, false),
        CompletionDelivery::WriteAndContinue
    );
}

#[test]
fn a_newer_request_continues_only_when_every_condition_holds() {
    let original = personal();
    let origin = command(&original, "d2");
    let session = superseded(original.clone(), &["d1", "d2"]);
    assert_eq!(
        decide(&session, Some(origin), false),
        CompletionDelivery::WriteAndContinue
    );
    assert_eq!(
        decide(&session, Some(service(&original, "d2")), false),
        CompletionDelivery::WriteAndContinue
    );

    // The newer request no longer admits the command's device.
    let narrower = superseded(original.clone(), &["d1"]);
    assert_eq!(
        decide(&narrower, Some(origin), false),
        CompletionDelivery::Write
    );

    // Provider results keep writing without a continuation.
    let provider = CompletionOrigin {
        kind: WorkKind::CapabilityProvider,
        control_revision: None,
        device_id: None,
        ..origin
    };
    assert_eq!(
        decide(&session, Some(provider), false),
        CompletionDelivery::Write
    );
    let computer = CompletionOrigin {
        kind: WorkKind::ComputerAction,
        ..origin
    };
    assert_eq!(
        decide(&session, Some(computer), false),
        CompletionDelivery::Write
    );

    // An external source gains nothing from its superseded request.
    let mut issue = session.clone();
    issue.agent_role = desk_diagnose_core::subagent::AgentRole::Coordinator {
        workbench_id: "workbench".into(),
        request_id: None,
        issue_source: Some(Box::new(
            desk_diagnose_core::issue_authority::IssueWorkSource::for_test(
                desk_agent_protocol::ai_agent::issue_subscription::IssueWorkKind::DeviceInvestigation,
            ),
        )),
    };
    assert_eq!(
        decide(&issue, Some(origin), false),
        CompletionDelivery::Write
    );

    // A device-bound conversation has no personal input to continue.
    let mut device_bound = superseded(original, &["d1", "d2"]);
    device_bound.device_id = "d2".into();
    assert_eq!(
        decide(&device_bound, Some(origin), false),
        CompletionDelivery::Write
    );
}

#[test]
fn an_admitted_input_that_has_not_started_sees_the_result_itself() {
    let original = personal();
    let origin = command(&original, "d1");
    let mut session = superseded(original, &["d1"]);
    session.latest_input_seq = 1;
    session
        .conversation
        .push(ChatMessage::text("owner-b", ChatRole::User, "next request"));
    assert_eq!(
        decide(&session, Some(origin), false),
        CompletionDelivery::Write
    );
    session.conversation.last_mut().unwrap().turn_id = Some("turn-b".into());
    assert_eq!(
        decide(&session, Some(origin), false),
        CompletionDelivery::WriteAndContinue
    );
}

#[test]
fn a_late_result_cannot_restart_a_failed_unclaimed_owner_turn() {
    let original = personal();
    let origin = command(&original, "d1");
    let mut session = superseded(original, &["d1"]);
    session.latest_input_seq = 2;
    session.handled_input_seq = 2;
    session
        .conversation
        .push(ChatMessage::text("owner-b", ChatRole::User, "failed"));
    session.finish_turn(TurnState::Failed, "failed");
    for source in [Some(origin), None] {
        assert_eq!(decide(&session, source, false), CompletionDelivery::Write);
    }
    session.conversation.last_mut().unwrap().turn_id = Some("turn-b".into());
    assert_eq!(
        decide(&session, Some(origin), false),
        CompletionDelivery::WriteAndContinue
    );
}

#[test]
fn a_subagent_result_continues_its_dispatching_turn() {
    let mut child = PersistedAgentSession::subagent_for_test(
        "child",
        "owner",
        "",
        "conversation",
        &[desk_diagnose_core::dynamic_run::AgentInputTarget::fixed(
            "d1".into(),
        )],
    );
    child.input_revision = 1;
    let origin = CompletionOrigin {
        kind: WorkKind::AgentExec,
        service: false,
        input_revision: 1,
        control_revision: Some(0),
        device_id: Some("d1"),
    };
    assert_eq!(
        decide(&child, Some(origin), false),
        CompletionDelivery::WriteAndContinue
    );
}

fn stop_call(id: &str, task: &str) -> ToolCallRef {
    ToolCallRef {
        id: id.into(),
        name: desk_diagnose_core::wait_tools::STOP_TASK_TOOL_NAME.into(),
        arguments_json: serde_json::json!({ "background_task_id": task }).to_string(),
    }
}

#[test]
fn a_result_is_delivered_on_its_call_or_on_a_stop_of_its_task() {
    let mut session = personal();
    session.conversation.push(ChatMessage::agent_tool_calls(
        "start",
        "",
        vec![ToolCallRef {
            id: "exec".into(),
            name: "exec_command".into(),
            arguments_json: "{}".into(),
        }],
    ));
    assert_eq!(
        delivered(&session, "event", "exec", "task", "output", None),
        Delivered::No
    );
    let mut on_call = session.clone();
    let mut result = ChatMessage::untrusted_output("event", "exec", "task", "output");
    result.set_label(None);
    on_call.conversation.push(result.clone());
    assert_eq!(
        delivered(&on_call, "event", "exec", "task", "output", None),
        Delivered::Yes
    );
    assert_eq!(
        delivered(&on_call, "event", "exec", "task", "other bytes", None),
        Delivered::Conflict
    );
    assert_eq!(
        delivered(&on_call, "event", "exec", "other-task", "output", None),
        Delivered::Conflict
    );

    // The stop call that observed the terminal result holds it.
    let mut on_stop = session.clone();
    on_stop.conversation.push(ChatMessage::agent_tool_calls(
        "stop",
        "",
        vec![stop_call("stop-call", "task")],
    ));
    on_stop
        .conversation
        .push(ChatMessage::tool_result("event", "stop-call", "output"));
    assert_eq!(
        delivered(&on_stop, "event", "exec", "task", "output", None),
        Delivered::Yes
    );
    // A stop of another task is not this result's position.
    let mut other_stop = session.clone();
    other_stop.conversation.push(ChatMessage::agent_tool_calls(
        "stop",
        "",
        vec![stop_call("stop-call", "another-task")],
    ));
    other_stop
        .conversation
        .push(ChatMessage::tool_result("event", "stop-call", "output"));
    assert_eq!(
        delivered(&other_stop, "event", "exec", "task", "output", None),
        Delivered::Conflict
    );
}
