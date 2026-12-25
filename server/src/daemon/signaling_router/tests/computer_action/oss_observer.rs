//! Feed daemon-produced frames to the OSS observer for an original foreground waiter.
use super::*;
use desk_signal::entity::{
    agent_action_item as work, agent_capability_dispatch_outbox as outbox,
    agent_grant_reservation as reservation, agent_session,
};
use desk_signal::remote_tool_edge::{
    SignalComputerActionObserver, SignalComputerActionPendingStore,
};
use desk_signal_facade::model::{
    auth_context::AuthContext,
    connection::{ConnectionModel, ConnectionState},
    peer::PeerInfo,
    signal::RemoteDeskTypeEnum,
};
use desk_signal_facade::service::ComputerActionObserver;
use sea_orm::{ActiveModelTrait, ConnectionTrait, Schema, Set};

/// The OSS foreground path reads the original action, dispatch intent and committed
/// reservation before completing its waiter, including for inline browser work.
async fn foreground_db(
    p: &SealedComputerActionPlan,
) -> desk_signal::config::connection::DatabaseConnection {
    let db = crate::model::oss_config::TestDatabase::connect("sqlite::memory:")
        .await
        .unwrap();
    let backend = db.get_database_backend();
    let schema = Schema::new(backend);
    for table in [
        schema.create_table_from_entity(agent_session::Entity),
        schema.create_table_from_entity(work::Entity),
        schema.create_table_from_entity(outbox::Entity),
        schema.create_table_from_entity(reservation::Entity),
    ] {
        db.execute(&table).await.unwrap();
    }
    let now = desk_agent_data_store::datetime::utc_now();
    let work_id: i64 = p.work_id.parse().unwrap();
    let dispatch_payload = serde_json::json!({
        "source": {"Grant":"grant"}, "window_digest":null, "reservation_id": "reservation", "generation":1,
        "call_id":p.action_request_id,"input_revision":1,"input_watermark":1,
        "canonical_input_json":"{}","canonical_input_digest_sha256":p.draft_hash,
        "provider_id":"browser","capability_id":"browser.page.open","tool_name":"browser_open_page",
        "work_id":work_id,"dispatch_id":p.execution_generation,
        "observed_authority": {
            "target_session_id":null,"envelope_ids":[],"provider_id":"browser","capability_id":"browser.page.open",
            "tool_name":"browser_open_page","tool_schema_version":1,"effect":"read_external","risk_tier":"r1",
            "canonical_input_sha256":p.draft_hash,"resources":[],"operations":[],"export_destinations":[]
        }
    });
    let mut prepared_payload = dispatch_payload.clone();
    prepared_payload["proposal"] = serde_json::json!({
        "message_id": "assistant-1",
        "call_id": "model-call-1",
        "envelope_id": "envelope-1",
        "member_generation": null,
    });
    let prepared_json = prepared_payload.to_string();
    let dispatch_json = dispatch_payload.to_string();
    work::ActiveModel {
        id: Set(work_id),
        kind: Set(desk_signal::capability_grant_store::CAPABILITY_WORK_KIND.into()),
        action_request_id: Set(p.action_request_id.clone()),
        conversation_id: Set("conversation".into()),
        turn_id: Set("turn".into()),
        tool_call_id: Set(p.action_request_id.clone()),
        actor_id: Set(p.approved_actor_id.clone()),
        target_device_id: Set(p.device_id.clone()),
        status: Set("running".into()),
        attempt: Set(1),
        execution_id: Set(Some(format!("capability:{}:1", p.action_request_id))),
        dispatched_attempt: Set(Some(1)),
        dispatch_intent_at: Set(Some(now)),
        draft_hash: Set(p.draft_hash.clone()),
        policy_revision: Set(1),
        is_side_effecting: Set(false),
        payload_json: Set(prepared_json),
        payload_schema_version: Set(3),
        completion_event_id: Set("completion".into()),
        completion_delivery_state: Set("pending".into()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    outbox::ActiveModel {
        dispatch_id: Set(p.execution_generation.clone()),
        call_id: Set(p.action_request_id.clone()),
        work_id: Set(work_id),
        reservation_id: Set("reservation".into()),
        generation: Set(1),
        state: Set("sending".into()),
        payload_json: Set(dispatch_json),
        payload_schema_version: Set(2),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    reservation::ActiveModel {
        reservation_id: Set("reservation".into()),
        origin_reservation_id: Set(Some("reservation".into())),
        grant_id: Set(Some("grant".into())),
        run_id: Set("conversation".into()),
        call_id: Set(p.action_request_id.clone()),
        work_id: Set(work_id),
        canonical_input_digest_sha256: Set(p.draft_hash.clone()),
        state: Set(desk_signal::capability_grant_store::RESERVATION_STATUS_COMMITTED.into()),
        generation: Set(1),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    db
}

async fn host(device: &str) -> ConnectionState {
    let req = actix_web::test::TestRequest::get()
        .insert_header(("upgrade", "websocket"))
        .insert_header(("connection", "upgrade"))
        .insert_header(("sec-websocket-version", "13"))
        .insert_header(("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="))
        .to_http_request();
    let payload = <actix_web::web::Payload as actix_web::FromRequest>::from_request(
        &req,
        &mut actix_web::dev::Payload::None,
    )
    .await
    .unwrap();
    let (_, socket, _) = actix_ws::handle(&req, payload).unwrap();
    ConnectionState {
        lifecycle: Default::default(),
        client_id: Some(device.into()),
        model: ConnectionModel {
            connection_id: "original-device-link".into(),
            ip: None,
            version_info: None,
            peer: PeerInfo {
                remote_desk_type: RemoteDeskTypeEnum::Server,
                operation_system: Default::default(),
                display_name: None,
            },
            exec_capabilities: Default::default(),
            ai_agent_settings: None,
            device_id: None,
            owner_node_id: None,
            requester_is_owner: false,
        }
        .into(),
        session: Arc::new(tokio::sync::RwLock::new(socket)),
        terminal_connection_ids: Default::default(),
        request_callback_map: Default::default(),
        device_code: None,
        auth_context: AuthContext::token_auth(1, 1, RemoteDeskTypeEnum::Server),
    }
}

#[actix_web::test]
async fn oss_observer_ignores_a_duplicate_error_then_wakes_the_original_waiter_on_worker_exit() {
    let (mut ctx, mut original) = make_ctx_with_rx().await;
    let mut action_plan = plan();
    action_plan.action_request_id =
        desk_diagnose_core::native_ids::background_action("conversation", "turn", "model-call-1");
    if let ComputerActionKind::Browser(browser) = &mut action_plan.actions[0].action {
        browser.call_id = action_plan.action_request_id.clone();
    }
    let (p, _, mut worker) = super::lifecycle::send_action_plan(&mut ctx, action_plan).await;
    assert!(matches!(
        worker.try_recv().unwrap(),
        ServiceToWorker::ComputerActionPlan(_)
    ));
    let pending = Arc::new(SignalComputerActionPendingStore::default());
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    assert!(pending.register(
        p.execution_generation.clone(),
        "original-device-link".into(),
        tx
    ));
    let observer = SignalComputerActionObserver::new(pending, foreground_db(&p).await);
    let host = host(&p.device_id).await;
    let mut competing = TestUpstream::new(&ctx.upstreams, "competing");
    ctx.connection_tx = Some(competing.sender.clone());
    super::lifecycle::from_socket(&ctx, &dispatch(&p), Some(dispatch_stamp(&p))).await;
    let error = read_response(&mut competing);
    assert_eq!(error.signaling_type, SignalingType::ComputerActionCompleted);
    assert_eq!(
        error.response_state.as_ref().unwrap().error_code,
        DeskErrorCode::INVALID_STATE.code()
    );
    observer.on_computer_action_lifecycle(&host, &error).await;
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    assert!(worker.try_recv().is_err());
    drop(worker);
    super::lifecycle::retire_closed_worker(&ctx).await;
    let lost = read_response(&mut original);
    observer.on_computer_action_lifecycle(&host, &lost).await;
    let result = rx.try_recv().unwrap().unwrap();
    assert_eq!(result.execution_generation, p.execution_generation);
    assert_eq!(result.result, ComputerActionResultClass::OutcomeUnknown);
    assert!(result.output.is_none() && result.facts.is_empty());
    assert!(original.try_recv().is_err() && competing.try_recv().is_err());
}

#[actix_web::test]
async fn directory_privacy_frame_reaches_only_the_registered_oss_waiter() {
    use desk_agent_protocol::{AgentError, AgentErrorKind};
    use desk_signal::remote_tool_edge::{SignalRemoteToolObserver, SignalRemoteToolPendingStore};
    use desk_signal_facade::service::RemoteToolObserver;
    use desk_utils::error::DeskErrorCode;
    let device = host("device").await;
    let pending = std::sync::Arc::new(SignalRemoteToolPendingStore::default());
    let observer = SignalRemoteToolObserver::new(pending.clone());
    for (kind, code) in [
        (
            AgentErrorKind::Timeout,
            DeskErrorCode::MAC_PRIVACY_PROMPT_PENDING,
        ),
        (
            AgentErrorKind::PermissionDenied,
            DeskErrorCode::MAC_PRIVACY_ACCESS_DENIED,
        ),
    ] {
        let id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = tokio::sync::oneshot::channel();
        assert!(pending.register(id.clone(), device.model.connection_id.clone(), tx));
        let (socket, mut frames) = tokio::sync::mpsc::unbounded_channel();
        crate::daemon::signaling_router::send_remote_read_result(
            &socket,
            &id,
            Err(AgentError {
                kind,
                error_code: Some(code.code()),
                message: "untrusted device detail".into(),
                safe_for_model: true,
                retryable: true,
            }),
        );
        let frame = serde_json::from_str(&frames.try_recv().unwrap()).unwrap();
        observer.on_remote_tool_response(&device, &frame).await;
        let error: AgentError = rx.await.unwrap().unwrap_err().into();
        assert_eq!(error.error_code, Some(code.code()));
        assert!(!error.retryable);
        let owner = desk_diagnose_core::device_privacy_prompt::owner_error(error);
        assert!(!owner.message.contains("untrusted device detail"));
    }
}

#[tokio::test]
async fn remote_read_result_preserves_device_upload_unavailable_code() {
    use desk_utils::error::DeskErrorCode;
    let (socket, mut frames) = tokio::sync::mpsc::unbounded_channel();
    let code = DeskErrorCode::AI_DEVICE_UPLOAD_UNAVAILABLE.code();
    crate::daemon::signaling_router::send_remote_read_result(
        &socket,
        "req-upload",
        Err(AgentError {
            kind: AgentErrorKind::InvalidInput,
            error_code: Some(code),
            message: "uploaded file is unavailable".into(),
            safe_for_model: true,
            retryable: false,
        }),
    );
    let model: SignalingModel = serde_json::from_str(&frames.try_recv().unwrap()).unwrap();
    let response: desk_agent_protocol::remote_tool::RemoteToolResponse = model.get_data().unwrap();
    match response {
        desk_agent_protocol::remote_tool::RemoteToolResponse::Error(err) => {
            assert_eq!(err.request_id, "req-upload");
            assert_eq!(err.error.error_code, Some(code));
        }
        other => panic!("expected RemoteToolResponse::Error, got {other:?}"),
    }
}
