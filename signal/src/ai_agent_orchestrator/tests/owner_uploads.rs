use super::*;
use desk_agent_data_store::upload_store;
use desk_diagnose_core::conversation_attachment::upload::PreparedUpload;
use sea_orm::EntityTrait;
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

mod provider {
    pub async fn run_on_stack<F, Fut, T>(bytes: Option<usize>, run: F) -> T
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = T> + 'static,
        T: Send + 'static,
    {
        let Some(bytes) = bytes else {
            return run().await;
        };
        let (sent, done) = tokio::sync::oneshot::channel();
        let child = std::thread::Builder::new()
            .stack_size(bytes)
            .spawn(move || {
                let result = actix_web::rt::System::new().block_on(run());
                assert!(sent.send(result).is_ok());
            })
            .unwrap();
        let result = done.await.unwrap();
        assert!(child.join().is_ok());
        result
    }
}

async fn scenario(stack_bytes: usize) {
    let directory = tempfile::tempdir().unwrap();
    let database_url = format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("uploads-small-stack.db").display()
    );
    let db = crate::config::test_support::Database::connect(database_url)
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::ai_agent_gate::enable_test_host();

    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let count = Arc::new(AtomicUsize::new(0));
    let seen_req = seen.clone();
    let step_count = count.clone();
    let server = actix_web::HttpServer::new(move || {
        let seen_req = seen_req.clone();
        let step_count = step_count.clone();
        actix_web::App::new().route(
            "/v1/chat/completions",
            actix_web::web::post().to(move |body: actix_web::web::Json<Value>| {
                let body = body.into_inner();
                seen_req.lock().unwrap().push(body.clone());
                let delta = if body["messages"][0]["content"]
                    .as_str()
                    .is_some_and(|text| text.contains("Create a short conversation title"))
                {
                    json!({"content": r#"{"title":"Service log"}"#})
                } else {
                    match step_count.fetch_add(1, Ordering::SeqCst) {
                        0 => {
                            let req_text = body.to_string();
                            assert!(
                                req_text.contains("att1") && req_text.contains("service.log"),
                                "expected work_state to list att1 and service.log: {req_text}"
                            );
                            json!({
                                "tool_calls": [{
                                    "index": 0,
                                    "id": "call-read-upload-1",
                                    "type": "function",
                                    "function": {
                                        "name": desk_diagnose_core::conversation_attachment::READ_ATTACHMENT_TOOL,
                                        "arguments": r#"{"attachment_id":"att1"}"#
                                    }
                                }]
                            })
                        }
                        1 => {
                            let tool_msg = body["messages"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .find(|m| {
                                    m["role"] == "tool"
                                        && m["tool_call_id"] == "call-read-upload-1"
                                })
                                .expect("missing read_conversation_attachment tool response");
                            let content = tool_msg["content"].as_str().unwrap();
                            assert!(
                                content.contains("owner uploaded failure line 42"),
                                "unexpected attachment read payload: {content}"
                            );
                            json!({"content": "Upload check passed"})
                        }
                        _ => panic!("unexpected upload model call"),
                    }
                };
                let reason = if delta.get("tool_calls").is_some() {
                    "tool_calls"
                } else {
                    "stop"
                };
                let first = json!({"choices":[{"delta":delta,"finish_reason":null}]});
                let last = json!({"choices":[{"delta":{},"finish_reason":reason}],"usage":{"prompt_tokens":4,"completion_tokens":3}});
                std::future::ready(
                    actix_web::HttpResponse::Ok()
                        .content_type("text/event-stream")
                        .body(format!("data: {first}\n\ndata: {last}\n\ndata: [DONE]\n\n")),
                )
            }),
        )
    })
    .workers(1)
    .disable_signals()
    .listen(listener)
    .unwrap()
    .run();
    let handle = server.handle();
    let server_task = actix_web::rt::spawn(server);

    crate::model_provider::save(
        &db,
        crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            model: Some("upload-model".into()),
            base_url: Some(format!("http://{addr}/v1")),
            api_key: Some("test-only-key".into()),
            max_context_tokens: Some(131_072),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let prepared = PreparedUpload {
        file_name: "service.log".into(),
        kind: desk_diagnose_core::conversation_attachment::ContentKind::Text,
        media_type: "text/plain".into(),
        content: b"line 1 ok\nowner uploaded failure line 42\n".to_vec(),
        size_bytes: 41,
        line_count: Some(2),
        width: None,
        height: None,
    };
    let owner_id = crate::control_authorizer::SINGLE_ACCOUNT_USER_ID.to_string();
    let staged = upload_store::stage(&db, &owner_id, &prepared, 10_000)
        .await
        .unwrap();

    let connections = web::Data::new(SharedConnectionMap::new());
    let run_db = db.clone();
    let upload_id = staged.id.clone();
    provider::run_on_stack(Some(stack_bytes), move || async move {
        tokio::time::timeout(
            SCENARIO_TIMEOUT,
            run_turn_inner(
                connections,
                run_db,
                "upload-transport-1".into(),
                "controller".into(),
                "offline-host".into(),
                crate::control_authorizer::SINGLE_ACCOUNT_USER_ID,
                "device".into(),
                AiAgentAsk {
                    client_timezone: "UTC".into(),
                    question: "Inspect the attached log".into(),
                    client_message_id: "upload-msg-1".into(),
                    conversation_id: Some("owner-upload-stack".into()),
                    upload_ids: vec![upload_id],
                    ..Default::default()
                },
                None,
            ),
        )
        .await
        .expect("upload turn timed out");
    })
    .await;

    let _ = tokio::time::timeout(MODEL_IO_TIMEOUT, handle.stop(false)).await;
    let _ = tokio::time::timeout(MODEL_IO_TIMEOUT, server_task).await;

    let row = crate::entity::agent_session::Entity::find()
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let session =
        desk_diagnose_core::session::PersistedAgentSession::decode_json(&row.state_json).unwrap();
    assert_eq!(session.owner_uploads.len(), 1);
    assert_eq!(session.owner_uploads[0].file_name, "service.log");
    assert!(
        session
            .conversation
            .iter()
            .any(|m| m.text == "Upload check passed")
    );
}

#[actix_web::test]
async fn owner_upload_admission_work_state_and_read_fit_small_stacks() {
    for bytes in [1024 * 1024, 2 * 1024 * 1024] {
        scenario(bytes).await;
    }
}
