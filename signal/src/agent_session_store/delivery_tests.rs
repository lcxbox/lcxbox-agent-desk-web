//! How a finished command joins a personal conversation: held back by a turn
//! or a wait, written for an input that has not started, continued for the
//! current owner request, and only written after a stop.
use super::*;
use desk_agent_protocol::exec::ExecRunMode;
use desk_diagnose_core::chat::{ChatMessage, ChatRole, ToolCallRef};
use desk_diagnose_core::session::{AwaitingPermission, ExecutionState};

const RUN: &str = "personal-run";

async fn store() -> SignalAgentSessionStore {
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    SignalAgentSessionStore::new(db)
}

fn action() -> ActionIdentity {
    ActionIdentity::agent_exec(7, "task-1", "generation-1")
}

/// A personal main conversation whose input 1 admitted devices `d1` and
/// `d2` and started a command on `d1` that still runs.
fn personal() -> PersistedAgentSession {
    let mut session = PersistedAgentSession::new(
        RUN,
        "1",
        "",
        desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
        AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-12-01T00:00:00Z",
    );
    session.surface = AgentSessionSurface::AiAgent;
    session.input_revision = 1;
    session.latest_input_seq = 1;
    session.handled_input_seq = 1;
    session.focus_epoch.input_revision = 1;
    session.capability_disclosure.focus_input_revision = 1;
    session.chain_id = "chain-a".into();
    session
        .bind_agent_request_targets(vec!["d1".into(), "d2".into()])
        .unwrap();
    session.conversation.push(ChatMessage::agent_tool_calls(
        "start",
        "",
        vec![ToolCallRef {
            id: "call-1".into(),
            name: "command_run".into(),
            arguments_json: "{}".into(),
        }],
    ));
    session
        .conversation
        .push(ChatMessage::background_task_running(
            "started",
            "call-1",
            "task-1",
            ExecRunMode::Foreground,
        ));
    session.execution_state = ExecutionState::Executing {
        action: action(),
        run_mode: ExecRunMode::Foreground,
    };
    session
}

/// The owner's next input B, admitted on `devices` and already claimed.
fn owner_input(session: &mut PersistedAgentSession, devices: &[&str], claimed: bool) {
    session.input_revision += 1;
    session.latest_input_seq += 1;
    session
        .bind_agent_request_targets(devices.iter().map(|device| device.to_string()).collect())
        .unwrap();
    session
        .begin_focus_epoch(session.input_revision, [])
        .unwrap();
    let mut message = ChatMessage::text("owner-b", ChatRole::User, "next request");
    if claimed {
        message.turn_id = Some("turn-b".into());
        session.handled_input_seq = session.latest_input_seq;
        session.chain_id = "turn-b".into();
    }
    session.conversation.push(message);
    session.clear_stop_mark();
}

async fn insert(
    store: &SignalAgentSessionStore,
    session: &PersistedAgentSession,
    lease_live: bool,
) {
    let now = desk_agent_data_store::datetime::utc_now();
    let five_minutes =
        desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_mins(5));
    let deadline = if lease_live {
        now + five_minutes
    } else {
        now - five_minutes
    };
    agent_session::Entity::delete_many()
        .exec(&store.db)
        .await
        .unwrap();
    agent_session::ActiveModel {
        conversation_id: Set(RUN.into()),
        actor_id: Set("1".into()),
        device_id: Set(String::new()),
        conversation_schema_version: Set(Some(i32::from(
            desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
        ))),
        state_json: Set(session.encode_json_for_storage().unwrap()),
        version: Set(0),
        lease_token: Set(session.lease_token as i64),
        lease_deadline: Set(Some(deadline)),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&store.db)
    .await
    .unwrap();
}

async fn stored(store: &SignalAgentSessionStore) -> PersistedAgentSession {
    let row = find(&store.db, RUN).await.unwrap().unwrap();
    serde_json::from_str(&row.state_json).unwrap()
}

/// The command's origin: dispatched by turn A under input 1 and the given
/// control revision.
fn origin(control_revision: u64, service: bool) -> CompletionInput {
    CompletionInput::Command {
        input_revision: 1,
        control_revision,
        service,
        device_id: "d1".into(),
        turn_id: "turn-a".into(),
    }
}

async fn deliver(store: &SignalAgentSessionStore, input: CompletionInput) -> EventAppend {
    store
        .deliver_work_completion_with_envelope(
            RUN,
            7,
            WorkKind::AgentExec,
            "event-1",
            "generation-1",
            "call-1",
            "task-1",
            "done",
            None,
            desk_diagnose_core::seam::ToolOutputFormat::Text,
            Default::default(),
            Some(input),
            &desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
        )
        .await
        .unwrap()
}

fn written(session: &PersistedAgentSession) -> bool {
    session
        .conversation
        .iter()
        .any(|message| message.message_id == "event-1")
}

/// A result arriving while B waits for approval is held back; once the wait
/// ended it joins the conversation and continues B, bound to B's revisions.
#[tokio::test]
async fn a_late_result_waits_for_the_newer_request_and_then_continues_it() {
    let store = store().await;
    let mut session = personal();
    let control = session.control_revision;
    owner_input(&mut session, &["d1"], true);
    session.awaiting_permission = Some(Box::new(AwaitingPermission {
        tool_call_id: "approval-call".into(),
        request_id: "approval".into(),
        ..Default::default()
    }));
    insert(&store, &session, false).await;
    assert_eq!(
        deliver(&store, origin(control, false)).await,
        EventAppend::Busy
    );
    let held = stored(&store).await;
    assert!(!written(&held));
    assert!(held.pending_auto_triggers.is_empty());

    session.awaiting_permission = None;
    insert(&store, &session, false).await;
    assert_eq!(
        deliver(&store, origin(control, false)).await,
        EventAppend::Appended
    );
    let saved = stored(&store).await;
    assert!(written(&saved));
    let [trigger] = saved.pending_auto_triggers.as_slice() else {
        panic!("one continuation")
    };
    assert_eq!(trigger.chain_id, "turn-b");
    assert_eq!(
        trigger.binding,
        Some(desk_diagnose_core::session::TriggerBinding {
            input_revision: 2,
            control_revision: control,
        })
    );
    assert!(trigger.is_current(&saved));
    // A replay of the same event is acknowledged without a second trigger.
    assert_eq!(
        deliver(&store, origin(control, false)).await,
        EventAppend::AlreadyPresent
    );
    assert_eq!(stored(&store).await.pending_auto_triggers.len(), 1);
}

/// B's own call waits for the owner's approval while A's result arrives:
/// held back while B awaits the decision, and still while the released call
/// runs; once B's call has its result, approved or refused, A's result is
/// written once after it and continues B. B's call keeps its single result.
#[tokio::test]
async fn a_late_result_waits_through_the_newer_requests_approval() {
    for approved in [true, false] {
        let store = store().await;
        let mut session = personal();
        let control = session.control_revision;
        owner_input(&mut session, &["d1"], true);
        session.conversation.push(
            ChatMessage::agent_tool_calls(
                "b-step",
                "",
                vec![ToolCallRef {
                    id: "b-call".into(),
                    name: "command_run".into(),
                    arguments_json: "{}".into(),
                }],
            )
            .with_turn_id("turn-b"),
        );
        let waiting = AwaitingPermission {
            tool_call_id: "b-call".into(),
            request_id: "approval".into(),
            ..Default::default()
        };
        session.awaiting_permission = Some(Box::new(waiting.clone()));
        insert(&store, &session, false).await;
        assert_eq!(
            deliver(&store, origin(control, false)).await,
            EventAppend::Busy,
            "approved: {approved}"
        );
        assert_eq!(stored(&store).await.conversation, session.conversation);

        // The owner decided; the released call has not answered yet.
        session.awaiting_permission = None;
        session.released_permission_call = Some(Box::new(waiting));
        insert(&store, &session, false).await;
        assert_eq!(
            deliver(&store, origin(control, false)).await,
            EventAppend::Busy
        );
        assert!(!written(&stored(&store).await));

        session.conversation.push(ChatMessage::tool_result(
            "b-result",
            "b-call",
            if approved {
                "b executed"
            } else {
                "not executed: the owner refused this call"
            },
        ));
        insert(&store, &session, false).await;
        assert_eq!(
            deliver(&store, origin(control, false)).await,
            EventAppend::Appended
        );
        let saved = stored(&store).await;
        let position = |id: &str| {
            saved
                .conversation
                .iter()
                .position(|message| message.message_id == id)
                .unwrap()
        };
        assert!(position("b-result") < position("event-1"));
        assert_eq!(
            saved
                .conversation
                .iter()
                .filter(|message| message.tool_call_id.as_deref() == Some("b-call"))
                .count(),
            1
        );
        assert_eq!(
            saved
                .conversation
                .iter()
                .filter(|message| message.message_id == "event-1")
                .count(),
            1
        );
        let [trigger] = saved.pending_auto_triggers.as_slice() else {
            panic!("one continuation")
        };
        assert!(trigger.is_current(&saved));
    }
}

/// With automatic follow-up off the same delivery only writes the result.
#[tokio::test]
async fn with_automatic_follow_up_off_the_result_is_only_written() {
    let store = store().await;
    crate::automation_policy::set_auto_trigger_for_test(&store.db, false).await;
    let mut session = personal();
    let control = session.control_revision;
    owner_input(&mut session, &["d1"], true);
    insert(&store, &session, false).await;
    assert_eq!(
        deliver(&store, origin(control, false)).await,
        EventAppend::Appended
    );
    let saved = stored(&store).await;
    assert!(written(&saved));
    assert!(saved.pending_auto_triggers.is_empty());
    assert!(!saved.execution_state.contains(&action()));
}

/// B is admitted but its first turn has not started: the result is written
/// for that turn to see, without a continuation on the old chain.
#[tokio::test]
async fn an_unclaimed_newer_input_sees_the_result_without_a_continuation() {
    let store = store().await;
    let mut session = personal();
    let control = session.control_revision;
    owner_input(&mut session, &["d1"], false);
    insert(&store, &session, false).await;
    assert_eq!(
        deliver(&store, origin(control, false)).await,
        EventAppend::Appended
    );
    let saved = stored(&store).await;
    assert!(written(&saved));
    assert!(saved.pending_auto_triggers.is_empty());
}

#[tokio::test]
async fn owner_turn_failure_settles_only_its_deliveries_and_rolls_back_atomically() {
    use crate::{agent_exec_store::SignalAgentExecStore, entity::agent_action_item};
    let store = store().await;
    let now = desk_agent_data_store::datetime::utc_now();
    let mut session = personal();
    insert(&store, &session, false).await;
    assert_eq!(
        deliver(&store, origin(session.control_revision, false)).await,
        EventAppend::Appended
    );
    session = stored(&store).await;
    let command = agent_exec_task::ActiveModel {
        id: Set(7),
        exec_request_id: Set("task-1".into()),
        execution_generation: Set("generation-1".into()),
        conversation_id: Set(RUN.into()),
        tool_call_id: Set("call-1".into()),
        target_connection_id: Set("host".into()),
        target_device_id: Set("d1".into()),
        status: Set("done".into()),
        event_id: Set("event-1".into()),
        result_text: Set(Some("done".into())),
        delivery_state: Set("published".into()),
        run_mode: Set("foreground".into()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&store.db)
    .await
    .unwrap();
    for event in ["action", "unrelated"] {
        let action = agent_action_item::ActiveModel {
            kind: Set("computer_action".into()),
            action_request_id: Set(event.into()),
            conversation_id: Set(RUN.into()),
            turn_id: Set("turn-a".into()),
            tool_call_id: Set(event.into()),
            actor_id: Set("1".into()),
            target_device_id: Set("d1".into()),
            status: Set("done".into()),
            attempt: Set(1),
            execution_id: Set(Some(event.into())),
            draft_hash: Set(event.into()),
            policy_revision: Set(1),
            is_side_effecting: Set(false),
            payload_json: Set("{}".into()),
            payload_schema_version: Set(1),
            result_json: Set(Some("{}".into())),
            completion_event_id: Set(event.into()),
            completion_delivery_state: Set("pending".into()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&store.db)
        .await
        .unwrap();
        session
            .conversation
            .push(ChatMessage::tool_result(event, event, "done"));
        session.add_pending_auto_trigger(PendingAutoTrigger {
            work_id: action.id,
            kind: WorkKind::ComputerAction,
            execution_id: event.into(),
            tool_call_id: event.into(),
            event_id: event.into(),
            chain_id: if event == "unrelated" {
                "older".into()
            } else {
                session.chain_id.clone()
            },
            since: now.to_rfc3339(),
            binding: None,
        });
    }
    owner_input(&mut session, &["d1"], false);
    insert(&store, &session, false).await;
    let prior = session.pending_auto_triggers.clone();
    assert_eq!(prior.len(), 3);
    SignalAgentExecStore::new(store.db.clone())
        .publish_once()
        .await
        .unwrap();
    assert_eq!(stored(&store).await.pending_auto_triggers, prior);
    session
        .pending_auto_triggers
        .retain(|trigger| trigger.event_id == "unrelated");
    for commit in [false, true] {
        let txn = crate::db::begin_write(&store.db, agent_session::Entity)
            .await
            .unwrap();
        SignalAgentSessionStore::settle_owner_turn_completions(&txn, &session, &prior)
            .await
            .unwrap();
        if commit {
            txn.commit().await.unwrap();
        } else {
            txn.rollback().await.unwrap();
        }
        let saved = agent_exec_task::Entity::find_by_id(command.id)
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            saved.delivery_state,
            if commit { "consumed" } else { "published" }
        );
        assert_eq!(saved.result_text, command.result_text);
        let actions = agent_action_item::Entity::find()
            .all(&store.db)
            .await
            .unwrap();
        assert_eq!(actions.len(), 2);
        for action in actions {
            let settled = commit && action.completion_event_id == "action";
            assert_eq!(
                action.completion_delivery_state,
                if settled { "consumed" } else { "pending" }
            );
            assert_eq!(action.result_json.as_deref(), Some("{}"));
        }
    }
}

/// B no longer admits the command's device: written, not continued.
#[tokio::test]
async fn a_newer_request_without_the_device_only_sees_the_result() {
    let store = store().await;
    let mut session = personal();
    let control = session.control_revision;
    owner_input(&mut session, &["d2"], true);
    insert(&store, &session, false).await;
    assert_eq!(
        deliver(&store, origin(control, false)).await,
        EventAppend::Appended
    );
    let saved = stored(&store).await;
    assert!(written(&saved));
    assert!(saved.pending_auto_triggers.is_empty());
}

/// After a stop a service's exit is only written, also after a queue resume;
/// once the owner sent a new request it continues that request. An ordinary
/// command's result after the stop is only archived.
#[tokio::test]
async fn a_service_after_a_stop_continues_only_a_later_owner_request() {
    let store = store().await;
    let mut session = personal();
    let control = session.control_revision;
    desk_diagnose_core::session::stop::stop_main_session(&mut session, "2026-12-01T00:00:30Z")
        .unwrap();
    session.execution_state = ExecutionState::Executing {
        action: action(),
        run_mode: ExecRunMode::Background,
    };
    insert(&store, &session, false).await;
    assert_eq!(
        deliver(&store, origin(control, true)).await,
        EventAppend::Appended
    );
    let saved = stored(&store).await;
    assert!(written(&saved) && saved.pending_auto_triggers.is_empty());

    let mut resumed = session.clone();
    let stopped_revision = resumed.control_revision;
    assert!(
        desk_agent_data_store::main_request::resume_queue_control(
            &mut resumed,
            stopped_revision,
            "2026-12-01T00:00:40Z",
        )
        .unwrap()
    );
    assert!(resumed.stopped_at.is_some());
    insert(&store, &resumed, false).await;
    assert_eq!(
        deliver(&store, origin(control, true)).await,
        EventAppend::Appended
    );
    let saved = stored(&store).await;
    assert!(written(&saved) && saved.pending_auto_triggers.is_empty());

    let mut asked = resumed.clone();
    owner_input(&mut asked, &["d1"], true);
    insert(&store, &asked, false).await;
    assert_eq!(
        deliver(&store, origin(control, true)).await,
        EventAppend::Appended
    );
    let saved = stored(&store).await;
    assert!(written(&saved));
    assert_eq!(saved.pending_auto_triggers.len(), 1);
    assert!(saved.pending_auto_triggers[0].is_current(&saved));

    // An ordinary command stopped with the conversation is archived.
    let mut command = session.clone();
    command.execution_state = ExecutionState::Executing {
        action: action(),
        run_mode: ExecRunMode::Foreground,
    };
    insert(&store, &command, false).await;
    assert_eq!(
        deliver(&store, origin(control, false)).await,
        EventAppend::Appended
    );
    let saved = stored(&store).await;
    assert!(!written(&saved));
    assert!(matches!(saved.execution_state, ExecutionState::None));
    assert!(saved.pending_auto_triggers.is_empty());
}

/// An expired turn that left a tool group open holds the result back until
/// orphan recovery closes the group; without an open group it is written.
#[tokio::test]
async fn an_expired_turn_with_an_open_group_holds_the_result() {
    let store = store().await;
    let mut session = personal();
    let control = session.control_revision;
    session
        .begin_turn(
            "turn-b",
            None,
            None,
            session.policy_revision,
            session.scope_snapshot.clone(),
            "2026-12-01T00:00:10Z",
        )
        .unwrap();
    session.conversation.push(ChatMessage::agent_tool_calls(
        "waiting",
        "",
        vec![ToolCallRef {
            id: "wait-call".into(),
            name: "background_wait_task".into(),
            arguments_json: "{}".into(),
        }],
    ));
    insert(&store, &session, false).await;
    assert_eq!(
        deliver(&store, origin(control, false)).await,
        EventAppend::Busy
    );
    assert!(!written(&stored(&store).await));

    session.conversation.push(ChatMessage::tool_result(
        "waited",
        "wait-call",
        "still running",
    ));
    insert(&store, &session, false).await;
    assert_eq!(
        deliver(&store, origin(control, false)).await,
        EventAppend::Appended
    );
}

/// The stop call that observed the terminal result holds it: the publisher's
/// replay is acknowledged without a write or a continuation.
#[tokio::test]
async fn a_result_recorded_on_its_stop_call_is_acknowledged() {
    let store = store().await;
    let mut session = personal();
    let control = session.control_revision;
    session.execution_state = ExecutionState::None;
    session.conversation.push(ChatMessage::agent_tool_calls(
        "stop",
        "",
        vec![ToolCallRef {
            id: "stop-call".into(),
            name: desk_agent_protocol::tool_names::COMMAND_STOP.into(),
            arguments_json: r#"{"background_task_id":"task-1"}"#.into(),
        }],
    ));
    session
        .conversation
        .push(ChatMessage::tool_result("event-1", "stop-call", "done"));
    insert(&store, &session, false).await;
    let before = stored(&store).await;
    assert_eq!(
        deliver(&store, origin(control, false)).await,
        EventAppend::AlreadyPresent
    );
    assert_eq!(stored(&store).await, before);
}

/// A first write that finds no valid destination is an error, never an
/// acknowledgement, so the result stays pending.
#[tokio::test]
async fn a_missing_unknown_placeholder_keeps_the_result_pending() {
    let store = store().await;
    let mut session = personal();
    let control = session.control_revision;
    session.execution_state = ExecutionState::OutcomeUnknown {
        action: action(),
        placeholder_message_id: "missing-placeholder".into(),
        since: "2026-12-01T00:00:20Z".into(),
    };
    insert(&store, &session, false).await;
    assert!(
        store
            .deliver_work_completion_with_envelope(
                RUN,
                7,
                WorkKind::AgentExec,
                "event-1",
                "generation-1",
                "call-1",
                "task-1",
                "done",
                None,
                desk_diagnose_core::seam::ToolOutputFormat::Text,
                Default::default(),
                Some(origin(control, false)),
                "2026-12-01T00:01:00Z",
            )
            .await
            .is_err()
    );
    assert!(!written(&stored(&store).await));
}

/// Bind a roster to the conversation and admit its members, then queue a
/// current command continuation for a result of a command on `device`.
async fn roster_continuation(
    store: &SignalAgentSessionStore,
    device: &str,
) -> PersistedAgentSession {
    desk_agent_data_store::device_roster::replace(
        &store.db,
        "1",
        RUN,
        0,
        vec!["d1".into(), "d2".into()],
    )
    .await
    .unwrap();
    let mut session = personal();
    session.execution_state = ExecutionState::None;
    session.input_revision = 2;
    session.latest_input_seq = 2;
    session.handled_input_seq = 2;
    session
        .bind_agent_input_targets(&[
            desk_diagnose_core::dynamic_run::AgentInputTarget {
                reference: "d1".into(),
                device_id: "d1".into(),
                member_generation: Some(1),
            },
            desk_diagnose_core::dynamic_run::AgentInputTarget {
                reference: "d2".into(),
                device_id: "d2".into(),
                member_generation: Some(1),
            },
        ])
        .unwrap();
    session.begin_focus_epoch(2, []).unwrap();
    session.conversation.push(ChatMessage::untrusted_output(
        "event-1", "call-1", "task-1", "done",
    ));
    session.add_pending_auto_trigger(desk_diagnose_core::session::PendingWorkTrigger {
        work_id: 7,
        kind: WorkKind::AgentExec,
        execution_id: "generation-1".into(),
        tool_call_id: "call-1".into(),
        event_id: "event-1".into(),
        chain_id: session.chain_id.clone(),
        since: "2026-12-01T00:01:00Z".into(),
        binding: desk_diagnose_core::session::TriggerBinding::for_session(
            &session,
            WorkKind::AgentExec,
        ),
    });
    crate::agent_exec_store::SignalAgentExecStore::new(store.db.clone())
        .create(
            "task-1",
            "generation-1",
            RUN,
            "call-1",
            "edge-a",
            device,
            desk_agent_data_store::datetime::utc_now(),
        )
        .await
        .unwrap();
    insert(store, &session, false).await;
    session
}

async fn claim_continuation(
    store: &SignalAgentSessionStore,
) -> Result<PersistedAgentSession, ClaimError> {
    SignalAgentSessionStore::new(store.db.clone())
        .with_client_metadata(None, AgentSessionSurface::AiAgent)
        .with_expected_input_revision(2)
        .with_work_event("event-1".into())
        .claim_turn(ClaimTurnParams {
            conversation_id: RUN.into(),
            actor_id: "1".into(),
            device_id: String::new(),
            policy_revision: desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
            current_pdp_scope: AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            turn_id: "continuation".into(),
            request_id: None,
            connection_id: None,
            trigger_origin: desk_diagnose_core::session::TriggerOrigin::WorkContinuation,
            now: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
        })
        .await
}

/// The device of the continued result left the conversation's devices and
/// came back after the result was selected: the claim retires only that
/// event and keeps the result; the device's current member continues.
#[tokio::test]
async fn a_continuation_claims_only_while_its_device_is_a_current_member() {
    let store = store().await;
    roster_continuation(&store, "d2").await;
    // Removed and added again: a new membership generation.
    desk_agent_data_store::device_roster::replace(&store.db, "1", RUN, 1, vec!["d1".into()])
        .await
        .unwrap();
    desk_agent_data_store::device_roster::replace(
        &store.db,
        "1",
        RUN,
        2,
        vec!["d1".into(), "d2".into()],
    )
    .await
    .unwrap();
    assert!(matches!(
        claim_continuation(&store).await,
        Err(ClaimError::Busy)
    ));
    let saved = stored(&store).await;
    assert!(saved.pending_auto_triggers.is_empty());
    assert!(written(&saved));
    assert!(!saved.turn_state.is_active());
    assert!(!desk_agent_data_store::main_request::holds_input_slot(
        &saved
    ));

    // A continuation of a command on a current member claims its turn.
    let store = self::store().await;
    roster_continuation(&store, "d1").await;
    let claimed = claim_continuation(&store).await.unwrap();
    assert!(claimed.turn_state.is_active());
    assert_eq!(claimed.automation_turns_used, 1);
}

/// A subagent's continuation follows the turn that dispatched the command,
/// not the chain current when the result arrives.
#[tokio::test]
async fn a_subagent_continuation_follows_the_dispatching_turn() {
    let store = store().await;
    let mut child = PersistedAgentSession::subagent_for_test(
        RUN,
        "1",
        "",
        "root",
        &[desk_diagnose_core::dynamic_run::AgentInputTarget::fixed(
            "d1".into(),
        )],
    );
    child.chain_id = "later-mailbox-turn".into();
    child.execution_state = ExecutionState::Executing {
        action: action(),
        run_mode: ExecRunMode::Foreground,
    };
    child.conversation.push(ChatMessage::agent_tool_calls(
        "start",
        "",
        vec![ToolCallRef {
            id: "call-1".into(),
            name: "command_run".into(),
            arguments_json: "{}".into(),
        }],
    ));
    child
        .conversation
        .push(ChatMessage::background_task_running(
            "started",
            "call-1",
            "task-1",
            ExecRunMode::Foreground,
        ));
    insert(&store, &child, false).await;
    let control = child.control_revision;
    assert_eq!(
        deliver(&store, origin(control, false)).await,
        EventAppend::Appended
    );
    let saved = stored(&store).await;
    let [trigger] = saved.pending_auto_triggers.as_slice() else {
        panic!("one interpretation trigger")
    };
    assert_eq!(trigger.chain_id, "turn-a");
    assert!(trigger.binding.is_none());
}

/// Turn B loses its executor with `read_task_output` and `stop_task` calls
/// on A's still running command open: before the stop intent was written,
/// after it, and after both results were saved. The ordinary recovery keeps
/// saved results, closes an open read as unavailable and an open stop by the
/// stop intent of A's own task row, never runs a tool again and leaves A's
/// command running.
#[tokio::test]
async fn an_orphaned_turn_closes_its_task_tools_from_the_original_task_row() {
    use desk_diagnose_core::session::task_control_recovery::{
        RECOVERED_READ_UNAVAILABLE, RECOVERED_STOP_NOT_RECORDED,
    };
    for case in ["before_intent", "after_intent", "after_result"] {
        let store = store().await;
        let exec = crate::agent_exec_store::SignalAgentExecStore::new(store.db.clone());
        let task = exec
            .create(
                "task-1",
                "generation-1",
                RUN,
                "call-1",
                "host",
                "d1",
                desk_agent_data_store::datetime::utc_now(),
            )
            .await
            .unwrap();
        if case != "before_intent" {
            let mut stopped: agent_exec_task::ActiveModel = task.into();
            stopped.cancel_requested_at = Set(Some(desk_agent_data_store::datetime::utc_now()));
            stopped.cancel_requested_by = Set(Some("1".into()));
            stopped.update(&store.db).await.unwrap();
        }
        let row = agent_exec_task::Entity::find()
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        let mut session = personal();
        owner_input(&mut session, &["d1"], true);
        session
            .begin_turn(
                "turn-b",
                None,
                None,
                session.policy_revision,
                session.scope_snapshot.clone(),
                "2026-12-01T00:00:10Z",
            )
            .unwrap();
        session.conversation.push(
            ChatMessage::agent_tool_calls(
                "task-tools",
                "",
                ["command_read_output", "command_stop"]
                    .into_iter()
                    .map(|name| ToolCallRef {
                        id: name.into(),
                        name: name.into(),
                        arguments_json: r#"{"background_task_id":"task-1"}"#.into(),
                    })
                    .collect(),
            )
            .with_turn_id("turn-b"),
        );
        if case == "after_result" {
            for call in ["command_read_output", "command_stop"] {
                session.conversation.push(ChatMessage::tool_result(
                    format!("{call}-saved"),
                    call,
                    "saved",
                ));
            }
        }
        insert(&store, &session, false).await;
        let lapsed = find(&store.db, RUN).await.unwrap().unwrap();
        assert!(
            store
                .settle_lapsed_session(&lapsed, desk_agent_data_store::datetime::utc_now())
                .await
                .unwrap(),
            "{case}"
        );
        let recovered = stored(&store).await;
        let result = |call: &str| -> Vec<String> {
            recovered
                .conversation
                .iter()
                .filter(|message| message.tool_call_id.as_deref() == Some(call))
                .map(|message| message.text.clone())
                .collect()
        };
        let (read, stop) = match case {
            "before_intent" => (
                RECOVERED_READ_UNAVAILABLE.to_owned(),
                RECOVERED_STOP_NOT_RECORDED.to_owned(),
            ),
            "after_intent" => (
                RECOVERED_READ_UNAVAILABLE.to_owned(),
                desk_diagnose_core::wait_tools::stop_requested_content("task-1"),
            ),
            _ => ("saved".to_owned(), "saved".to_owned()),
        };
        assert_eq!(result("command_read_output"), [read], "{case}");
        assert_eq!(result("command_stop"), [stop], "{case}");
        assert!(recovered.unclosed_tool_call_ids().is_empty());
        assert!(!recovered.turn_state.is_active());
        assert_eq!(
            recovered.execution_state,
            ExecutionState::Executing {
                action: action(),
                run_mode: ExecRunMode::Foreground,
            }
        );
        // The task row, including its stop intent, is untouched.
        assert_eq!(
            agent_exec_task::Entity::find()
                .one(&store.db)
                .await
                .unwrap()
                .unwrap(),
            row
        );
    }
}

#[tokio::test]
async fn lapsed_and_claim_takeover_preserve_or_interrupt_awaiting_and_close_released_unstarted() {
    use desk_agent_protocol::agent_event::ToolStatus;

    // 32a: pure expiry preserves valid awaiting_permission (requested before outer Idle save).
    let store = store().await;
    let mut waiting = personal();
    waiting.turn_state = TurnState::AwaitingApproval;
    waiting.current_turn_id = Some("turn-a".into());
    waiting.conversation.push(ChatMessage::agent_tool_calls(
        "assistant-wait",
        "",
        vec![ToolCallRef {
            id: "wait-call".into(),
            name: "desktop_inspect_ui".into(),
            arguments_json: "{}".into(),
        }],
    ));
    waiting.pause_for_permission(AwaitingPermission {
        tool_call_id: "wait-call".into(),
        request_id: "req-wait".into(),
        issuing_message_id: "assistant-wait".into(),
        ..Default::default()
    });
    insert(&store, &waiting, false).await;
    let lapsed = find(&store.db, RUN).await.unwrap().unwrap();
    assert!(
        store
            .settle_lapsed_session(&lapsed, desk_agent_data_store::datetime::utc_now())
            .await
            .unwrap()
    );
    let after_expiry = stored(&store).await;
    assert!(after_expiry.awaiting_permission.is_some());
    assert!(
        !after_expiry
            .conversation
            .iter()
            .any(|m| m.tool_call_id.as_deref() == Some("wait-call"))
    );

    // 32b: ordinary claim keeps awaiting_permission across recovery step, then begin_turn closes it.
    insert(&store, &waiting, false).await;
    let ai_store = SignalAgentSessionStore::new(store.db.clone())
        .with_client_metadata(None, AgentSessionSurface::AiAgent)
        .with_expected_input_revision(1);
    let row = find(&store.db, RUN).await.unwrap().unwrap();
    let claimed = ai_store
        .claim_existing(
            row,
            &ClaimTurnParams {
                conversation_id: RUN.into(),
                actor_id: "1".into(),
                device_id: String::new(),
                turn_id: "turn-new".into(),
                request_id: None,
                connection_id: None,
                policy_revision: desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
                current_pdp_scope: waiting.scope_snapshot.clone(),
                now: "2026-12-01T00:05:00Z".into(),
                trigger_origin: desk_diagnose_core::session::TriggerOrigin::User,
            },
            desk_agent_data_store::datetime::utc_now(),
        )
        .await
        .unwrap()
        .expect("claim succeeds on expired lease");
    assert!(claimed.awaiting_permission.is_none());
    let closed_wait = claimed
        .conversation
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("wait-call"))
        .unwrap();
    assert_eq!(closed_wait.tool_status, None);
    assert!(closed_wait.text.contains("not executed"));

    // 32d: both expiry and claim close unstarted released calls before recover_session while excluding dispatching & answered.
    let mut released_session = personal();
    released_session.turn_state = TurnState::Running;
    released_session.current_turn_id = Some("turn-r".into());
    released_session
        .conversation
        .push(ChatMessage::agent_tool_calls(
            "assistant-rel",
            "",
            vec![
                ToolCallRef {
                    id: "w1".into(),
                    name: "desktop_run_ui_actions".into(),
                    arguments_json: "{}".into(),
                },
                ToolCallRef {
                    id: "mid".into(),
                    name: "desktop_run_ui_actions".into(),
                    arguments_json: "{}".into(),
                },
                ToolCallRef {
                    id: "wait-unstarted".into(),
                    name: "desktop_inspect_ui".into(),
                    arguments_json: r#"{"wait":{"kind":"unique_match"}}"#.into(),
                },
            ],
        ));
    released_session
        .conversation
        .push(ChatMessage::tool_result("w1-res", "w1", "executed"));
    released_session.released_permission_call = Some(Box::new(AwaitingPermission {
        tool_call_id: "w1".into(),
        request_id: "req-r".into(),
        issuing_message_id: "assistant-rel".into(),
        pending_call_ids: vec!["mid".into(), "wait-unstarted".into()],
        dispatching: Some("mid".into()),
        ..Default::default()
    }));

    insert(&store, &released_session, false).await;
    let lapsed_rel = find(&store.db, RUN).await.unwrap().unwrap();
    assert!(
        store
            .settle_lapsed_session(&lapsed_rel, desk_agent_data_store::datetime::utc_now())
            .await
            .unwrap()
    );
    let after_rel_expiry = stored(&store).await;
    assert_eq!(
        after_rel_expiry
            .conversation
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("w1"))
            .unwrap()
            .text,
        "executed"
    );
    let unstarted_msg = after_rel_expiry
        .conversation
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("wait-unstarted"))
        .unwrap();
    assert_eq!(unstarted_msg.tool_status, Some(ToolStatus::Skipped));
    assert!(unstarted_msg.text.contains("not executed"));
    let mid_msg = after_rel_expiry
        .conversation
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("mid"))
        .unwrap();
    assert_eq!(mid_msg.tool_status, Some(ToolStatus::NotExecuted));
}
