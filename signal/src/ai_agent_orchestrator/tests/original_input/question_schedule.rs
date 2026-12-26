use super::*;
use crate::entity::agent_schedule;
use desk_agent_protocol::ai_agent::owner_question::{OwnerAnswer, OwnerQuestionAction};
use desk_diagnose_core::session::{PersistedAgentSession, TriggerOrigin};
use sea_orm::{EntityTrait, PaginatorTrait};
use serde_json::{Value, json};

const ASK: &str = "ask-call";
const TIMER: &str = "timer-call";

fn is_title(request: &Value) -> bool {
    request["messages"][0]["content"]
        .as_str()
        .is_some_and(|text| text.contains("Create a short conversation title"))
}

fn tool_result(request: &Value, call_id: &str) -> String {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == call_id)
        .and_then(|m| m["content"].as_str())
        .unwrap_or_else(|| panic!("missing result of {call_id}"))
        .to_owned()
}

/// The next main model request after ensuring every `required_tool` is loaded.
async fn next_model_request_with_tools(
    listener: &TcpListener,
    required_tools: &[&str],
    reply: impl FnOnce(&Value) -> String,
) -> Value {
    let mut reply = Some(reply);
    loop {
        let request = next_model_request(listener, |request| {
            let names = tool_names(request);
            if required_tools
                .iter()
                .all(|required| names.iter().any(|name| name == required))
            {
                (reply.take().unwrap())(request)
            } else {
                super::permission_object::tool_reply_with_id(
                    "load-schedule-tools",
                    "describe_tools",
                    json!({"tool_names": required_tools}),
                )
            }
        })
        .await;
        if reply.is_none() {
            return request;
        }
    }
}

/// The next main model request, answering any title request on the way.
async fn next_model_request(listener: &TcpListener, reply: impl FnOnce(&Value) -> String) -> Value {
    let mut reply = Some(reply);
    loop {
        let mut main = None;
        tokio::time::timeout(
            MODEL_IO_TIMEOUT,
            capture_one_openai_request_with_reply(listener, |body| {
                let request: Value = serde_json::from_slice(body).unwrap();
                if is_title(&request) {
                    return memory_sse(json!({"content":r#"{"title":"Timers"}"#}), "stop");
                }
                let sse = (reply.take().unwrap())(&request);
                main = Some(request);
                sse
            }),
        )
        .await
        .expect("model request timed out");
        if let Some(request) = main {
            return request;
        }
    }
}

/// Wait for a turn while answering only title requests.
async fn finish(listener: &TcpListener, running: actix_web::rt::task::JoinHandle<()>) {
    tokio::pin!(running);
    loop {
        tokio::select! {
            joined = &mut running => {
                joined.unwrap();
                return;
            }
            _ = capture_one_openai_request_with_reply(listener, |body| {
                let request: Value = serde_json::from_slice(body).unwrap();
                assert!(is_title(&request), "unexpected model request");
                memory_sse(json!({"content":r#"{"title":"Timers"}"#}), "stop")
            }) => {}
        }
    }
}

fn tool_call(id: &str, name: &str, arguments: Value) -> String {
    memory_sse(
        json!({"tool_calls":[{
            "index":0,"id":id,"type":"function",
            "function":{"name":name,"arguments":arguments.to_string()}
        }]}),
        "tool_calls",
    )
}

async fn stored(db: &sea_orm::DatabaseConnection) -> (String, PersistedAgentSession) {
    let row = crate::entity::agent_session::Entity::find()
        .one(db)
        .await
        .unwrap()
        .unwrap();
    let session = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    (row.conversation_id, session)
}

#[derive(Clone, Copy, PartialEq)]
enum Desktop {
    Unselected,
    Online,
    Disconnected,
}

async fn scenario(desktop: Desktop) {
    use desk_agent_protocol::{Capability, computer_use::*};
    use desk_signal_facade::model::os::OperationSystemEnum;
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
    let owner = crate::control_authorizer::SINGLE_ACCOUNT_USER_ID;
    let device = "question-device";
    let host = format!("live-{device}");
    let cache = crate::computer_use_readiness::global_computer_use_readiness_cache();
    let selected = desktop != Desktop::Unselected;
    let _peer = if selected {
        crate::device_code_store::get_or_create(&db, device)
            .await
            .unwrap();
        let peer =
            register_request_device(&connections, device, device, OperationSystemEnum::Mac).await;
        cache_selected_device_readiness(
            device,
            vec![ComputerUseCapabilityReadiness {
                capability: Capability::DesktopSessionInspect,
                adapter: ComputerUseAdapterRef {
                    kind: ComputerUseAdapterKind::MacosAccessibility,
                    version: desk_diagnose_core::ai_agent::MACOS_ACCESSIBILITY_ADAPTER_VERSION
                        .into(),
                },
                supported: true,
                ready: true,
                reason: None,
            }],
            false,
        );
        Some(peer)
    } else {
        None
    };
    let running = {
        let db = db.clone();
        let connections = connections.clone();
        let target = if selected {
            host.clone()
        } else {
            "offline-host".into()
        };
        actix_web::rt::spawn(async move {
            run_turn_inner(
                connections,
                db,
                "question-transport".into(),
                "controller".into(),
                target,
                owner,
                device.into(),
                AiAgentAsk {
                    selected_capability_ids: selected
                        .then(|| "desktop.session.inspect".to_owned())
                        .into_iter()
                        .collect(),
                    client_timezone: "UTC".into(),
                    question: "Set up reminders to check the backups".into(),
                    client_message_id: "question-input".into(),
                    conversation_id: Some("question-schedule-entry".into()),
                    ..Default::default()
                },
                None,
            )
            .await;
        })
    };
    // The owner's own turn asks a question first.
    let first = next_model_request(&listener, |_| {
        tool_call(
            ASK,
            desk_diagnose_core::owner_question::TOOL,
            json!({"questions":[{"question":"How long until the check?"}]}),
        )
    })
    .await;
    let first_tools = tool_names(&first);
    assert!(first_tools.iter().any(|name| name == "ask_user"));
    assert!(
        first["messages"].as_array().unwrap().iter().any(|message| {
            message["content"].as_str().is_some_and(|prompt| {
                prompt.contains("<capability_index>") && prompt.contains("request_scheduled_task")
            })
        }),
        "request_scheduled_task should remain discoverable in the system index"
    );
    finish(&listener, running).await;
    let (conversation, paused) = stored(&db).await;
    if selected {
        let frozen = SignalAgentRunEventStore::new(db.clone())
            .original_read_context(
                InputSubject {
                    run_id: &conversation,
                    actor_id: &paused.actor_id,
                    device_id: device,
                    client_conversation_id: Some("question-schedule-entry"),
                },
                paused.input_revision,
            )
            .await
            .unwrap()
            .unwrap();
        assert!(
            frozen
                .tool_names
                .iter()
                .any(|name| name == "inspect_desktop_session"),
            "{:?}",
            frozen.tool_names
        );
        assert!(
            paused
                .scope_snapshot
                .granted
                .contains(&Capability::DesktopSessionInspect)
        );
    }
    if desktop == Desktop::Disconnected {
        connections.write().await.remove(&host);
    }
    let wait_id = paused.owner_question.as_ref().unwrap().view.wait_id.clone();
    assert_eq!(
        crate::decision_resume::settle_question(
            &db,
            &owner.to_string(),
            &conversation,
            &wait_id,
            Some((
                "submit",
                &OwnerQuestionAction::Answer {
                    answers: vec![OwnerAnswer::Text {
                        value: "Ten minutes".into(),
                    }],
                    secret_inputs: vec![],
                }
            )),
        )
        .await
        .unwrap(),
        "answered"
    );

    // The answer resumes the same request, which plans as the owner's turn did.
    let resumer = {
        let db = db.clone();
        let connections = connections.clone();
        actix_web::rt::spawn(async move {
            crate::decision_resume::DecisionResumeExecutor::new(
                db,
                connections,
                crate::ai_agent_gate::global_ai_agent_gate(),
            )
            .scan_once(0)
            .await
            .unwrap();
        })
    };
    let resumed = next_model_request_with_tools(
        &listener,
        &["request_scheduled_task", "list_scheduled_tasks"],
        |_| {
            tool_call(
                TIMER,
                "request_scheduled_task",
                json!({"kind":"conversation_resume","title":"Backup check","prompt":"Check the backups again","rule":{"kind":"after_confirmation","delay_seconds":600}}),
            )
        },
    )
    .await;
    assert!(tool_result(&resumed, ASK).contains("Ten minutes"));
    let resumed_tools = tool_names(&resumed);
    for name in ["request_scheduled_task", "list_scheduled_tasks"] {
        assert!(
            resumed_tools.iter().any(|tool| tool == name),
            "{name} {resumed_tools:?}"
        );
    }
    let receipt = next_model_request(&listener, |_| {
        memory_sse(json!({"content":"The backup check is scheduled."}), "stop")
    })
    .await;
    let receipt: Value = serde_json::from_str(&tool_result(&receipt, TIMER)).unwrap();
    assert_eq!(receipt["kind"], "conversation_resume", "{receipt}");
    assert_eq!(receipt["awaiting_decision"], false, "{receipt}");
    finish(&listener, resumer).await;

    // The owner's timer is enabled at once without a review.
    assert_eq!(agent_schedule::Entity::find().count(&db).await.unwrap(), 1);
    let timer = agent_schedule::Entity::find()
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(timer.kind, "conversation_resume");
    assert_eq!(timer.status, "active");
    let (_, session) = stored(&db).await;
    assert_eq!(session.trigger_origin, TriggerOrigin::ProposalDecision);
    assert!(session.decision_pause.is_none());
    if selected {
        use desk_diagnose_core::context_attachment::AttachmentState;
        cache.remove_connection(&host);
        let desktop_context = session
            .context_attachments
            .iter()
            .find(|a| {
                a.device_id == device
                    && a.object_ref.source_capability_id == "desktop.session.inspect"
            })
            .unwrap();
        assert_eq!(
            matches!(desktop_context.state, AttachmentState::Active),
            desktop == Desktop::Online
        );
        assert_eq!(
            session
                .scope_snapshot
                .granted
                .contains(&Capability::DesktopSessionInspect),
            desktop == Desktop::Online
        );
    }
    assert_eq!(
        crate::entity::agent_decision_resume::Entity::find()
            .count(&db)
            .await
            .unwrap(),
        1
    );
}

#[test]
fn an_owner_answer_resumes_a_turn_that_creates_the_owner_timer_on_small_stacks() {
    for bytes in [1024 * 1024, 2 * 1024 * 1024] {
        std::thread::Builder::new()
            .name("question-schedule".into())
            .stack_size(bytes)
            .spawn(|| {
                actix_web::rt::System::new().block_on(async {
                    tokio::time::timeout(SCENARIO_TIMEOUT, scenario(Desktop::Unselected))
                        .await
                        .expect("question schedule scenario timed out")
                })
            })
            .unwrap()
            .join()
            .unwrap();
    }
}

#[actix_web::test]
async fn an_owner_answer_reprojects_the_selected_desktop_on_the_current_connection() {
    for desktop in [Desktop::Online, Desktop::Disconnected] {
        tokio::time::timeout(SCENARIO_TIMEOUT, scenario(desktop))
            .await
            .unwrap();
    }
}
