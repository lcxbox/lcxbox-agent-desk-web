//! A goal's long loop and due conversation continuations through the real
//! scheduler scan: between two segments the goal executor materializes the
//! due continuations and runs one first; the next segment then follows on its
//! own, and the ordinary scan's claim of the other due run yields to the goal
//! until a segment ran. Segment → A → segment → B, with the goal's input and
//! control revisions untouched.
use super::super::original_input::{memory_sse, register_request_device};
use super::*;
use desk_diagnose_core::conversation_key::{AgentConversationScope, derive_agent_conversation_key};
use desk_diagnose_core::goal::GoalState;
use desk_signal_facade::model::os::OperationSystemEnum;
use serde_json::json;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const DEVICE: &str = "segments-mac";

fn control_goal(id: &str, decision: &str) -> String {
    memory_sse(
        json!({"tool_calls":[{"index":0,"id":id,"type":"function","function":{
            "name":"control_goal",
            "arguments":json!({"decision":decision,"message":"Segment checked"}).to_string()
        }}]}),
        "tool_calls",
    )
}

fn is_title(request: &serde_json::Value) -> bool {
    request["messages"][0]["content"]
        .as_str()
        .is_some_and(|text| text.contains("Create a short conversation title"))
}

/// The schedule id of the run context a request carries.
fn scheduled_run(request: &serde_json::Value) -> Option<String> {
    request["messages"].as_array()?.iter().find_map(|message| {
        let text = message["content"].as_str()?;
        let start = text.find("{\"authority\":\"server_scheduled_run\"")?;
        let end = start + text[start..].find('}')? + 1;
        let context: serde_json::Value = serde_json::from_str(&text[start..end]).ok()?;
        context["schedule_id"].as_str().map(str::to_owned)
    })
}

#[actix_web::test]
async fn due_continuations_run_between_goal_segments_one_at_a_time() {
    Box::pin(segments_and_continuations()).await;
}

async fn segments_and_continuations() {
    let listener = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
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
            model: Some("segments-fixture".into()),
            base_url: Some(format!("http://{}", listener.local_addr().unwrap())),
            api_key: Some("test-only-key".into()),
            max_context_tokens: Some(131_072),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let connections = web::Data::new(SharedConnectionMap::new_oss());
    let _peer = register_request_device(
        &connections,
        DEVICE,
        "Segments Mac",
        OperationSystemEnum::Mac,
    )
    .await;
    crate::device_code_store::get_or_create(&db, DEVICE)
        .await
        .unwrap();
    super::periodic::ready(&format!("live-{DEVICE}"));
    // The model answers each request in order; title requests aside.
    let script: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(
        [
            control_goal("segment-1", "continue"),
            control_goal("segment-2", "continue"),
            ANSWER.to_owned(),
            // A third segment without progress would stall the goal.
            control_goal("segment-3", "blocked"),
            ANSWER.to_owned(),
        ]
        .into(),
    ));
    let seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
    let gateway = {
        let (listener, script, seen) = (listener.clone(), script.clone(), seen.clone());
        actix_web::rt::spawn(async move {
            loop {
                capture_one_openai_request_with_reply(listener.as_ref(), |body| {
                    let request: serde_json::Value = serde_json::from_slice(body).unwrap();
                    if is_title(&request) {
                        return memory_sse(json!({"content":r#"{"title":"Segments"}"#}), "stop");
                    }
                    seen.lock().unwrap().push(request);
                    script
                        .lock()
                        .unwrap()
                        .pop_front()
                        .expect("unscripted model request")
                })
                .await;
            }
        })
    };
    let actor = crate::control_authorizer::SINGLE_ACCOUNT_USER_ID;
    let owner = actor.to_string();
    tokio::time::timeout(
        MODEL_IO_TIMEOUT,
        run_turn(
            connections.clone(),
            db.clone(),
            "segments-frame".into(),
            "segments-browser".into(),
            String::new(),
            actor,
            String::new(),
            AiAgentAsk {
                intent: desk_agent_protocol::ai_agent::AgentInputIntent::StartGoal {
                    previous_completed_goal_id: None,
                },
                target_refs: vec![DEVICE.into()],
                question: "Keep checking the Mac".into(),
                client_message_id: "segments-input".into(),
                conversation_id: Some("segments".into()),
                client_timezone: "UTC".into(),
                ..Default::default()
            },
        ),
    )
    .await
    .unwrap();
    let conversation =
        derive_agent_conversation_key(&owner, AgentConversationScope::Personal, "segments");
    let goal = || async {
        crate::agent_goal_store::load_latest_for_subject(&db, &conversation, &owner, "")
            .await
            .unwrap()
            .unwrap()
    };
    let session = || async {
        desk_diagnose_core::session::PersistedAgentSession::decode_json(
            &crate::entity::agent_session::Entity::find()
                .filter(crate::entity::agent_session::Column::ConversationId.eq(&conversation))
                .one(&db)
                .await
                .unwrap()
                .unwrap()
                .state_json,
        )
        .unwrap()
    };
    assert_eq!(goal().await.state, GoalState::Queued);
    let gate = Arc::new(crate::ai_agent_gate::AiAgentGate::new(
        desk_agent_protocol::ai_agent::AiAgentSettings {
            revision: 1,
            enabled: true,
        },
    ));
    let executor = crate::schedule_executor::SignalScheduleExecutor::new(
        db.clone(),
        connections.clone(),
        gate,
    );
    // Two continuations of the conversation fall due while the goal runs;
    // nothing materializes them but the goal executor.
    let input_revision = session().await.input_revision;
    let mut schedules = Vec::new();
    for key in ["continuation-a", "continuation-b"] {
        use desk_agent_protocol::schedule::management::{
            ScheduleManagementRequest as Request, ScheduleManagementResponse as Response,
        };
        let request_db = db.clone();
        let request = Request::CreateTask {
            task: ScheduleCreation {
                time_confirmation: None,
                client_create_key: key.into(),
                kind: ScheduledTaskKind::ConversationResume,
                target_device_id: DEVICE.into(),
                title: key.into(),
                prompt: "Check the service".into(),
                locale: None,
                model_id: None,
                spec: ScheduleSpec {
                    until: None,
                    schema_version: 1,
                    rule: ScheduleRule::Once {
                        at: format!(
                            "{:.0}",
                            jiff::Timestamp::now() + jiff::SignedDuration::from_secs(2)
                        ),
                    },
                },
                source_conversation_id: Some(conversation.clone()),
                requirement_revision: Some(input_revision),
                creation_source: ScheduleCreationSource::Manual,
            },
        };
        let Response::Task { task } = actix_web::rt::spawn(async move {
            crate::schedule_management::manage(&request_db, 1, request).await
        })
        .await
        .unwrap()
        .unwrap() else {
            panic!("expected the task")
        };
        schedules.push(task.schedule_id);
    }
    let scan = |label: &'static str| {
        let executor = executor.clone();
        async move {
            tokio::time::timeout(SCENARIO_TIMEOUT, executor.scan_once(0))
                .await
                .unwrap_or_else(|_| panic!("{label} timed out"))
                .unwrap()
        }
    };
    // The owner's input turn ran the first segment: the second follows
    // without trying the continuations, which are not due yet anyway.
    scan("segment 2").await;
    let after_segment = goal().await;
    assert_eq!(after_segment.slice_seq, 2);
    tokio::time::sleep(std::time::Duration::from_millis(2_100)).await;
    let revisions = |session: &desk_diagnose_core::session::PersistedAgentSession| {
        (session.input_revision, session.control_revision)
    };
    let before = revisions(&session().await);
    let runs = || async {
        crate::entity::agent_schedule_run::Entity::find()
            .all(&db)
            .await
            .unwrap()
            .into_iter()
            .map(|run| (run.schedule_id, run.status))
            .collect::<Vec<_>>()
    };
    // Between segments: both are materialized, only the first one runs.
    scan("continuation a").await;
    let materialized = runs().await;
    assert_eq!(materialized.len(), 2, "{materialized:?}");
    let first = materialized
        .iter()
        .find(|(_, status)| status == "succeeded")
        .unwrap_or_else(|| panic!("{materialized:?}"))
        .0
        .clone();
    let second = schedules.iter().find(|id| **id != first).unwrap().clone();
    assert!(materialized.contains(&(second.clone(), "queued".to_owned())));
    assert_eq!(goal().await, after_segment);
    // The ordinary scan's claim of the other run yields to the goal, whose
    // next segment runs.
    scan("segment 3").await;
    assert!(
        runs()
            .await
            .contains(&(second.clone(), "queued".to_owned()))
    );
    let after_third = goal().await;
    assert_eq!(
        after_third.slice_seq,
        3,
        "goal state {:?}, deferred until {:?}, session origin {:?}, model calls {}",
        after_third.state,
        after_third.next_attempt_unix_ms,
        session().await.trigger_origin,
        seen.lock().unwrap().len()
    );
    assert_eq!(after_third.state, GoalState::Blocked);
    // After that segment the other run is claimed.
    scan("continuation b").await;
    assert!(
        runs()
            .await
            .contains(&(second.clone(), "succeeded".to_owned()))
    );
    assert_eq!(goal().await, after_third);
    assert_eq!(revisions(&session().await), before);
    let seen = seen.lock().unwrap().clone();
    let order: Vec<_> = seen.iter().map(scheduled_run).collect();
    assert_eq!(
        order,
        vec![None, None, Some(first), None, Some(second)],
        "model requests in order"
    );
    assert!(script.lock().unwrap().is_empty());
    gateway.abort();
    crate::computer_use_readiness::global_computer_use_readiness_cache()
        .remove_connection(&format!("live-{DEVICE}"));
}
