//! A queued request whose first activation ends before native admission is
//! retried with bounded backoff and shown as failed, never streamed.

use super::*;
use crate::entity::agent_main_request as request;
use desk_agent_protocol::ai_agent::{MainRequestFailure, MainRequestState};
use sea_orm::{ColumnTrait, ConnectionTrait, QueryFilter, sea_query::Expr};

mod steering;

struct Host {
    db: DatabaseConnection,
    listener: std::sync::Arc<TcpListener>,
    connections: web::Data<SharedConnectionMap>,
    executor: main_requests::SignalMainRequestExecutor,
    _directory: tempfile::TempDir,
}

async fn host(model: &str) -> Host {
    crate::ai_agent_gate::enable_test_host();
    let listener = std::sync::Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let directory = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("activation.db").display()
    );
    let db = crate::config::test_support::Database::connect(&url)
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    save_model(&db, &listener, Some(model)).await;
    let connections = web::Data::new(SharedConnectionMap::new_oss());
    let gate = std::sync::Arc::new(crate::ai_agent_gate::AiAgentGate::new(
        desk_agent_protocol::ai_agent::AiAgentSettings {
            revision: 1,
            enabled: true,
        },
    ));
    let executor =
        main_requests::SignalMainRequestExecutor::new(db.clone(), connections.clone(), gate);
    Host {
        db,
        listener,
        connections,
        executor,
        _directory: directory,
    }
}

async fn save_model(db: &DatabaseConnection, listener: &TcpListener, model: Option<&str>) {
    let config = match model {
        Some(model) => crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            model: Some(model.to_owned()),
            base_url: Some(format!("http://{}", listener.local_addr().unwrap())),
            api_key: Some("test-only-key".into()),
            max_context_tokens: Some(131_072),
            ..Default::default()
        },
        None => crate::model_provider::ModelProviderConfig::default(),
    };
    crate::model_provider::save(db, config).await.unwrap();
}

impl Host {
    async fn submit(&self, message_id: &str, question: &str) -> request::Model {
        submit_owner_turn(
            web::Data::new(SharedConnectionMap::new_oss()),
            self.db.clone(),
            format!("submit-{message_id}"),
            "closed-browser".into(),
            String::new(),
            crate::control_authorizer::SINGLE_ACCOUNT_USER_ID,
            String::new(),
            AiAgentAsk {
                question: question.into(),
                client_message_id: message_id.into(),
                conversation_id: Some("activation-conversation".into()),
                client_timezone: "UTC".into(),
                ..Default::default()
            },
            Vec::new(),
        )
        .await;
        request::Entity::find()
            .filter(request::Column::ClientMessageId.eq(message_id))
            .one(&self.db)
            .await
            .unwrap()
            .unwrap()
    }

    async fn reload(&self, row: &request::Model) -> request::Model {
        request::Entity::find_by_id(row.id)
            .one(&self.db)
            .await
            .unwrap()
            .unwrap()
    }

    async fn owner_browser(&self, name: &str) -> (ConnectionState, actix_web::HttpResponse) {
        use desk_signal_facade::model::{
            auth_context::AuthContext, os::OperationSystemEnum, signal::RemoteDeskTypeEnum,
        };
        let peer =
            register_request_device(&self.connections, name, "Browser", OperationSystemEnum::Mac)
                .await;
        let mut connections = self.connections.write().await;
        let id = format!("live-{name}");
        let mut browser = connections.get(&id).unwrap().clone();
        let model = std::sync::Arc::make_mut(&mut browser.model);
        model.peer.remote_desk_type = RemoteDeskTypeEnum::Browser;
        model.device_id = None;
        browser.auth_context = AuthContext::cookie(
            crate::control_authorizer::SINGLE_ACCOUNT_USER_ID,
            RemoteDeskTypeEnum::Browser,
        );
        browser.lifecycle = Default::default();
        connections.insert(id, browser.clone());
        (browser, peer)
    }

    /// The submitting browser is connected and authenticated as the owner.
    async fn attach_browser(&self, row: &request::Model) -> actix_web::HttpResponse {
        let (_, peer) = self.owner_browser("activation-browser").await;
        request::Entity::update_many()
            .col_expr(
                request::Column::ReplyConnectionId,
                Expr::value("live-activation-browser"),
            )
            .filter(request::Column::Id.eq(row.id))
            .exec(&self.db)
            .await
            .unwrap();
        peer
    }

    async fn scan(&self) {
        tokio::time::timeout(SCENARIO_TIMEOUT, self.executor.scan_once(0))
            .await
            .unwrap()
            .unwrap();
    }

    /// Stand in for the elapsed backoff of every queued row.
    async fn elapse_backoff(&self) {
        request::Entity::update_many()
            .col_expr(request::Column::ActivationRetryAtMs, Expr::value(1_i64))
            .filter(request::Column::ActivationRetryAtMs.is_not_null())
            .exec(&self.db)
            .await
            .unwrap();
    }

    async fn elapse_coordination_retry(&self) {
        request::Entity::update_many()
            .col_expr(request::Column::RetryAtMs, Expr::value(1_i64))
            .filter(request::Column::RetryAtMs.is_not_null())
            .exec(&self.db)
            .await
            .unwrap();
    }

    /// Run one owner request to its answer so the conversation has a session.
    async fn answer_first(&self) {
        let first = self.submit("first-input", "Answer the first input").await;
        let listener = self.listener.clone();
        let answer = actix_web::rt::spawn(async move {
            let sse = memory_sse(serde_json::json!({"content":"First answer"}), "stop");
            capture_openai_answer_with_title(listener.as_ref(), &sse).await
        });
        self.scan().await;
        tokio::time::timeout(MODEL_IO_TIMEOUT, answer)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(self.reload(&first).await.state, "activated");
        assert!(
            main_request::recovery_heads(&self.db, 0, 4)
                .await
                .unwrap()
                .is_empty()
        );
    }
}

async fn no_frame(peer: actix_web::HttpResponse) {
    let mut body = peer.into_body();
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(300),
            receive_device_frame_from(&mut body),
        )
        .await
        .is_err(),
        "a withheld activation sends no browser frame"
    );
}

#[actix_web::test]
async fn activation_without_a_model_backs_off_silently_and_fails_with_a_generic_reason() {
    let host = host("activation-model").await;
    let row = host.submit("no-model", "Needs a model").await;
    let peer = host.attach_browser(&row).await;
    save_model(&host.db, &host.listener, None).await;
    for attempt in 1..main_request::MAX_ACTIVATION_ATTEMPTS {
        host.scan().await;
        let saved = host.reload(&row).await;
        assert_eq!(saved.state, main_request::QUEUED);
        assert_eq!(saved.activation_attempts, attempt);
        assert!(saved.activation_retry_at_ms.is_some());
        assert!(saved.pending_input_json.is_some());
        // The backoff holds the row until it elapses.
        host.scan().await;
        assert_eq!(host.reload(&row).await.activation_attempts, attempt);
        host.elapse_backoff().await;
    }
    host.scan().await;
    let failed = host.reload(&row).await;
    assert_eq!(failed.state, "failed");
    assert_eq!(
        failed.activation_attempts,
        main_request::MAX_ACTIVATION_ATTEMPTS
    );
    let [receipt]: [_; 1] = main_request::receipts(
        &host.db,
        &row.actor_id,
        &row.conversation_id,
        Some(&row.request_id),
    )
    .await
    .unwrap()
    .try_into()
    .unwrap();
    assert_eq!(receipt.state, MainRequestState::Failed);
    assert_eq!(receipt.failure, Some(MainRequestFailure::ActivationFailed));
    assert!(receipt.error_code.is_none());
    host.scan().await;
    assert_eq!(host.reload(&row).await, failed, "no further execution");
    no_frame(peer).await;
}

#[actix_web::test]
async fn activation_records_a_failed_destination_resolution() {
    let host = host("activation-model").await;
    let row = host.submit("destination", "Resolve the destination").await;
    crate::ai_agent_orchestrator::activation_faults::fail_destination(&row.request_id);
    host.scan().await;
    let saved = host.reload(&row).await;
    assert_eq!(saved.state, main_request::QUEUED);
    assert_eq!(saved.activation_attempts, 1);
    assert!(saved.activation_retry_at_ms.is_some());
}

#[actix_web::test]
async fn a_turn_that_fails_after_admission_keeps_its_session_failure() {
    let host = host("activation-model").await;
    let row = host.submit("admitted", "Fail after admission").await;
    let peer = host.attach_browser(&row).await;
    // The model endpoint refuses connections once the input is admitted.
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = closed.local_addr().unwrap();
    drop(closed);
    crate::model_provider::save(
        &host.db,
        crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            model: Some("activation-model".into()),
            base_url: Some(format!("http://{address}")),
            api_key: Some("test-only-key".into()),
            max_context_tokens: Some(131_072),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    host.scan().await;
    let saved = host.reload(&row).await;
    assert_eq!(saved.state, "activated");
    assert_eq!(saved.activation_attempts, 0);
    assert!(saved.activation_retry_at_ms.is_none());
    let mut body = peer.into_body();
    let frame = tokio::time::timeout(MODEL_IO_TIMEOUT, receive_device_frame_from(&mut body))
        .await
        .unwrap();
    assert_eq!(frame.signaling_type, SignalingType::AiAgentProgressChanged);
    assert_ne!(frame.request_id, row.request_id);
    let event: AiAgentEvent = frame.get_data().unwrap();
    assert_eq!(event.request_id, row.request_id);
    assert_eq!(event.status.as_deref(), Some("accepted"));
}

/// Another instance changed the second request between the batch read and its
/// reservation: the round rolls back and charges nothing.
#[actix_web::test]
async fn a_changed_batch_ends_the_round_without_charging_the_head() {
    let host = host("activation-model").await;
    host.answer_first().await;
    let b = host.submit("batch-b", "Coordinate B").await;
    let c = host.submit("batch-c", "Coordinate C").await;
    host.db
        .execute_unprepared(&format!(
            "CREATE TRIGGER concurrent_activation_failure AFTER UPDATE OF coordination_attempts \
             ON agent_main_request WHEN NEW.id = {} BEGIN UPDATE agent_main_request \
             SET activation_attempts = activation_attempts + 1 WHERE id = {}; END",
            b.id, c.id
        ))
        .await
        .unwrap();
    host.scan().await;
    for row in [&b, &c] {
        let saved = host.reload(row).await;
        assert_eq!(saved.state, main_request::QUEUED);
        assert_eq!(saved.coordination_attempts, 0);
        assert_eq!(saved.activation_attempts, 0);
        assert!(saved.activation_retry_at_ms.is_none());
    }
    host.db
        .execute_unprepared("DROP TRIGGER concurrent_activation_failure")
        .await
        .unwrap();
}

/// A coordination model that keeps failing spends coordination attempts only.
#[actix_web::test]
async fn persistent_coordination_failure_exhausts_coordination_not_activation() {
    let host = host("activation-model").await;
    host.answer_first().await;
    let b = host.submit("exhaust-b", "Coordinate B").await;
    let c = host.submit("exhaust-c", "Coordinate C").await;
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = closed.local_addr().unwrap();
    drop(closed);
    let db = host.db.clone();
    // The same model at a refusing endpoint keeps the queued destination.
    crate::model_provider::save(
        &db,
        crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            model: Some("activation-model".into()),
            base_url: Some(format!("http://{address}")),
            api_key: Some("test-only-key".into()),
            max_context_tokens: Some(131_072),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    for attempt in 1..=3 {
        host.scan().await;
        let saved = host.reload(&b).await;
        assert_eq!(saved.coordination_attempts, attempt);
        assert_eq!(saved.activation_attempts, 0);
        host.elapse_coordination_retry().await;
    }
    for row in [&b, &c] {
        let [receipt]: [_; 1] = main_request::receipts(
            &host.db,
            &row.actor_id,
            &row.conversation_id,
            Some(&row.request_id),
        )
        .await
        .unwrap()
        .try_into()
        .unwrap();
        assert_eq!(
            receipt.failure,
            Some(MainRequestFailure::CoordinationExhausted)
        );
        assert_eq!(host.reload(row).await.activation_attempts, 0);
    }
}

/// An error before the attempt registers the request's call token is retried
/// on the next scan without charging the request.
#[actix_web::test]
async fn an_error_before_the_call_registration_is_not_charged() {
    use sea_orm::{ActiveModelTrait, Set};
    let host = host("activation-model").await;
    let row = host.submit("unregistered", "Check readiness first").await;
    let now = desk_agent_data_store::datetime::utc_now();
    let session = crate::entity::agent_session::ActiveModel {
        conversation_id: Set(row.conversation_id.clone()),
        actor_id: Set(row.actor_id.clone()),
        device_id: Set(String::new()),
        state_json: Set("{}".into()),
        conversation_schema_version: Set(None),
        version: Set(0),
        lease_token: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&host.db)
    .await
    .unwrap();
    for _ in 0..main_request::MAX_ACTIVATION_ATTEMPTS {
        host.scan().await;
    }
    let saved = host.reload(&row).await;
    assert_eq!(saved.state, main_request::QUEUED);
    assert_eq!(saved.activation_attempts, 0);
    assert!(saved.activation_retry_at_ms.is_none());
    crate::entity::agent_session::Entity::delete_by_id(session.id)
        .exec(&host.db)
        .await
        .unwrap();
}

/// Point the model at an endpoint that refuses connections, keeping the
/// queued destination; an admitted turn then fails after admission.
async fn refuse_model_calls(db: &DatabaseConnection) {
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = closed.local_addr().unwrap();
    drop(closed);
    crate::model_provider::save(
        db,
        crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            model: Some("activation-model".into()),
            base_url: Some(format!("http://{address}")),
            api_key: Some("test-only-key".into()),
            max_context_tokens: Some(131_072),
            ..Default::default()
        },
    )
    .await
    .unwrap();
}

/// An attempt stalls right before admission while a newer attempt takes the
/// row over: the stale attempt admits nothing and is not charged, and the
/// newer attempt then admits the request.
#[actix_web::test]
async fn a_stalled_attempt_admits_nothing_after_a_newer_claim() {
    let host = host("activation-model").await;
    let row = host.submit("stalled-head", "Admit me once").await;
    refuse_model_calls(&host.db).await;
    let db = host.db.clone();
    let request = row.clone();
    crate::ai_agent_orchestrator::activation_faults::run_before_admission(
        &row.request_id,
        move || async move {
            let current =
                desk_agent_data_store::entity::agent_main_request::Entity::find_by_id(request.id)
                    .one(&db)
                    .await
                    .unwrap()
                    .unwrap();
            main_request::claim_activation(&db, &current)
                .await
                .unwrap()
                .unwrap();
        },
    );
    host.scan().await;
    let stale = host.reload(&row).await;
    assert_eq!(stale.state, main_request::QUEUED);
    assert!(stale.input_revision.is_none());
    assert_eq!(stale.activation_attempts, 0);
    host.scan().await;
    let admitted = host.reload(&row).await;
    assert_eq!(admitted.state, "activated");
    assert_eq!(admitted.activation_attempts, 0);
}

/// Every text frame decoded so far; frames Actix merged into one chunk are
/// all returned, and a partial frame stays buffered for the next chunk.
fn decode_frames(
    codec: &mut actix_http::ws::Codec,
    buffer: &mut bytes::BytesMut,
) -> Vec<serde_json::Value> {
    use tokio_util::codec::Decoder;
    let mut frames = Vec::new();
    while let Some(frame) = codec.decode(buffer).unwrap() {
        if let actix_http::ws::Frame::Text(text) = frame {
            frames.push(serde_json::from_slice(&text).unwrap());
        }
    }
    frames
}

/// Every frame a browser connection received until it stays quiet.
async fn browser_frames(peer: actix_web::HttpResponse) -> Vec<serde_json::Value> {
    use actix_web::body::MessageBody;
    let mut body = peer.into_body();
    let mut codec = actix_http::ws::Codec::new().client_mode();
    let mut buffer = bytes::BytesMut::new();
    let mut frames = Vec::new();
    while let Ok(Some(chunk)) = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        std::future::poll_fn(|cx| std::pin::Pin::new(&mut body).poll_next(cx)),
    )
    .await
    {
        buffer.extend_from_slice(&chunk.unwrap());
        frames.extend(decode_frames(&mut codec, &mut buffer));
    }
    frames
}

fn accepted_frames(frames: &[serde_json::Value]) -> usize {
    frames
        .iter()
        .filter(|frame| frame.to_string().contains(r#""status":"accepted""#))
        .count()
}

#[test]
fn accepted_frames_merged_into_one_chunk_are_all_counted() {
    use tokio_util::codec::Encoder;
    let frame = serde_json::to_string(&SignalingModel::new(
        "merged",
        SignalingType::AiAgentUpdated,
        None,
        Some("browser".into()),
        serde_json::to_value(AgentEvent::status("merged", 1, "accepted")).ok(),
        None,
    ))
    .unwrap();
    let mut server = actix_http::ws::Codec::new();
    let mut chunk = bytes::BytesMut::new();
    for _ in 0..2 {
        server
            .encode(
                actix_http::ws::Message::Text(frame.clone().into()),
                &mut chunk,
            )
            .unwrap();
    }
    // Half of the second frame arrives with a later chunk.
    let rest = chunk.split_off(chunk.len() - 3);
    let mut client = actix_http::ws::Codec::new().client_mode();
    let mut frames = decode_frames(&mut client, &mut chunk);
    assert_eq!(accepted_frames(&frames), 1);
    chunk.extend_from_slice(&rest);
    frames.extend(decode_frames(&mut client, &mut chunk));
    assert_eq!(accepted_frames(&frames), 2);
}

/// A newer attempt admits the request while an older one stalls before
/// admission: the older attempt finds the native input but may not resume
/// it, so only the newer attempt is accepted.
#[actix_web::test]
async fn a_stalled_attempt_does_not_resume_input_a_newer_attempt_admitted() {
    let host = host("activation-model").await;
    let row = host.submit("stalled-replay", "Admit me once").await;
    let peer = host.attach_browser(&row).await;
    refuse_model_calls(&host.db).await;
    let (db, connections) = (host.db.clone(), host.connections.clone());
    crate::ai_agent_orchestrator::activation_faults::run_before_admission(
        &row.request_id,
        move || async move {
            let newer = main_requests::SignalMainRequestExecutor::new(
                db,
                connections,
                std::sync::Arc::new(crate::ai_agent_gate::AiAgentGate::new(
                    desk_agent_protocol::ai_agent::AiAgentSettings {
                        revision: 1,
                        enabled: true,
                    },
                )),
            );
            newer.scan_once(0).await.unwrap();
        },
    );
    host.scan().await;
    let admitted = host.reload(&row).await;
    assert_eq!(admitted.state, "activated");
    assert_eq!(admitted.input_revision, Some(1));
    assert_eq!(admitted.activation_attempts, 0);
    let snapshot = crate::agent_session_store::SignalAgentSessionStore::new(host.db.clone())
        .read_snapshot_for_subject(&row.conversation_id, &row.actor_id, "")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.input_revision, 1, "one native input");
    let accepted = accepted_frames(&browser_frames(peer).await);
    assert_eq!(accepted, 1, "only the newer attempt is accepted");
}

/// A device-bound message queued before a read tool was enabled: activation
/// exposes only the frozen read tools, so admission succeeds and the native
/// input keeps the frozen read scope.
#[actix_web::test]
async fn a_device_bound_activation_keeps_its_frozen_read_scope() {
    use desk_signal_facade::model::os::OperationSystemEnum;
    let host = host("activation-model").await;
    let device = "bound-device";
    crate::device_code_store::get_or_create(&host.db, device)
        .await
        .unwrap();
    register_request_device(
        &host.connections,
        device,
        device,
        OperationSystemEnum::Linux,
    )
    .await;
    submit_owner_turn(
        host.connections.clone(),
        host.db.clone(),
        "submit-bound".into(),
        "closed-browser".into(),
        format!("live-{device}"),
        crate::control_authorizer::SINGLE_ACCOUNT_USER_ID,
        device.into(),
        AiAgentAsk {
            question: "Check this device".into(),
            client_message_id: "bound-message".into(),
            conversation_id: Some("bound-conversation".into()),
            client_timezone: "UTC".into(),
            ..Default::default()
        },
        Vec::new(),
    )
    .await;
    let row = request::Entity::find()
        .filter(request::Column::ClientMessageId.eq("bound-message"))
        .one(&host.db)
        .await
        .unwrap()
        .unwrap();
    // The read tool was enabled only after the message was queued.
    let mut frozen = main_request::FrozenRequestInput::decode(&row).unwrap();
    let enabled_later = [
        desk_agent_protocol::tool_names::WEB_SEARCH,
        desk_agent_protocol::tool_names::WEB_FETCH_PAGE,
    ]
    .into_iter()
    .find(|name| frozen.reads.tool_names.iter().any(|tool| tool == name))
    .expect("the device turn offers a public web read");
    frozen.reads.tool_names.retain(|tool| tool != enabled_later);
    request::Entity::update_many()
        .col_expr(
            request::Column::PendingInputJson,
            Expr::value(serde_json::to_string(&frozen).unwrap()),
        )
        .filter(request::Column::Id.eq(row.id))
        .exec(&host.db)
        .await
        .unwrap();
    refuse_model_calls(&host.db).await;
    host.scan().await;
    let admitted = host.reload(&row).await;
    assert_eq!(admitted.state, "activated", "{admitted:?}");
    assert_eq!(admitted.activation_attempts, 0);
    let stored = crate::agent_run_event_store::SignalAgentRunEventStore::new(host.db.clone())
        .original_read_context(
            crate::agent_run_event_store::InputSubject {
                run_id: &row.conversation_id,
                actor_id: &row.actor_id,
                device_id: device,
                client_conversation_id: frozen.ask.conversation_id.as_deref(),
            },
            admitted.input_revision.unwrap() as u64,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored, frozen.reads);
}

/// A destination decision of an attempt that lost the row closes nothing;
/// the current attempt's decision still closes it.
#[actix_web::test]
async fn a_stale_destination_decision_does_not_close_a_newer_attempt() {
    let host = host("activation-model").await;
    let row = host.submit("stale-destination", "Keep me open").await;
    let older = main_request::claim_activation(&host.db, &row)
        .await
        .unwrap()
        .unwrap();
    let newer = main_request::claim_activation(&host.db, &host.reload(&row).await)
        .await
        .unwrap()
        .unwrap();
    let close = |claim| {
        main_requests::fail_destination(
            &host.db,
            &row.actor_id,
            &row.conversation_id,
            &row.conversation_id,
            &row.request_id,
            Some(claim),
        )
    };
    close(older).await.unwrap();
    assert_eq!(host.reload(&row).await.state, main_request::QUEUED);
    close(newer).await.unwrap();
    let [receipt]: [_; 1] = main_request::receipts(
        &host.db,
        &row.actor_id,
        &row.conversation_id,
        Some(&row.request_id),
    )
    .await
    .unwrap()
    .try_into()
    .unwrap();
    assert_eq!(
        receipt.failure,
        Some(MainRequestFailure::DestinationChanged)
    );
}

/// A device request was admitted, but the process stopped before its first
/// claim. Its resume replays the admitted input with the same read scope and
/// keeps desktop reads as planning candidates.
#[actix_web::test]
async fn an_admitted_device_request_resumes_with_its_usual_tools() {
    use desk_signal_facade::model::os::OperationSystemEnum;
    let host = host("activation-model").await;
    let device = "resumed-device";
    crate::device_code_store::get_or_create(&host.db, device)
        .await
        .unwrap();
    register_request_device(
        &host.connections,
        device,
        device,
        OperationSystemEnum::Linux,
    )
    .await;
    submit_owner_turn(
        host.connections.clone(),
        host.db.clone(),
        "submit-resumed".into(),
        "closed-browser".into(),
        format!("live-{device}"),
        crate::control_authorizer::SINGLE_ACCOUNT_USER_ID,
        device.into(),
        AiAgentAsk {
            question: "Check this device again".into(),
            client_message_id: "resumed-message".into(),
            conversation_id: Some("resumed-conversation".into()),
            client_timezone: "UTC".into(),
            ..Default::default()
        },
        Vec::new(),
    )
    .await;
    let row = request::Entity::find()
        .filter(request::Column::ClientMessageId.eq("resumed-message"))
        .one(&host.db)
        .await
        .unwrap()
        .unwrap();
    let frozen = main_request::FrozenRequestInput::decode(&row).unwrap();
    // Admission commits without the first claim.
    let providers = ai_agent_provider_registry();
    let input = crate::agent_run_event_store::AppendUserFollowupParams {
        client_timezone: frozen.ask.client_timezone.clone(),
        temporary_conversation: None,
        event_id: frozen.ask.client_message_id.clone(),
        run_id: row.conversation_id.clone(),
        client_conversation_id: frozen.ask.conversation_id.clone(),
        actor_id: row.actor_id.clone(),
        device_id: device.into(),
        target_refs: vec![],
        surface: AgentSessionSurface::AiAgent,
        policy_revision: PERSONAL_AGENT_POLICY_REVISION,
        current_scope: AgentScope {
            granted: frozen
                .reads
                .tool_names
                .iter()
                .filter_map(|name| providers.capability_for_tool(name))
                .map(|capability| capability.required_capability)
                .collect(),
            expires_at: frozen.reads.expires_at.clone(),
            policy_name: None,
        },
        read_context: Some(frozen.reads.clone()),
        message: desk_diagnose_core::model_message_labels::model_bound_user_message(
            frozen.ask.client_message_id.clone(),
            frozen.ask.question.clone(),
            frozen.destination.clone(),
        )
        .unwrap(),
        created_at: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
        entered_secret_refs: Vec::new(),
        upload_ids: Vec::new(),
        explicit_skills: Vec::new(),
        device_upload_inputs: Vec::new(),
        verified_device_uploads: Vec::new(),
    };
    SignalAgentRunEventStore::new(host.db.clone())
        .admit_user_input(
            &input,
            None,
            OwnerAdmission::Activate {
                issue_source: None,
                request_id: &row.request_id,
            },
        )
        .await
        .unwrap()
        .native()
        .unwrap();
    let admitted = host.reload(&row).await;
    assert_eq!(admitted.state, "activated");
    assert!(admitted.pending_input_json.is_some(), "not claimed yet");

    let listener = host.listener.clone();
    let model = actix_web::rt::spawn(async move {
        capture_openai_answer_with_title(
            listener.as_ref(),
            &memory_sse(serde_json::json!({"content":"Resumed"}), "stop"),
        )
        .await
        .0
    });
    host.scan().await;
    let resumed = host.reload(&row).await;
    assert!(
        resumed.pending_input_json.is_none(),
        "the resumed turn claims the input: {resumed:?}"
    );
    let body: serde_json::Value = serde_json::from_slice(
        &tokio::time::timeout(MODEL_IO_TIMEOUT, model)
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    // The resumed turn offers its recorded reads again.
    let text = body.to_string();
    for recorded in &frozen.reads.tool_names {
        assert!(text.contains(recorded.as_str()), "{recorded} is offered");
    }
    let stored = SignalAgentRunEventStore::new(host.db.clone())
        .original_read_context(
            crate::agent_run_event_store::InputSubject {
                run_id: &row.conversation_id,
                actor_id: &row.actor_id,
                device_id: device,
                client_conversation_id: frozen.ask.conversation_id.as_deref(),
            },
            admitted.input_revision.unwrap() as u64,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored, frozen.reads);
}

/// The frozen-read cap of a queued input removes only reads its input could
/// have recorded: desktop reads stay planning candidates.
#[test]
fn the_frozen_read_cap_keeps_planning_desktop_reads() {
    let registry = ai_agent_provider_registry().registered_tools();
    let tool = |name: &str| {
        registry
            .iter()
            .find(|tool| tool.name() == name)
            .unwrap_or_else(|| panic!("{name} is registered"))
    };
    let recorded = vec![desk_agent_protocol::tool_names::WEB_FETCH_PAGE.to_string()];
    assert!(crate::ai_agent_orchestrator::exposed_for_frozen_reads(
        tool(desk_agent_protocol::tool_names::WEB_FETCH_PAGE),
        &recorded
    ));
    assert!(!crate::ai_agent_orchestrator::exposed_for_frozen_reads(
        tool(desk_agent_protocol::tool_names::WEB_SEARCH),
        &recorded
    ));
    assert!(crate::ai_agent_orchestrator::exposed_for_frozen_reads(
        tool("desktop_capture_screen"),
        &recorded
    ));
}
