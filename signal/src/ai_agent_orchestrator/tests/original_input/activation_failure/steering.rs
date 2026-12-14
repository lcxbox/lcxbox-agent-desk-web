//! Keep one actual provider stream open while a second owner connection
//! changes the running task through the signal control-frame authorizer.

use super::*;
use crate::control_authorizer::SignalControlAuthorizer;
use desk_agent_protocol::{
    agent_event::AgentEventKind, ai_agent::AgentInputIntent, content_safety::StreamRetractionReason,
};
use desk_signal_facade::service::{ControlFrameAuthorizer, ControlFrameOutcome};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;

const ORIGINAL: &str = "Prepare the waterfall report";
const ADJUSTMENT: &str = "Only include the autumn observations";
const ANSWER: &str = "Here are the autumn observations.";

struct Browser {
    actor: ConnectionState,
    frames: mpsc::UnboundedReceiver<SignalingModel>,
}

impl Browser {
    async fn connect(host: &Host, name: &str) -> Self {
        use actix_web::body::MessageBody;
        let (actor, peer) = host.owner_browser(name).await;
        let (tx, frames) = mpsc::unbounded_channel();
        actix_web::rt::spawn(async move {
            let mut body = std::pin::pin!(peer.into_body());
            let mut codec = actix_http::ws::Codec::new().client_mode();
            let mut buffer = bytes::BytesMut::new();
            while let Some(chunk) = std::future::poll_fn(|cx| body.as_mut().poll_next(cx)).await {
                buffer.extend_from_slice(&chunk.unwrap());
                for frame in decode_frames(&mut codec, &mut buffer) {
                    if tx.send(serde_json::from_value(frame).unwrap()).is_err() {
                        return;
                    }
                }
            }
        });
        Self { actor, frames }
    }

    async fn ask(
        &self,
        authorizer: &SignalControlAuthorizer,
        connections: &SharedConnectionMap,
        id: &str,
        question: &str,
        intent: AgentInputIntent,
    ) -> String {
        let ask = AiAgentAsk {
            question: question.into(),
            client_message_id: id.into(),
            conversation_id: Some("activation-conversation".into()),
            client_timezone: "UTC".into(),
            intent,
            ..Default::default()
        };
        let frame =
            SignalingModel::new_request(SignalingType::AskAiAgent, None, Some(&ask)).unwrap();
        assert!(matches!(
            authorizer
                .authorize(&self.actor, connections, &frame, None)
                .await,
            ControlFrameOutcome::Handled
        ));
        frame.request_id
    }

    async fn receive(&mut self, kind: AgentEventKind) -> AiAgentEvent {
        loop {
            let frame = self.frames.recv().await.unwrap();
            let event: AiAgentEvent = frame.get_data().unwrap();
            if event.kind == kind {
                if kind == AgentEventKind::Status {
                    if event.main_request_id.is_none() {
                        continue;
                    }
                    assert_eq!(frame.signaling_type, SignalingType::AiAgentUpdated);
                    assert_eq!(frame.request_id, event.request_id);
                } else {
                    assert_eq!(frame.signaling_type, SignalingType::AiAgentProgressChanged);
                    assert_ne!(frame.request_id, event.request_id);
                }
                return event;
            }
            assert!(
                !matches!(
                    event.kind,
                    AgentEventKind::Answer
                        | AgentEventKind::Error
                        | AgentEventKind::Retracted
                        | AgentEventKind::ToolStarted
                ),
                "{event:?}"
            );
        }
    }
}

/// Send a complete SSE delta, retaining the rest of the HTTP response.
async fn partial_answer(listener: &TcpListener) -> (tokio::net::TcpStream, String) {
    let (socket, _) = listener.accept().await.unwrap();
    let mut reader = BufReader::new(socket);
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        assert_ne!(reader.read_line(&mut headers).await.unwrap(), 0);
    }
    let length = headers
        .lines()
        .find_map(|header| {
            let (name, value) = header.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .unwrap();
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await.unwrap();
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains(ORIGINAL) && !body.contains(ADJUSTMENT));
    let mut socket = reader.into_inner();
    let partial = "data: {\"choices\":[{\"delta\":{\"content\":\"Unfinished draft\"},\"finish_reason\":null}]}\n\n";
    let late = memory_sse(serde_json::json!({"content":" obsolete answer"}), "stop");
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{partial}",
        partial.len() + late.len()
    );
    socket.write_all(response.as_bytes()).await.unwrap();
    (socket, late)
}

#[actix_web::test]
async fn a_second_browser_steers_before_the_blocked_provider_returns() {
    let host = host("steering-model").await;
    // Finish the one-off conversation title call before blocking the next turn.
    host.answer_first().await;
    let mut first = Browser::connect(&host, "first-owner").await;
    let mut second = Browser::connect(&host, "second-owner").await;
    let authorizer = SignalControlAuthorizer::new(
        host.db.clone(),
        host.connections.clone(),
        std::sync::Arc::new(crate::ai_agent_gate::AiAgentGate::new(
            desk_agent_protocol::ai_agent::AiAgentSettings {
                revision: 1,
                enabled: true,
            },
        )),
    );
    let sessions = crate::agent_session_store::SignalAgentSessionStore::new(host.db.clone());
    let worker = actix_web::rt::spawn(host.executor.run());
    tokio::time::timeout(MODEL_IO_TIMEOUT, async {
        let original = first
            .ask(
                &authorizer,
                &host.connections,
                "original-message",
                ORIGINAL,
                AgentInputIntent::Queue {},
            )
            .await;
        let queued = first.receive(AgentEventKind::Status).await;
        assert_eq!(queued.request_id, original);
        assert_eq!(queued.status.as_deref(), Some("queued"));
        let session = queued.main_request_session_id.unwrap();
        let (mut blocked, late) = partial_answer(&host.listener).await;
        let partial = first.receive(AgentEventKind::Partial).await;
        assert_eq!(Some(&partial.request_id), queued.main_request_id.as_ref());
        let running = sessions
            .read_snapshot_for_subject(&session, "1", "")
            .await
            .unwrap()
            .unwrap();
        let adjustment = second
            .ask(
                &authorizer,
                &host.connections,
                "adjustment-message",
                ADJUSTMENT,
                AgentInputIntent::Steer {
                    expected: running.steer_target.unwrap(),
                },
            )
            .await;
        let accepted = second.receive(AgentEventKind::Status).await;
        assert_eq!(accepted.request_id, adjustment);
        assert_eq!(accepted.status.as_deref(), Some("accepted"));
        assert_eq!(accepted.main_request_waiting, Some(false));
        assert_eq!(
            accepted.client_message_id.as_deref(),
            Some("adjustment-message")
        );
        assert_eq!(accepted.input_revision, Some(running.input_revision + 1));
        let answer = memory_sse(serde_json::json!({"content":ANSWER}), "stop");
        let next = capture_one_openai_request_with_sse(&*host.listener, &answer).await;
        let next: serde_json::Value = serde_json::from_slice(&next).unwrap();
        let messages = next["messages"].to_string();
        let user_inputs: Vec<_> = next["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "user")
            .map(|message| message["content"].to_string())
            .collect();
        let instructions = user_inputs.join("\n");
        assert_eq!(instructions.matches(ORIGINAL).count(), 1);
        assert_eq!(instructions.matches(ADJUSTMENT).count(), 1);
        assert!(instructions.find(ORIGINAL).unwrap() < instructions.find(ADJUSTMENT).unwrap());
        assert!(!messages.contains("Unfinished draft"));

        // The client may already have dropped its old HTTP connection.
        let _ = blocked.write_all(late.as_bytes()).await;
        let retracted = first.receive(AgentEventKind::Retracted).await;
        assert_eq!(retracted.request_id, partial.request_id);
        assert_eq!(
            retracted.retraction_reason,
            Some(StreamRetractionReason::Superseded)
        );
        let start = second.receive(AgentEventKind::TurnStarted).await;
        assert_eq!(start.seq, 0);
        assert_eq!(start.input_revision, accepted.input_revision);
        assert_eq!(start.main_request_id, accepted.main_request_id);
        assert_eq!(start.turn_id, Some(format!("steer-{}", start.request_id)));
        let answer = second.receive(AgentEventKind::Answer).await;
        assert_eq!(answer.turn_id, start.turn_id);
        assert!(answer.seq > start.seq);
        assert_eq!(Some(&answer.request_id), accepted.main_request_id.as_ref());
        assert_eq!(answer.answer.as_deref(), Some(ANSWER));
        // The answer frame follows persistence of the text. The lease owner
        // advances the input watermark only when it finishes the turn.
        let saved = loop {
            let snapshot = sessions
                .read_snapshot_for_subject(&session, "1", "")
                .await
                .unwrap()
                .unwrap();
            if !snapshot.active {
                break snapshot;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        assert_eq!(saved.input_revision, running.input_revision + 1);
        assert_eq!(saved.handled_input_seq, saved.latest_input_seq);
        assert_eq!(
            saved
                .messages
                .iter()
                .filter(|m| m.text == ADJUSTMENT)
                .count(),
            1
        );
        assert_eq!(
            saved.messages.iter().filter(|m| m.text == ANSWER).count(),
            1
        );
        assert!(
            !saved
                .messages
                .iter()
                .any(|m| m.text.contains("Unfinished draft") || m.text.contains("obsolete answer"))
        );
    })
    .await
    .expect("the replacement plan must reach the gateway before the first lease heartbeat");
    worker.abort();
}
