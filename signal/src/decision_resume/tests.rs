use super::*;
use desk_agent_protocol::{
    AgentScope,
    ai_agent::owner_question::{OwnerAnswer, OwnerQuestionAction, OwnerQuestionResult},
};
use desk_diagnose_core::{
    chat::{ChatMessage, ToolCall},
    owner_question,
    session::{AgentSessionSurface, TriggerOrigin},
};
use sea_orm::{ActiveModelTrait, PaginatorTrait, Set};

#[tokio::test]
async fn owner_question_deadline_and_late_answer_commit_one_timeout_and_resume() {
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    let mut session = PersistedAgentSession::new(
        "goal-conversation",
        "1",
        "host",
        1,
        AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-11-14T00:00:00Z",
    );
    session.adopt_client_metadata(Some("client-goal"), AgentSessionSurface::AiAgent);
    session.begin_focus_epoch(1, Vec::<String>::new()).unwrap();
    session.input_revision = 1;
    session
        .begin_goal_segment("goal", "owner-goal", 1, 1, 1)
        .unwrap();
    session.trigger_origin = TriggerOrigin::GoalContinuation;
    session.current_turn_id = Some("goal-turn".into());
    let call = ToolCall {
        id: "goal-call".into(),
        name: desk_agent_protocol::tool_names::ASK_USER.into(),
        arguments_json: r#"{"questions":[{"question":"Which timezone?"}]}"#.into(),
    };
    session.conversation.push(
        ChatMessage::agent_tool_calls("issuer", "", vec![call.to_ref()]).with_turn_id("goal-turn"),
    );
    let wait_id = "goal-wait";
    session.decision_pause = Some(
        owner_question::publish(
            &mut session,
            &call,
            "issuer",
            wait_id.into(),
            1,
            Some(60_000),
            owner_question::parse(&call).unwrap(),
        )
        .unwrap(),
    );
    let now = desk_agent_data_store::datetime::utc_now();
    agent_session::ActiveModel {
        conversation_id: Set(session.conversation_id.clone()),
        actor_id: Set(session.actor_id.clone()),
        device_id: Set(session.device_id.clone()),
        conversation_schema_version: Set(Some(i32::from(
            desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
        ))),
        state_json: Set(session.encode_json_for_storage().unwrap()),
        version: Set(session.version),
        lease_token: Set(0),
        lease_deadline: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    desk_agent_data_store::owner_question::publish_on(&db, &session)
        .await
        .unwrap();
    use desk_agent_data_store::owner_question::due_on;
    assert!(due_on(&db, 60_000, 1).await.unwrap().is_empty());
    assert_eq!(due_on(&db, 60_001, 1).await.unwrap()[0].wait_id, wait_id);
    let late = OwnerQuestionAction::Answer {
        answers: vec![OwnerAnswer::Text {
            value: "discard this late answer".into(),
        }],
        secret_inputs: vec![],
    };
    let settle = |action| settle_question(&db, "1", "goal-conversation", wait_id, action);
    let (scanner, answer, touch) = tokio::join!(
        settle(None),
        settle(Some(("late", &late))),
        settle(Some((
            "late-interaction",
            &OwnerQuestionAction::Interact {}
        )))
    );
    assert_eq!(touch.unwrap(), "timed_out");
    assert_eq!(scanner.unwrap(), "timed_out");
    assert_eq!(answer.unwrap(), "timed_out");
    assert_eq!(settle(None).await.unwrap(), "timed_out");
    assert!(due_on(&db, i64::MAX, 1).await.unwrap().is_empty());
    let row = agent_session::Entity::find()
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.version, session.version + 1);
    assert!(!row.state_json.contains("discard this late answer"));
    let saved = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    assert_eq!(saved.conversation.len(), session.conversation.len() + 1);
    let result = saved.conversation.last().unwrap();
    assert_eq!(result.tool_call_id.as_deref(), Some("goal-call"));
    assert_eq!(result.turn_id.as_deref(), Some("goal-turn"));
    assert_eq!(
        serde_json::from_str::<OwnerQuestionResult>(&result.text).unwrap(),
        OwnerQuestionResult::timed_out()
    );
    assert_eq!(
        agent_decision_resume::Entity::find()
            .count(&db)
            .await
            .unwrap(),
        1
    );
    let resume = agent_decision_resume::Entity::find()
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resume.state, decision_resume::PENDING);
}

#[tokio::test]
async fn owner_question_deadline_scan_moves_past_unsettled_and_tied_deadlines() {
    use desk_agent_data_store::{
        entity::agent_owner_question as wait, owner_question::due_after_on,
    };
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    for (id, deadline) in [("b", 100), ("c", 101), ("a", 100)] {
        wait::ActiveModel {
            wait_id: Set(id.into()),
            conversation_id: Set(format!("conversation-{id}")),
            actor_id: Set("1".into()),
            deadline_ms: Set(Some(deadline)),
            status: Set("open".into()),
            client_request_id: Set(None),
        }
        .insert(&db)
        .await
        .unwrap();
    }
    let first = due_after_on(&db, 100, 1, None).await.unwrap();
    assert_eq!(first[0].wait_id, "a");
    // An inaccessible first row can remain open across scans.
    assert!(
        settle_question(&db, "1", "conversation-a", "a", None)
            .await
            .is_err()
    );
    let after_first = Some((100, first[0].wait_id.clone()));
    let next = due_after_on(&db, 100, 2, after_first.as_ref())
        .await
        .unwrap();
    assert_eq!(
        next.iter().map(|w| w.wait_id.as_str()).collect::<Vec<_>>(),
        ["b"]
    );
    let after_second = Some((100, next[0].wait_id.clone()));
    assert!(
        due_after_on(&db, 100, 2, after_second.as_ref())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        due_after_on(&db, 101, 2, after_second.as_ref())
            .await
            .unwrap()[0]
            .wait_id,
        "c"
    );
}

/// A device conversation paused on one owner question with a text and a
/// choice question.
async fn paused_question(db: &DatabaseConnection, conversation: &str, wait_id: &str) {
    let mut session = PersistedAgentSession::new(
        conversation,
        "1",
        "host",
        1,
        AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-12-01T00:00:00Z",
    );
    if conversation == "collaboration" {
        session.collaboration_root = Some(desk_diagnose_core::session::CollaborationRootMeta {
            device_id: "host".into(),
            execution_scope:
                desk_agent_protocol::desktop_assistance::CollaborationExecutionScope::ExplainOnly,
            mode_revision: 1,
            start_generation: 1,
            confirmed_no_review_id: None,
        });
    }
    session.adopt_client_metadata(Some("client-question"), AgentSessionSurface::AiAgent);
    session.begin_focus_epoch(1, Vec::<String>::new()).unwrap();
    session.input_revision = 1;
    session.current_turn_id = Some("question-turn".into());
    if conversation == "desktop-question" {
        use desk_agent_protocol::desktop_assistance::{CollaborationExecutionScope, DesktopInput};
        session.desktop = Some(DesktopInput {
            controller_connection_id: "controller".into(),
            connection_epoch: "epoch".into(),
            execution_scope: CollaborationExecutionScope::ExplainOnly,
            mode_revision: 3,
            control_revision: 2,
            frame_ref_id: Some("consumed-frame".into()),
            utterance_id: None,
        });
        session.record_step(Default::default());
    }
    let call = ToolCall {
        id: format!("{wait_id}-call"),
        name: desk_agent_protocol::tool_names::ASK_USER.into(),
        arguments_json: r#"{"questions":[{"question":"Which key?"},{"question":"Where?","options":["staging","production"]},{"question":"Note?"}]}"#.into(),
    };
    let mut issuer = ChatMessage::agent_tool_calls("issuer", "", vec![call.to_ref()])
        .with_turn_id("question-turn");
    issuer.data_envelope = desk_diagnose_core::model_message_labels::model_bound_user_message(
        "issuer-label".into(),
        "label".into(),
        desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        },
    )
    .unwrap()
    .data_envelope;
    session.conversation.push(issuer);
    session.decision_pause = Some(
        owner_question::publish(
            &mut session,
            &call,
            "issuer",
            wait_id.into(),
            1,
            None,
            owner_question::parse(&call).unwrap(),
        )
        .unwrap(),
    );
    let now = desk_agent_data_store::datetime::utc_now();
    agent_session::ActiveModel {
        conversation_id: Set(session.conversation_id.clone()),
        actor_id: Set(session.actor_id.clone()),
        device_id: Set(session.device_id.clone()),
        conversation_schema_version: Set(Some(i32::from(
            desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
        ))),
        state_json: Set(session.encode_json_for_storage().unwrap()),
        version: Set(session.version),
        lease_token: Set(0),
        lease_deadline: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
    desk_agent_data_store::owner_question::publish_on(db, &session)
        .await
        .unwrap();
}

#[tokio::test]
async fn desktop_question_settlement_preserves_origin_without_requiring_a_frame_or_legacy_lease() {
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    paused_question(&db, "desktop-question", "question-id").await;
    let answer = OwnerQuestionAction::Answer {
        answers: vec![
            OwnerAnswer::Text {
                value: "first".into(),
            },
            OwnerAnswer::Choice {
                value: "staging".into(),
            },
            OwnerAnswer::Text {
                value: "last".into(),
            },
        ],
        secret_inputs: vec![],
    };
    for _ in 0..2 {
        assert_eq!(
            settle_answer(
                &db,
                "1",
                "desktop-question",
                "question-id",
                Some(("submit", &answer)),
                &[]
            )
            .await
            .unwrap(),
            "answered"
        );
    }
    let rows = agent_decision_resume::Entity::find()
        .all(&db)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, decision_resume::PENDING);
    let row = agent_session::Entity::find()
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let mut saved = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    assert!(owner_question::collaboration_pause(&saved).is_none());
    assert_eq!(
        saved
            .conversation
            .iter()
            .filter(|m| m.tool_call_id.as_deref() == Some("question-id-call"))
            .count(),
        1
    );
    owner_question::claim_resume(&mut saved);
    let desktop = saved.desktop.unwrap();
    assert_eq!(desktop.connection_epoch, "epoch");
    assert_eq!(desktop.control_revision, 2);
    assert!(desktop.frame_ref_id.is_none());
}

#[tokio::test]
async fn an_answer_stores_placeholders_and_binds_its_secrets_only_when_settled() {
    use desk_agent_data_store::entity::agent_secret;
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    paused_question(&db, "answered-conversation", "answered-wait").await;
    paused_question(&db, "declined-conversation", "declined-wait").await;
    let answer = OwnerQuestionAction::Answer {
        answers: vec![
            OwnerAnswer::Text {
                value: "the key is <secret:in1>".into(),
            },
            OwnerAnswer::Choice {
                value: "staging".into(),
            },
            OwnerAnswer::Text {
                value: "same as above: pa ss-word-77".into(),
            },
        ],
        secret_inputs: vec!["pa ss-word-77".into()],
    };
    let (converted, entered) =
        crate::agent_secrets::prepare_answer(&db, "1", "answered-wait", "submit-1", answer.clone())
            .await
            .unwrap();
    // Every text answer shares the inserted value's reference; the choice
    // stays as chosen.
    assert_eq!(entered.len(), 1);
    let placeholder = format!("<secret:{}>", entered[0]);
    assert_eq!(
        converted,
        OwnerQuestionAction::Answer {
            answers: vec![
                OwnerAnswer::Text {
                    value: format!("the key is {placeholder}"),
                },
                OwnerAnswer::Choice {
                    value: "staging".into(),
                },
                OwnerAnswer::Text {
                    value: format!("same as above: {placeholder}"),
                },
            ],
            secret_inputs: vec![],
        }
    );
    // Converting the same submission again yields the same answer.
    let (again, again_entered) =
        crate::agent_secrets::prepare_answer(&db, "1", "answered-wait", "submit-1", answer)
            .await
            .unwrap();
    assert_eq!((&again, &again_entered), (&converted, &entered));
    let rows = || async { agent_secret::Entity::find().all(&db).await.unwrap() };
    assert!(rows().await[0].scope_id.is_none());
    // A refused settlement binds nothing.
    assert!(
        settle_answer(
            &db,
            "1",
            "declined-conversation",
            "answered-wait",
            Some(("submit-1", &converted)),
            &entered,
        )
        .await
        .is_err()
    );
    assert!(rows().await[0].scope_id.is_none());
    assert_eq!(
        settle_answer(
            &db,
            "1",
            "answered-conversation",
            "answered-wait",
            Some(("submit-1", &converted)),
            &entered,
        )
        .await
        .unwrap(),
        "answered"
    );
    let bound = rows().await;
    assert_eq!(bound.len(), 1);
    assert_eq!(bound[0].scope_id.as_deref(), Some("answered-conversation"));
    assert_eq!(
        bound[0].source_message_id.as_deref(),
        Some("question-result-answered-wait")
    );
    // A decline settles without binding anything.
    assert_eq!(
        settle_answer(
            &db,
            "1",
            "declined-conversation",
            "declined-wait",
            Some(("decline", &OwnerQuestionAction::Decline)),
            &entered,
        )
        .await
        .unwrap(),
        "declined"
    );
    assert_eq!(
        rows().await[0].scope_id.as_deref(),
        Some("answered-conversation")
    );
    for row in agent_session::Entity::find().all(&db).await.unwrap() {
        assert!(!row.state_json.contains("pa ss-word-77"));
    }
}

/// A resume claim lost before its first reply is requeued even while a
/// background service of the conversation keeps running; any other
/// execution still leaves the claim to its own recovery.
#[tokio::test]
async fn a_lost_question_resume_is_requeued_beside_a_running_service() {
    use desk_agent_protocol::exec::ExecRunMode;
    use desk_diagnose_core::session::{ActionIdentity, ExecutionState};
    for (run_mode, requeued) in [
        (ExecRunMode::Background, true),
        (ExecRunMode::Foreground, false),
    ] {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        paused_question(&db, "service-conversation", "service-wait").await;
        let answer = OwnerQuestionAction::Answer {
            answers: vec![
                OwnerAnswer::Text {
                    value: "key".into(),
                },
                OwnerAnswer::Choice {
                    value: "staging".into(),
                },
                OwnerAnswer::Text {
                    value: "none".into(),
                },
            ],
            secret_inputs: vec![],
        };
        assert_eq!(
            settle_question(
                &db,
                "1",
                "service-conversation",
                "service-wait",
                Some(("submit", &answer))
            )
            .await
            .unwrap(),
            "answered"
        );
        let record = agent_decision_resume::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert!(
            decision_resume::transition_on(
                &db,
                record.id,
                decision_resume::PENDING,
                decision_resume::STARTED,
                0
            )
            .await
            .unwrap()
        );
        // The resumed turn claimed the conversation, a service started earlier
        // runs beside it, and its executor stopped before any reply.
        let row = agent_session::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let mut session = PersistedAgentSession::decode_json(&row.state_json).unwrap();
        owner_question::claim_resume(&mut session);
        session
            .begin_turn(
                "resume-turn",
                None,
                None,
                1,
                session.scope_snapshot.clone(),
                "2026-12-01T00:00:01Z",
            )
            .unwrap();
        session.trigger_origin = TriggerOrigin::ProposalDecision;
        session.execution_state = ExecutionState::Executing {
            action: ActionIdentity::agent_exec(7, "ex_service", "gen-service"),
            run_mode,
        };
        session.version += 1;
        let mut active: agent_session::ActiveModel = row.into();
        active.state_json = Set(session.encode_json_for_storage().unwrap());
        active.version = Set(session.version);
        active.lease_deadline = Set(Some(
            desk_agent_data_store::datetime::utc_now() - std::time::Duration::from_secs(1),
        ));
        active.update(&db).await.unwrap();

        let record = agent_decision_resume::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let txn = crate::db::begin_write(&db, agent_session::Entity)
            .await
            .unwrap();
        let handled = desk_agent_data_store::owner_question::recover_unpublished_on(
            &crate::schedule_store::SignalScheduleHost,
            &txn,
            &record,
            jiff::Timestamp::now().as_millisecond(),
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();
        assert_eq!(handled, requeued, "{run_mode:?}");
        let saved = PersistedAgentSession::decode_json(
            &agent_session::Entity::find()
                .one(&db)
                .await
                .unwrap()
                .unwrap()
                .state_json,
        )
        .unwrap();
        // A requeued claim waits for its decision again, so the reply is
        // claimed once more; the service keeps running.
        assert_eq!(saved.decision_pause.is_some(), requeued);
        assert_eq!(saved.turn_state.is_active(), !requeued);
        assert_eq!(saved.execution_state, session.execution_state);
    }
}

#[tokio::test]
async fn expired_collaboration_question_closes_once_and_legacy_inputs_cannot_borrow_an_answer() {
    use desk_agent_data_store::owner_question::collaboration::{expire_on, replace_on};
    use desk_agent_protocol::desktop_assistance::CollaborationInputKind::*;
    use desk_diagnose_core::agent_loop::{LoopOutcome, committed_input_outcome};
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    paused_question(&db, "collaboration", "wait").await;
    let read = || async {
        let row = agent_session::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        PersistedAgentSession::decode_json(&row.state_json).unwrap()
    };
    let mut open = read().await;
    for kind in [AutoObservationUpdate, OwnerFollowUp] {
        assert!(replace_on(&db, &mut open, Some(kind), 2).await.is_err());
        assert_eq!(open.input_revision, 1);
    }
    let answer = OwnerQuestionAction::Answer {
        answers: vec![
            OwnerAnswer::Text { value: "a".into() },
            OwnerAnswer::Choice {
                value: "staging".into(),
            },
            OwnerAnswer::Text { value: "b".into() },
        ],
        secret_inputs: vec![],
    };
    assert_eq!(
        settle_question(&db, "1", "collaboration", "wait", Some(("submit", &answer)))
            .await
            .unwrap(),
        "answered"
    );
    let record = agent_decision_resume::Entity::find()
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let mut closed = read().await;
    assert!(
        replace_on(&db, &mut closed, Some(AutoObservationUpdate), 3)
            .await
            .is_err()
    );
    let txn = crate::db::begin_write(&db, agent_session::Entity)
        .await
        .unwrap();
    replace_on(&txn, &mut closed, Some(OwnerFollowUp), 4)
        .await
        .unwrap();
    assert!(closed.decision_pause.is_none());
    txn.rollback().await.unwrap();
    let host = crate::schedule_store::SignalScheduleHost;
    let mut legacy = read().await;
    let pause = legacy.decision_pause.as_ref().unwrap();
    let mut after_permission = legacy.clone();
    after_permission.conversation.insert(
        0,
        ChatMessage::text(
            "owner",
            desk_diagnose_core::chat::ChatRole::User,
            "original",
        )
        .with_turn_id("admitted-turn"),
    );
    assert_eq!(
        owner_question::collaboration_origin_turn(&after_permission, pause),
        "admitted-turn"
    );
    let txn = crate::db::begin_write(&db, agent_session::Entity)
        .await
        .unwrap();
    assert!(expire_on(&host, &txn, &record, 5).await.unwrap());
    txn.commit().await.unwrap();
    let settled = read().await;
    assert!(settled.decision_pause.is_none() && settled.owner_question.is_none());
    assert_eq!(
        settled.terminal_error.as_ref().unwrap().error_code,
        Some(137)
    );
    assert_eq!(
        settled
            .conversation
            .iter()
            .filter(|m| m.message_id == "question-result-wait")
            .count(),
        1
    );
    let txn = crate::db::begin_write(&db, agent_session::Entity)
        .await
        .unwrap();
    assert!(!expire_on(&host, &txn, &record, 6).await.unwrap());
    txn.commit().await.unwrap();
    assert_eq!(settled.version, read().await.version);
    legacy.input_revision = 3;
    legacy.begin_focus_epoch(3, Vec::<String>::new()).unwrap();
    legacy.handled_input_seq = 1;
    legacy.latest_input_seq = 3;
    for id in ["two", "three"] {
        legacy.conversation.push(ChatMessage::text(
            id,
            desk_diagnose_core::chat::ChatRole::User,
            "stale",
        ));
    }
    replace_on(&db, &mut legacy, Some(OwnerNewRequest), 7)
        .await
        .unwrap();
    legacy.conversation.push(
        ChatMessage::text("four", desk_diagnose_core::chat::ChatRole::User, "fresh")
            .with_turn_id("new"),
    );
    let restored =
        PersistedAgentSession::decode_json(&legacy.encode_json_for_storage().unwrap()).unwrap();
    for (id, revision) in [("two", 2), ("three", 3)] {
        assert!(
            matches!(committed_input_outcome(&restored,id),Some(LoopOutcome::Superseded{previous_input_revision,current_input_revision:4}) if previous_input_revision==revision)
        );
    }
}
