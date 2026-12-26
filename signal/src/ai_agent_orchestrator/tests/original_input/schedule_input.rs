use super::*;
use crate::entity::{agent_schedule, agent_schedule_run};
use desk_diagnose_core::session::PersistedAgentSession;
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
use serde_json::{Value, json};

async fn scenario() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::ai_agent_gate::enable_test_host();
    crate::model_provider::save(
        &db,
        crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            model: Some("fake-model".into()),
            base_url: Some(format!("http://{}", listener.local_addr().unwrap())),
            api_key: Some("test-only-key".into()),
            max_context_tokens: Some(131_072),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let connections = web::Data::new(SharedConnectionMap::new());
    for (step, (name, args)) in cases().into_iter().enumerate() {
        let original = serde_json::to_string_pretty(&args).unwrap();
        let call_id = format!("schedule-call-{step}");
        let run_db = db.clone();
        let run_connections = connections.clone();
        let running = actix_web::rt::spawn(async move {
            run_turn_inner(
                run_connections,
                run_db,
                format!("schedule-transport-{step}"),
                "controller".into(),
                "offline-host".into(),
                crate::control_authorizer::SINGLE_ACCOUNT_USER_ID,
                "device".into(),
                AiAgentAsk {
                    client_timezone: "UTC".into(),
                    question: "Prepare a daily read-only report at 08:30 in Asia/Shanghai".into(),
                    client_message_id: format!("schedule-input-{step}"),
                    conversation_id: Some("schedule-input-entry".into()),
                    ..Default::default()
                },
                None,
            )
            .await;
        });
        tokio::time::timeout(MODEL_IO_TIMEOUT,super::capture_request_with_tool_or_describe(&listener, name, |_| memory_sse(json!({"tool_calls":[{
            "index":0,"id":call_id,"type":"function","function":{"name":name,"arguments":original}
        }]}),"tool_calls"))).await.expect("tool request timed out");
        // A fresh-task proposal ends the turn; once it has paused the owner
        // approves it, and the decision resumes the requirement.
        let approver = (step == 2).then(|| {
            let db = db.clone();
            let connections = connections.clone();
            actix_web::rt::spawn(async move {
                loop {
                    if let Some(task) = agent_schedule::Entity::find()
                        .filter(agent_schedule::Column::Status.eq("pending_review"))
                        .one(&db)
                        .await
                        .unwrap()
                        && crate::schedule_store::ScheduleStore::new(db.clone())
                            .decide_proposal(
                                1,
                                &task.schedule_id,
                                task.revision,
                                true,
                                crate::schedule_store::ProposalDecider::Owner,
                            )
                            .await
                            .is_ok()
                    {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                crate::decision_resume::DecisionResumeExecutor::new(
                    db.clone(),
                    connections,
                    crate::ai_agent_gate::global_ai_agent_gate(),
                )
                .scan_once(0)
                .await
                .unwrap();
            })
        });
        tokio::time::timeout(
            MODEL_IO_TIMEOUT,
            capture_one_openai_request_with_reply(&listener, |body| {
                let request: Value = serde_json::from_slice(body).unwrap();
                let tool = request["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|m| m["role"] == "tool" && m["tool_call_id"] == call_id)
                    .unwrap();
                assert_feedback(step, tool["content"].as_str().unwrap());
                // A decision resume of the owner's request does not plan anew.
                let planning = request["tools"].as_array().is_some_and(|tools| {
                    tools
                        .iter()
                        .any(|tool| tool["function"]["name"] == "request_scheduled_task")
                }) || request["messages"].as_array().is_some_and(|messages| {
                    messages.iter().any(|message| {
                        message["content"]
                            .as_str()
                            .and_then(|text| text.split_once("<capability_index>"))
                            .and_then(|(_, rest)| rest.split_once("</capability_index>"))
                            .is_some_and(|(index, _)| index.contains("request_scheduled_task"))
                    })
                });
                assert_eq!(planning, step != 2, "step {step}");
                memory_sse(json!({"content":"schedule-answer"}), "stop")
            }),
        )
        .await
        .expect("feedback request timed out");
        if let Some(approver) = approver {
            approver.await.unwrap();
        }
        if step == 0 {
            tokio::time::timeout(
                MODEL_IO_TIMEOUT,
                capture_one_openai_request_with_reply(&listener, |body| {
                    let request: Value = serde_json::from_slice(body).unwrap();
                    assert!(
                        request["messages"][0]["content"]
                            .as_str()
                            .is_some_and(|text| text.contains("Create a short conversation title"))
                    );
                    memory_sse(json!({"content":r#"{"title":"Daily report"}"#}), "stop")
                }),
            )
            .await
            .expect("title request timed out");
        }
        running.await.unwrap();
        let row = crate::entity::agent_session::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let session = PersistedAgentSession::decode_json(&row.state_json).unwrap();
        let call = session
            .conversation
            .iter()
            .flat_map(|m| &m.tool_calls)
            .find(|c| c.id == call_id)
            .unwrap();
        assert_eq!(call.arguments_json, original);
        assert_eq!(
            agent_schedule::Entity::find().count(&db).await.unwrap(),
            u64::from(step >= 2)
        );
        assert_eq!(
            agent_schedule_run::Entity::find().count(&db).await.unwrap(),
            0
        );
    }
    let draft = agent_schedule::Entity::find()
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(draft.status, "active");
    assert_eq!(draft.kind, "fresh_task");
    assert!(draft.active_run_id.is_none());
    let mut session = PersistedAgentSession::decode_json(
        &crate::entity::agent_session::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap()
            .state_json,
    )
    .unwrap();
    session.turn_state = desk_diagnose_core::session::TurnState::Running;
    let invalid = desk_diagnose_core::chat::ToolCall {
        id: "invalid-direct".into(),
        name: cases()[0].0.into(),
        arguments_json: cases()[0].1.to_string(),
    };
    let store = crate::agent_session_store::SignalAgentSessionStore::new(db.clone());
    let error = desk_diagnose_core::seam::SessionSeam::manage_schedule_tool(
        &store,
        &mut session,
        &invalid,
        Default::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.kind,
        desk_agent_protocol::AgentErrorKind::InvalidInput
    );
    assert!(error.message.contains("fresh_task"));
    assert_eq!(agent_schedule::Entity::find().count(&db).await.unwrap(), 1);
}

fn cases() -> Vec<(&'static str, Value)> {
    let time = json!({"timezone":"Asia/Shanghai","reference_date":"2026-11-01","local_time":"08:30:00","rule":{"kind":"daily"}});
    vec![
        (
            "request_scheduled_task",
            json!({"kind":"conversation_resume","title":"每日检查","prompt":"Prepare a read-only status report","time_input":time}),
        ),
        ("list_scheduled_tasks", json!({"limit":20})),
        (
            "request_scheduled_task",
            json!({"kind":"fresh_task","title":"每日检查","prompt":"Prepare a read-only status report","time_input":time}),
        ),
        ("list_scheduled_tasks", json!({"limit":20})),
        (
            "request_scheduled_task",
            json!({"kind":"fresh_task","title":"Past check","prompt":"Prepare a read-only status report","rule":{"kind":"once","at":"2020-01-01T00:00:00Z"}}),
        ),
    ]
}

fn assert_feedback(step: usize, content: &str) {
    if step == 0 {
        assert!(content.contains("once"), "{content}");
        assert!(!content.contains("current conversation authority"));
    } else if step == 4 {
        // A time that already passed is an input to correct, not missing authority.
        assert!(
            content.contains(desk_diagnose_core::schedule::proposal::NO_FUTURE_OCCURRENCE),
            "{content}"
        );
    } else {
        let value: Value = serde_json::from_str(content).unwrap();
        if step == 2 {
            // The owner decided while the turn waited; the model sees that decision.
            assert_eq!(value["kind"], "fresh_task");
            assert_eq!(value["state"], "active");
            assert_eq!(value["awaiting_decision"], false);
            assert_eq!(value["review_complete"], true);
            assert_eq!(value["decided_by"], "owner");
        } else {
            assert_eq!(value["ok"], true);
            assert_eq!(
                value["tasks"].as_array().unwrap().len(),
                usize::from(step == 3)
            );
        }
    }
}

#[test]
fn schedule_input_errors_and_pretty_json_calls_reach_the_real_store_on_small_stacks() {
    for bytes in [1024 * 1024, 2 * 1024 * 1024] {
        std::thread::Builder::new()
            .name("schedule-call-integrity".into())
            .stack_size(bytes)
            .spawn(|| {
                actix_web::rt::System::new().block_on(async {
                    tokio::time::timeout(SCENARIO_TIMEOUT, scenario())
                        .await
                        .expect("schedule scenario timed out")
                })
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
