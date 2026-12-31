use super::*;

#[test]
fn queued_receipts_show_only_owner_text() {
    let owner = serde_json::json!({
        "ask": { "question": "Check the disk", "client_message_id": "m1" },
        "device_id": "",
        "targets": [],
    });
    assert_eq!(
        owner_question(&owner.to_string()).unwrap().as_deref(),
        Some("Check the disk")
    );
    let subscription = serde_json::json!({
        "issue_source": { "request_id": "issue-1", "anything": ["kept opaque"] },
        "ask": { "question": "Generated requirement" },
    });
    assert_eq!(owner_question(&subscription.to_string()).unwrap(), None);
    assert!(owner_question("{}").is_err());
}

/// A released call holds the input slot only while its turn runs: once the turn
/// settles, even as failed, queued input may start.
#[test]
fn a_failed_turn_no_longer_holds_the_input_slot_for_its_released_call() {
    let scope = desk_agent_protocol::AgentScope {
        granted: vec![],
        expires_at: None,
        policy_name: None,
    };
    let mut session = PersistedAgentSession::new("root", "owner", "", 1, scope, "now");
    session
        .begin_turn(
            "turn-1",
            None,
            None,
            1,
            session.scope_snapshot.clone(),
            "now",
        )
        .unwrap();
    session.released_permission_call =
        Some(Box::new(desk_diagnose_core::session::AwaitingPermission {
            tool_call_id: "call-1".into(),
            request_id: "request-1".into(),
            ..Default::default()
        }));
    assert!(holds_input_slot(&session));
    session.finish_turn(desk_diagnose_core::session::TurnState::Failed, "now");
    assert!(!holds_input_slot(&session));
}

/// A released step holds the input slot while any of its calls is still open,
/// not only its released call.
#[test]
fn released_pending_calls_hold_the_input_slot() {
    use desk_diagnose_core::chat::{ChatMessage, ToolCallRef};
    let scope = desk_agent_protocol::AgentScope {
        granted: vec![],
        expires_at: None,
        policy_name: None,
    };
    let mut session = PersistedAgentSession::new("root", "owner", "", 1, scope, "now");
    let call = |id: &str| ToolCallRef {
        id: id.into(),
        name: "desktop_capture_screen".into(),
        arguments_json: "{}".into(),
    };
    session
        .conversation
        .push(ChatMessage::agent_tool_calls_with_replay(
            "step",
            "",
            vec![call("held"), call("next")],
            desk_diagnose_core::replay::ReplayDisposition::legacy_unknown(),
        ));
    session
        .conversation
        .push(ChatMessage::tool_result("held-result", "held", "done"));
    session.released_permission_call =
        Some(Box::new(desk_diagnose_core::session::AwaitingPermission {
            tool_call_id: "held".into(),
            request_id: "request-1".into(),
            issuing_message_id: "step".into(),
            pending_call_ids: vec!["next".into()],
            ..Default::default()
        }));
    assert!(holds_input_slot(&session));
    session
        .conversation
        .push(ChatMessage::tool_result("next-result", "next", "done"));
    assert!(!holds_input_slot(&session));
}

/// A running command does not hold new owner input back, in the background
/// or the foreground, alone or beside another; a command whose outcome became
/// unknown does.
#[test]
fn only_unknown_commands_hold_the_input_slot() {
    use desk_agent_protocol::exec::ExecRunMode;
    use desk_diagnose_core::session::{ActionIdentity, ExecutionState};
    let scope = desk_agent_protocol::AgentScope {
        granted: vec![],
        expires_at: None,
        policy_name: None,
    };
    let mut session = PersistedAgentSession::new("root", "owner", "", 1, scope, "now");
    session.input_revision = 1;
    let service = ActionIdentity::agent_exec(1, "service", "service-generation");
    let command = ActionIdentity::agent_exec(2, "command", "command-generation");
    session.execution_state = ExecutionState::Executing {
        action: service.clone(),
        run_mode: ExecRunMode::Background,
    };
    assert!(!holds_input_slot(&session));
    session.execution_state.insert(ExecutionState::Executing {
        action: command.clone(),
        run_mode: ExecRunMode::Foreground,
    });
    assert!(!holds_input_slot(&session));
    session.execution_state = ExecutionState::Executing {
        action: command,
        run_mode: ExecRunMode::Foreground,
    };
    assert!(!holds_input_slot(&session));
    session
        .execution_state
        .insert(ExecutionState::OutcomeUnknown {
            action: service,
            placeholder_message_id: "placeholder".into(),
            since: "now".into(),
        });
    assert!(holds_input_slot(&session));
}

/// A scheduled binding holds owner input and a goal start until its
/// settlement releases it, also after the run's turn saved its final answer.
#[test]
fn a_scheduled_binding_holds_owner_input_and_goal_starts() {
    let scope = desk_agent_protocol::AgentScope {
        granted: vec![],
        expires_at: None,
        policy_name: None,
    };
    let mut session = PersistedAgentSession::new("root", "owner", "", 1, scope, "now");
    session.input_revision = 1;
    assert!(!holds_input_slot(&session));
    assert!(require_goal_input_slot(&session).is_ok());
    session.scheduled_request = Some(Box::new(
        desk_diagnose_core::ai_agent::scheduled_retrieval::ScheduledRequestBinding {
            schedule_id: "schedule".into(),
            run_id: "run".into(),
            execution_target: desk_diagnose_core::dynamic_run::AgentInputTarget::fixed("d1".into()),
            original_read_context: None,
            recorded_at_unix_ms: 1,
        },
    ));
    assert!(holds_input_slot(&session));
    let refused = require_goal_input_slot(&session).unwrap_err();
    assert!(refused.retryable);
    assert_eq!(
        refused.kind,
        desk_agent_protocol::AgentErrorKind::SessionUnavailable
    );
}

#[test]
fn collaboration_checkpoint_enforces_binding_and_pending_review_guard() {
    use desk_agent_protocol::desktop_assistance::{
        CollaborationBinding, CollaborationBindingCheckpoint as Cp, EphemeralCollaborationFrameRef,
    };

    let binding = CollaborationBinding {
        owner_user_id: "owner-1".into(),
        device_id: "dev-1".into(),
        root_conversation_id: "root-1".into(),
        controller_connection_id: "ctrl-1".into(),
        connection_epoch: "ep-1".into(),
        device_connection_generation: 2,
        observation_id: "obs-1".into(),
        source_generation: 3,
        execution_generation: 4,
        mode_revision: 1,
        request_id: "req-1".into(),
    };
    let frame = EphemeralCollaborationFrameRef {
        frame_ref_id: "frame-1".into(),
        observation_id: "obs-1".into(),
        frame_seq: 7,
        width: 1280,
        height: 720,
        video_source_key: Some("display-0".into()),
        expires_at_unix_ms: 10_000,
        request_id: "req-1".into(),
    };

    for cp in [Cp::Admit, Cp::QueueActivate] {
        assert_eq!(
            verify_collaboration_checkpoint(
                cp,
                &binding,
                &binding,
                Some(&frame),
                Some(FrameReviewStatus::PendingReview),
                5_000
            ),
            Ok(())
        );
    }
    for cp in [
        Cp::ModelEgress,
        Cp::ToolDispatch,
        Cp::ApprovalResume,
        Cp::FinalDelivery,
    ] {
        assert_eq!(
            verify_collaboration_checkpoint(
                cp,
                &binding,
                &binding,
                Some(&frame),
                Some(FrameReviewStatus::PendingReview),
                5_000
            ),
            Err(CollaborationCheckError::FramePendingReview)
        );
        assert_eq!(
            verify_collaboration_checkpoint(
                cp,
                &binding,
                &binding,
                Some(&frame),
                Some(FrameReviewStatus::Approved),
                5_000
            ),
            Ok(())
        );
    }
    assert_eq!(
        verify_collaboration_checkpoint(
            Cp::ModelEgress,
            &binding,
            &binding,
            Some(&frame),
            Some(FrameReviewStatus::Blocked),
            5_000
        ),
        Err(CollaborationCheckError::FrameNotApproved)
    );
    assert_eq!(
        verify_collaboration_checkpoint(
            Cp::ModelEgress,
            &binding,
            &binding,
            Some(&frame),
            Some(FrameReviewStatus::Approved),
            10_000
        ),
        Err(CollaborationCheckError::FrameExpired)
    );
    let mut mismatched = binding.clone();
    mismatched.mode_revision = 2;
    assert_eq!(
        verify_collaboration_checkpoint(
            Cp::ToolDispatch,
            &mismatched,
            &binding,
            Some(&frame),
            Some(FrameReviewStatus::Approved),
            5_000
        ),
        Err(CollaborationCheckError::BindingMismatch(Cp::ToolDispatch))
    );
}
