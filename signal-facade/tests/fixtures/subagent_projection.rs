use desk_agent_protocol::data_lineage::DestinationIdentity;
use desk_diagnose_core::{
    chat::{ChatMessage, ToolCallRef},
    model_message_labels::model_bound_user_message,
    native_ids::{self, Kind},
    seam::ModelRequest,
    session::PersistedAgentSession,
    subagent::{projection, tools},
};
use serde_json::{Value, json};

pub fn request(child: bool) -> ModelRequest {
    let owner = model_bound_user_message(
        "owner".into(),
        "Check disk".into(),
        DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        },
    )
    .unwrap();
    let name = if child {
        "read_system_info"
    } else {
        tools::LIST_TASKS
    };
    let caller = ChatMessage::agent_tool_calls(
        "caller",
        "",
        vec![ToolCallRef {
            id: "list-call".into(),
            name: name.into(),
            arguments_json: "{}".into(),
        }],
    )
    .with_turn_id("turn");
    let item = |id, summary: &str| {
        json!({
            "task_id":native_ids::stable(Kind::Task,&id),
            "subagent_id":native_ids::stable(Kind::SubAgent,&"child"),
            "title":"Disk","state":"done","revision":3,
            "details":"Find free space","acceptance_criteria":["Size"],
            "result":{"summary":summary,"evidence_refs":["private-child-result"]},
            "ended_seq":1,"created_at":"2026-12-01T12:00:00Z","updated_at":"2026-12-01T12:00:02Z"
        })
    };
    let content = if child {
        "120 GB free".to_owned()
    } else {
        json!({"items":[item(1,"120 GB free"),item(2,"private-content-hidden")],"next_cursor":null})
            .to_string()
    };
    let mut result = ChatMessage::tool_result("private-child-result", "list-call", &content);
    result.tool_ok = Some(true);
    use desk_agent_protocol::agent_event::{ToolAuthority, ToolAuthorization, ToolStatus};
    result.tool_status = Some(ToolStatus::Completed);
    if child {
        result.authorization = Some(ToolAuthorization {
            authority: ToolAuthority::PolicyAuto,
            concrete_call_reviewed: false,
        });
    }
    result.set_label(Some(
        projection::envelope(
            "private-child-result",
            &content,
            name,
            std::slice::from_ref(owner.data_envelope.as_ref().unwrap()),
        )
        .unwrap(),
    ));
    let mut request = ModelRequest::text_only(
        vec![owner, caller, result],
        desk_diagnose_core::prompt::ResponseFormatSpec::None,
    );
    let mut references = desk_diagnose_core::ui_references::UiReferenceState::default();
    if child {
        let mut session =
            PersistedAgentSession::subagent_for_test("child", "owner", "device", "parent", &[]);
        session.conversation = request.messages.clone();
        references =
            PersistedAgentSession::decode_json(&session.encode_json_for_storage().unwrap())
                .unwrap()
                .ui_references;
    }
    references.observe(&request.messages).unwrap();
    request.ui_references = Some(references);
    request.custom_redaction = std::sync::Arc::new(
        desk_diagnose_core::redaction::CustomRules::compile(
            1,
            &[desk_diagnose_core::redaction::CustomRule {
                kind: "sensitive".into(),
                matcher: desk_diagnose_core::redaction::CustomMatcher::Pattern(
                    "private-content-hidden".into(),
                ),
            }],
        )
        .unwrap(),
    );
    request
}

pub async fn capture(anthropic: bool) -> (String, tokio::task::JoinHandle<Value>) {
    let frames = if anthropic {
        vec![
            json!({"type":"message_start","message":{"usage":{"input_tokens":5}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
            json!({"type":"message_stop"}),
        ]
    } else {
        vec![
            json!({"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1}}),
        ]
    };
    let mut body = String::new();
    for frame in frames {
        body.push_str(&format!("data: {frame}\n\n"));
    }
    if !anthropic {
        body.push_str("data: [DONE]\n\n");
    }
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );

    capture_http(response, false).await
}

pub async fn capture_http(
    response: String,
    responses: bool,
) -> (String, tokio::task::JoinHandle<Value>) {
    let (url, handle) = capture_rounds(vec![response], responses).await;
    (
        url,
        tokio::spawn(async move { handle.await.unwrap().pop().unwrap() }),
    )
}

pub async fn capture_rounds(
    replies: Vec<String>,
    responses: bool,
) -> (String, tokio::task::JoinHandle<Vec<Value>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let mut requests = Vec::new();
        for response in replies {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            let request = loop {
                let size = socket.read_buf(&mut received).await.unwrap();
                assert!(size > 0 && received.len() < 65536);
                if let Some(end) = received.windows(4).position(|w| w == b"\r\n\r\n") {
                    if responses {
                        let headers =
                            String::from_utf8_lossy(&received[..end]).to_ascii_lowercase();
                        assert!(headers.starts_with("post /v1/responses http/1.1"));
                        assert!(headers.contains("authorization: bearer "));
                    }
                    let length: usize = String::from_utf8_lossy(&received[..end])
                        .to_ascii_lowercase()
                        .lines()
                        .find_map(|header| header.strip_prefix("content-length:"))
                        .unwrap()
                        .trim()
                        .parse()
                        .unwrap();
                    if received.len() >= end + 4 + length {
                        break serde_json::from_slice(&received[end + 4..end + 4 + length])
                            .unwrap();
                    }
                }
            };
            socket.write_all(response.as_bytes()).await.unwrap();
            requests.push(request);
        }
        requests
    });
    (format!("http://{address}/v1"), handle)
}

pub fn check(body: &Value, child: bool) {
    let text = body.to_string();
    assert!(text.contains("120 GB free"), "{text}");
    assert!(
        text.contains("host_call") && text.contains("completed"),
        "{text}"
    );
    assert_eq!(text.contains("policy_auto"), child, "{text}");
    assert!(
        !text.contains("private-child-result")
            && !text.contains("evidence_refs")
            && !text.contains("private-content"),
        "{text}"
    );
    assert_eq!(text.contains("[evidence_ref=msg1]"), child, "{text}");
    assert_eq!(text.contains("evidence_count"), !child, "{text}");
    if !child {
        assert!(
            text.contains("<redacted:sensitive>") && text.contains("task1"),
            "{text}"
        );
    }
}
