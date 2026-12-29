//! Subagents through the production OSS entry and durable stores, with a
//! synthetic model gateway. These cases never approve or invoke a device tool.
use super::*;
use desk_diagnose_core::session::PersistedAgentSession;
use sea_orm::{ColumnTrait, QueryFilter};
use serde_json::{Value, json};

mod project_model;

/// A tool call of the synthetic model.
fn tool_call(id: &str, name: &str, arguments: Value) -> Value {
    json!({"index":0,"id":id,"type":"function","function":{
        "name":name,"arguments":arguments.to_string()}})
}

/// The JSON result of the last tool call the request carries.
fn last_tool_result(body: &[u8]) -> Value {
    let request: Value = serde_json::from_slice(body).unwrap();
    let content = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|message| message["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_owned();
    serde_json::from_str(&content).unwrap()
}

async fn database(address: std::net::SocketAddr) -> DatabaseConnection {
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
            model: Some("synthetic".into()),
            base_url: Some(format!("http://{address}")),
            api_key: Some("test-only-key".into()),
            max_context_tokens: Some(131072),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    db
}

/// An owner turn in which the main agent creates one subagent and assigns
/// it one task; the model reads the new ids from the tool results.
async fn assign_one_task(
    db: &DatabaseConnection,
    listener: std::sync::Arc<TcpListener>,
    connections: web::Data<SharedConnectionMap>,
    personal: bool,
    conversation: &str,
) -> (
    crate::entity::agent_subagent::Model,
    crate::entity::agent_subagent_task::Model,
) {
    let capture = actix_web::rt::spawn(async move {
        original_input::capture_request_with_tool_or_describe(
            listener.as_ref(),
            "subagent_manage",
            |_| {
                original_input::memory_sse(
                    json!({"tool_calls":[tool_call("create-0", "subagent_manage",
                        json!({"operation":"create","name":"checker","instructions":"Check the supplied values"}))]}),
                    "tool_calls",
                )
            },
        )
        .await;
        capture_one_openai_request_with_reply(listener.as_ref(), |body| {
            let created = last_tool_result(body);
            assert_eq!(created["name"], "checker");
            assert_eq!(created["unfinished_tasks"], 0);
            original_input::memory_sse(
                json!({"tool_calls":[tool_call("assign-0", "subagent_manage_task", json!({
                    "operation":"assign","subagent_id":created["subagent_id"],
                    "title":"Analyze the supplied value",
                    "details":"The supplied value is 42.",
                    "acceptance_criteria":["Report only the supplied value"]
                }))]}),
                "tool_calls",
            )
        })
        .await;
        let answer = original_input::memory_sse(json!({"content":"task-assigned"}), "stop");
        capture_openai_answer_with_title(listener.as_ref(), &answer).await;
    });
    run_turn_inner(
        connections,
        db.clone(),
        format!("{conversation}-turn"),
        "controller".into(),
        if personal { "" } else { "offline" }.into(),
        1,
        if personal { "" } else { "device" }.into(),
        AiAgentAsk {
            target_refs: if personal {
                vec!["worker-mac".into()]
            } else {
                Vec::new()
            },
            client_timezone: "UTC".into(),
            temporary_conversation: None,
            question: "Delegate the analysis".into(),
            client_message_id: format!("{conversation}-message"),
            conversation_id: Some(conversation.into()),
            ..Default::default()
        },
        None,
    )
    .await;
    tokio::time::timeout(MODEL_IO_TIMEOUT, capture)
        .await
        .unwrap()
        .unwrap();
    let [subagent]: [_; 1] = crate::entity::agent_subagent::Entity::find()
        .all(db)
        .await
        .unwrap()
        .try_into()
        .unwrap();
    let [task]: [_; 1] = crate::entity::agent_subagent_task::Entity::find()
        .all(db)
        .await
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(task.subagent_id, subagent.subagent_id);
    assert_eq!(task.state, "todo");
    (subagent, task)
}

#[actix_web::test]
async fn a_device_conversation_assigns_a_task_to_a_new_subagent() {
    let listener = std::sync::Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let db = database(listener.local_addr().unwrap()).await;
    let connections = web::Data::new(SharedConnectionMap::new());
    let (subagent, task) = desk_diagnose_core::future::boxed(|| {
        assign_one_task(
            &db,
            listener.clone(),
            connections.clone(),
            false,
            "device-tasks",
        )
    })
    .await;
    let root = derive_conversation_key("1", "device", Some("device-tasks"), "unused");
    assert_eq!(subagent.root_conversation_id, root);
    // The subagent follows all of its main conversation's devices.
    assert!(subagent.device_refs_json.is_none());
    let pending = desk_agent_data_store::subagent_store::pending_on(
        &db,
        desk_diagnose_core::subagent::mailbox::MailboxDirection::ToSubAgent,
        &subagent.subagent_id,
        8,
    )
    .await
    .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].task_id.as_deref(), Some(task.task_id.as_str()));
    let snapshot = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .read_snapshot(&root)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        latest_committed_answer(&snapshot).as_deref(),
        Some("task-assigned")
    );
    let shown = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .read_agent_snapshot_for_subject(&root, "1", "device")
        .await
        .unwrap()
        .unwrap()
        .session
        .subagents;
    assert_eq!(shown.subagents.len(), 1);
    assert_eq!(shown.subagents[0].unfinished_tasks, 1);
    db.close().await.unwrap();
}

#[actix_web::test]
async fn a_subagent_finishes_its_task_and_its_update_wakes_the_main_agent() {
    desk_diagnose_core::future::boxed(personal_task_round_trip).await;
}

#[test]
fn a_subagent_round_trip_fits_the_production_thread_stack() {
    std::thread::Builder::new()
        .name("subagent-round-trip-stack".into())
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            actix_web::rt::System::new()
                .block_on(desk_diagnose_core::future::boxed(personal_task_round_trip));
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn personal_task_round_trip() {
    use crate::agent_subagent_store::{SubAgentStore, SubAgentTurn};
    let listener = std::sync::Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let db = database(listener.local_addr().unwrap()).await;
    crate::device_code_store::get_or_create(&db, "worker-mac")
        .await
        .unwrap();
    crate::agent_data_config::update_instructions(
        &db,
        &desk_agent_protocol::ai_agent::user_instructions::UserInstructionsUpdate {
            expected_revision: crate::agent_data_config::instructions(&db).await.revision,
            content: "Answer every question in haiku".into(),
        },
    )
    .await
    .unwrap();
    let connections = web::Data::new(SharedConnectionMap::new());
    let (subagent, task) = desk_diagnose_core::future::boxed(|| {
        assign_one_task(
            &db,
            listener.clone(),
            connections.clone(),
            true,
            "personal-tasks",
        )
    })
    .await;
    let root = subagent.root_conversation_id.clone();
    let store = SubAgentStore::new(db.clone());
    // The subagent's turn starts from its mailbox with the task as input.
    let (candidates, _) = store.mailbox_candidates(0, 8).await.unwrap();
    let [candidate]: [_; 1] = candidates.try_into().unwrap();
    assert!(candidate.has_input);
    let task_id = task.task_id.clone();
    let child_model = actix_web::rt::spawn({
        let listener = listener.clone();
        async move {
            let first = capture_one_openai_request_with_reply(listener.as_ref(), |body| {
                let request: Value = serde_json::from_slice(body).unwrap();
                let messages = request["messages"].to_string();
                assert!(
                    messages.contains("Analyze the supplied value"),
                    "{messages}"
                );
                assert!(messages.contains("The supplied value is 42."), "{messages}");
                let catalogue = request["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|m| m["content"].as_str())
                    .find(|text| text.contains("\"request_devices\""))
                    .expect("subagent request_devices catalogue");
                assert!(catalogue.contains("\"target_ref\":\"dev1\""), "{catalogue}");
                assert!(!messages.contains("worker-mac"), "{messages}");
                // The subagent has the owner's personal instructions.
                assert!(
                    messages.contains("Answer every question in haiku"),
                    "{messages}"
                );
                let tools = request["tools"].to_string();
                assert!(tools.contains(r#""name":"subagent_report""#), "{tools}");
                assert!(!tools.contains(r#""name":"subagent_manage""#), "{tools}");
                assert!(!tools.contains(r#""name":"subagent_manage_task""#), "{tools}");
                original_input::memory_sse(
                    json!({"tool_calls":[tool_call("finish-0", "subagent_report", json!({
                        "operation":"update_task","task_id":task_id,"state":"done","expected_revision":1,
                        "summary":"The supplied value is 42."
                    }))]}),
                    "tool_calls",
                )
            })
            .await;
            capture_one_openai_request_with_reply(listener.as_ref(), |body| {
                assert_eq!(last_tool_result(body)["state"], "done");
                original_input::memory_sse(json!({"content":"subagent-done"}), "stop")
            })
            .await;
            first
        }
    });
    let outcome = tokio::time::timeout(
        SCENARIO_TIMEOUT,
        resume_subagent_turn(
            connections.clone(),
            db.clone(),
            &crate::ai_agent_gate::global_ai_agent_gate(),
            SubAgentTurn::Child {
                session: candidate.session,
                device_ready: false,
                read_context: candidate.read_context,
            },
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        matches!(outcome, LoopOutcome::Answered(ref answer) if answer == "subagent-done"),
        "{outcome:?}"
    );
    tokio::time::timeout(MODEL_IO_TIMEOUT, child_model)
        .await
        .unwrap()
        .unwrap();
    let done = crate::entity::agent_subagent_task::Entity::find_by_id(task.id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.state, "done");
    assert!(
        done.result_json
            .unwrap()
            .contains("The supplied value is 42.")
    );
    let child = PersistedAgentSession::decode_json(
        &crate::entity::agent_session::Entity::find()
            .filter(
                crate::entity::agent_session::Column::ConversationId
                    .eq(&subagent.child_conversation_id),
            )
            .one(&db)
            .await
            .unwrap()
            .unwrap()
            .state_json,
    )
    .unwrap();
    assert!(child.agent_data.is_some());
    // Nothing is left for the subagent; its update wakes the main agent.
    assert!(store.mailbox_candidates(0, 8).await.unwrap().0.is_empty());
    let [wake]: [_; 1] = store.wake_candidates(8).await.unwrap().try_into().unwrap();
    assert_eq!(wake.root_conversation_id, root);
    let main_model = actix_web::rt::spawn({
        let listener = listener.clone();
        async move {
            capture_one_openai_request_with_reply(listener.as_ref(), |body| {
                let messages: Value = serde_json::from_slice(body).unwrap();
                let messages = messages["messages"].to_string();
                assert!(messages.contains("subagent_updates"), "{messages}");
                assert!(messages.contains("task_state_changed"), "{messages}");
                original_input::memory_sse(json!({"content":"main-reviewed"}), "stop")
            })
            .await
        }
    });
    let session = store
        .main_session(&wake.root_conversation_id, &wake.actor_id, &wake.device_id)
        .await
        .unwrap();
    let outcome = tokio::time::timeout(
        SCENARIO_TIMEOUT,
        resume_subagent_turn(
            connections,
            db.clone(),
            &crate::ai_agent_gate::global_ai_agent_gate(),
            SubAgentTurn::MainWake { session },
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        matches!(outcome, LoopOutcome::Answered(ref answer) if answer == "main-reviewed"),
        "{outcome:?}"
    );
    tokio::time::timeout(MODEL_IO_TIMEOUT, main_model)
        .await
        .unwrap()
        .unwrap();
    assert!(store.wake_candidates(8).await.unwrap().is_empty());
    let main = store.main_session(&root, "1", "").await.unwrap();
    assert_eq!(
        main.trigger_origin,
        desk_diagnose_core::session::TriggerOrigin::SubAgentCompletion
    );
    // The owner sees the ended task as unread until it is displayed.
    let shown = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .read_agent_snapshot_for_subject(&root, "1", "")
        .await
        .unwrap()
        .unwrap()
        .session
        .subagents;
    let summary = &shown.subagents[0];
    assert_eq!((summary.unfinished_tasks, summary.unread_tasks), (0, 1));
    let ended_task_ids: Vec<String> = store
        .tasks_for_owner(&root, "1", "", &subagent.subagent_id, None, Some(20))
        .await
        .unwrap()
        .items
        .into_iter()
        .map(|task| task.task_id)
        .collect();
    let read = store
        .mark_read_for_owner(&root, "1", "", &subagent.subagent_id, &ended_task_ids)
        .await
        .unwrap();
    assert_eq!(read.unread_tasks, 0);
    db.close().await.unwrap();
}

#[actix_web::test]
async fn a_personal_subagent_requests_a_central_web_read() {
    desk_diagnose_core::future::boxed(personal_worker_web_request_scenario).await;
}

async fn personal_worker_web_request_scenario() {
    use desk_diagnose_core::dynamic_run::{
        AGENT_RUN_EVENT_SCHEMA_VERSION, AgentRunEvent, AgentRunEventKind, PermissionRequestState,
        PermissionRequestedEvent,
    };
    use desk_diagnose_core::seam::{ClaimTurnParams, SessionSeam};
    let listener = std::sync::Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let db = database(listener.local_addr().unwrap()).await;
    crate::device_code_store::get_or_create(&db, "worker-mac")
        .await
        .unwrap();
    let connections = web::Data::new(SharedConnectionMap::new());
    let (subagent, _) = desk_diagnose_core::future::boxed(|| {
        assign_one_task(&db, listener.clone(), connections, true, "worker-web")
    })
    .await;
    let store = crate::agent_subagent_store::SubAgentStore::new(db.clone());
    let destination = crate::model_provider::load(&db)
        .await
        .unwrap()
        .destination_identity()
        .unwrap();
    let claim = ClaimTurnParams {
        conversation_id: subagent.child_conversation_id.clone(),
        actor_id: "1".into(),
        device_id: String::new(),
        policy_revision: desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
        current_pdp_scope: desk_agent_protocol::AgentScope {
            granted: vec![desk_agent_protocol::Capability::WebFetchPage],
            expires_at: None,
            policy_name: None,
        },
        turn_id: "worker-turn".into(),
        request_id: Some("worker-request".into()),
        connection_id: None,
        trigger_origin: desk_diagnose_core::session::TriggerOrigin::SubAgentMailbox,
        now: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    };
    let crate::agent_subagent_store::MailboxClaimOutcome::Claimed(claimed) =
        store.claim_mailbox_turn(&claim, false).await.unwrap()
    else {
        panic!("subagent claim");
    };
    let mut child = claimed.session;
    assert!(child.device_id.is_empty());
    // The worker proposes a fresh scheduled task like its main conversation;
    // the owner reviews it in the task list.
    let target = child.admitted_agent_request_targets().unwrap()[0].clone();
    let call = desk_diagnose_core::chat::ToolCall {
        id: "worker-schedule".into(),
        name: desk_agent_protocol::tool_names::SCHEDULE_REQUEST.into(),
        arguments_json: json!({"kind":"fresh_task","target_ref":target.reference,
            "title":"Release check","prompt":"Read the release notes again",
            "rule":{"kind":"once","at":"2099-01-01T00:00:00Z"}})
        .to_string(),
    };
    let mut parent = desk_diagnose_core::model_message_labels::model_bound_user_message(
        "worker-plan".into(),
        "Schedule a release check".into(),
        destination.clone(),
    )
    .unwrap();
    parent.role = desk_diagnose_core::chat::ChatRole::Assistant;
    parent.turn_id = child.current_turn_id.clone();
    parent.replay_disposition = Some(desk_diagnose_core::replay::ReplayDisposition::NotRequired {
        source_context_key: desk_diagnose_core::replay::SourceContextKey::derive(
            desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            "test",
            "test",
            "test",
        ),
    });
    parent
        .tool_calls
        .push(desk_diagnose_core::chat::ToolCallRef {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments_json: call.arguments_json.clone(),
        });
    child.conversation.push(parent);
    crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .save(&mut child)
        .await
        .unwrap();
    crate::schedule_store::ScheduleStore::new(db.clone())
        .manage_from_session(
            &mut child,
            &call,
            &desk_diagnose_core::model_observability::tool::ToolObservation::default(),
        )
        .await
        .unwrap();
    let proposal: Value = serde_json::from_str(&child.conversation.last().unwrap().text).unwrap();
    let task = crate::schedule_store::ScheduleStore::new(db.clone())
        .read(1, proposal["schedule_id"].as_str().unwrap())
        .await
        .unwrap();
    assert_eq!(task.kind, "fresh_task");
    // A child's fresh-task proposal pauses the child's turn for a decision.
    assert_eq!(task.status, "pending_review");
    assert_eq!(
        task.proposal_conversation_id.as_deref(),
        Some(child.conversation_id.as_str())
    );
    assert_eq!(
        desk_diagnose_core::proposal_review::awaiting_proposal(
            &child,
            &call.id,
            child.current_turn_id.as_deref().unwrap(),
            1,
        )
        .map(|pause| pause.id),
        Some(task.schedule_id.clone())
    );
    let request = desk_diagnose_core::permission_tools::build_permission_request(
        &desk_diagnose_core::chat::ToolCall {
            id: "worker-web-plan".into(),
            name: desk_diagnose_core::permission_tools::REQUEST_CAPABILITY_GRANTS_TOOL_NAME.into(),
            arguments_json: json!({"items":[{
                "item_id": "web", "tool_name": "web_fetch_page",
                "exact_input": {"url": "https://example.com/releases"},
                "suggested_max_uses": 1,
                "reason": "Read the release notes",
            }]})
            .to_string(),
        },
        &desk_diagnose_core::ai_agent::ai_agent_provider_registry(),
        "worker-web-permission".into(),
        child.input_revision,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    )
    .unwrap();
    assert!(desk_diagnose_core::agent_policy::is_targetless_permission(
        &child, &request
    ));
    child.add_permission_request(request.clone()).unwrap();
    child.last_event_seq += 1;
    let event = PermissionRequestedEvent {
        approval_mode_revision: None,
        event: AgentRunEvent {
            schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
            event_id: "worker-web-request-event".into(),
            run_id: child.conversation_id.clone(),
            event_seq: child.last_event_seq,
            input_revision: child.input_revision,
            kind: AgentRunEventKind::PermissionRequested,
            correlation_id: Some(request.request_id.clone()),
            source_envelope_ids: vec![],
            result_envelope_ids: vec![],
            created_at: request.created_at.clone(),
        },
        request,
    };
    // A seeded child is saved as an ordinary session, never as main history.
    assert!(child.agent_data.is_some());
    crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .save(&mut child)
        .await
        .unwrap();
    crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .save_permission_request(&mut child, &event)
        .await
        .unwrap();
    let stored = PersistedAgentSession::decode_json(
        &crate::entity::agent_session::Entity::find()
            .filter(crate::entity::agent_session::Column::ConversationId.eq(&child.conversation_id))
            .one(&db)
            .await
            .unwrap()
            .unwrap()
            .state_json,
    )
    .unwrap();
    assert_eq!(
        stored.permission_requests.last().unwrap().state,
        PermissionRequestState::Pending
    );
    db.close().await.unwrap();
}

type Reply = Box<dyn FnOnce(&[u8]) -> String + Send>;

/// Serve the synthetic model until aborted: title requests get a title and
/// every other request takes the next scripted reply.
fn serve_model(
    listener: std::sync::Arc<TcpListener>,
    script: Vec<Reply>,
) -> tokio::task::JoinHandle<()> {
    let script = std::sync::Arc::new(std::sync::Mutex::new(
        script
            .into_iter()
            .collect::<std::collections::VecDeque<_>>(),
    ));
    actix_web::rt::spawn(async move {
        loop {
            let script = script.clone();
            capture_one_openai_request_with_reply(listener.as_ref(), move |body| {
                if String::from_utf8_lossy(body).contains("Create a short conversation title") {
                    return original_input::memory_sse(
                        json!({"content":r#"{"title":"Synthetic conversation"}"#}),
                        "stop",
                    );
                }
                let next = script.lock().unwrap().pop_front();
                next.expect("an unscripted model request")(body)
            })
            .await;
        }
    })
}

fn calls(
    id: &str,
    name: &'static str,
    arguments: impl FnOnce(&[u8]) -> Value + Send + 'static,
) -> Reply {
    let id = id.to_owned();
    Box::new(move |body| {
        original_input::memory_sse(
            json!({"tool_calls":[tool_call(&id, name, arguments(body))]}),
            "tool_calls",
        )
    })
}

fn answer(text: &'static str) -> Reply {
    Box::new(move |_| original_input::memory_sse(json!({"content":text}), "stop"))
}

/// A main agent that waits for updates ends its turn with a durable wait;
/// its subagent's report resolves the wait and continues the main turn.
#[actix_web::test]
async fn a_main_agent_waits_for_its_subagent_to_report() {
    desk_diagnose_core::future::boxed(|| main_wait_round_trip(true)).await;
}

/// Automatic follow-up governs background results only: with it off, a main
/// agent waiting on its subagent still wakes on the report.
#[actix_web::test]
async fn with_automatic_follow_up_off_a_waiting_main_agent_still_gets_its_subagent_reply() {
    desk_diagnose_core::future::boxed(|| main_wait_round_trip(false)).await;
}

async fn main_wait_round_trip(auto_follow_up: bool) {
    use crate::agent_subagent_store::{SubAgentStore, SubAgentTurn};
    let listener = std::sync::Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let db = database(listener.local_addr().unwrap()).await;
    if !auto_follow_up {
        crate::automation_policy::set_auto_trigger_for_test(&db, false).await;
    }
    let connections = web::Data::new(SharedConnectionMap::new());
    let task_id = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let assigned = task_id.clone();
    let server = serve_model(
        listener.clone(),
        vec![
            calls(
                "load-0",
                "describe_tools",
                |_| json!({"tool_names":["subagent_manage"]}),
            ),
            calls(
                "create-0",
                "subagent_manage",
                |_| json!({"operation":"create","name":"checker","instructions":"Check the supplied values"}),
            ),
            calls("assign-0", "subagent_manage_task", |body| {
                json!({"operation":"assign","subagent_id":last_tool_result(body)["subagent_id"],"title":"Report the value",
                    "details":"The supplied value is 42.","acceptance_criteria":["Report it"]})
            }),
            calls("wait-0", "subagent_wait", |_| json!({})),
            calls("finish-0", "subagent_report", move |_| {
                json!({"operation":"update_task","task_id":*assigned.lock().unwrap(),"state":"done",
                    "expected_revision":1,"summary":"The value is 42."})
            }),
            answer("subagent-done"),
            answer("main-reviewed"),
        ],
    );
    run_turn_inner(
        connections.clone(),
        db.clone(),
        "waiting-turn".into(),
        "controller".into(),
        String::new(),
        1,
        String::new(),
        AiAgentAsk {
            client_timezone: "UTC".into(),
            question: "Delegate and wait".into(),
            client_message_id: "waiting-message".into(),
            conversation_id: Some("waiting".into()),
            ..Default::default()
        },
        None,
    )
    .await;
    let store = SubAgentStore::new(db.clone());
    let [subagent]: [_; 1] = crate::entity::agent_subagent::Entity::find()
        .all(&db)
        .await
        .unwrap()
        .try_into()
        .unwrap();
    let root = subagent.root_conversation_id.clone();
    // The waiting main conversation is stored idle with its wait.
    let main = store.main_session(&root, "1", "").await.unwrap();
    assert!(main.subagent_wait.is_some());
    assert!(!main.turn_state.is_active());
    assert!(store.wake_candidates(8).await.unwrap().is_empty());
    let [task]: [_; 1] = crate::entity::agent_subagent_task::Entity::find()
        .all(&db)
        .await
        .unwrap()
        .try_into()
        .unwrap();
    *task_id.lock().unwrap() = task.task_id;
    let gate = crate::ai_agent_gate::global_ai_agent_gate();
    let (candidates, _) = store.mailbox_candidates(0, 8).await.unwrap();
    let [candidate]: [_; 1] = candidates.try_into().unwrap();
    let outcome = resume_subagent_turn(
        connections.clone(),
        db.clone(),
        &gate,
        SubAgentTurn::Child {
            session: candidate.session,
            device_ready: false,
            read_context: candidate.read_context,
        },
    )
    .await
    .unwrap();
    assert_eq!(outcome, LoopOutcome::Answered("subagent-done".into()));
    // The finished task wakes the waiting main conversation, which reads
    // the update in place of the pending wait result.
    let [wake]: [_; 1] = store.wake_candidates(8).await.unwrap().try_into().unwrap();
    let session = store
        .main_session(&wake.root_conversation_id, &wake.actor_id, &wake.device_id)
        .await
        .unwrap();
    let outcome = resume_subagent_turn(
        connections,
        db.clone(),
        &gate,
        SubAgentTurn::MainWake { session },
    )
    .await
    .unwrap();
    assert_eq!(outcome, LoopOutcome::Answered("main-reviewed".into()));
    let main = store.main_session(&root, "1", "").await.unwrap();
    assert!(main.subagent_wait.is_none());
    let receipt = main
        .conversation
        .iter()
        .find(|message| message.tool_call_id.as_deref() == Some("wait-0"))
        .unwrap();
    assert!(receipt.text.contains("\"ready\""), "{}", receipt.text);
    assert!(store.wake_candidates(8).await.unwrap().is_empty());
    server.abort();
    db.close().await.unwrap();
}
