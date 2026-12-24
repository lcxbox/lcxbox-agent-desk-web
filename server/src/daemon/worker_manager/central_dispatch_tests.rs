//! Central work names no desktop session: with resident workers only the single
//! Agent-ready session takes it, and a stop request reaches only the worker
//! still running its action.
use super::*;
use crate::daemon::session_target::SessionCandidate;
use desk_ipc_protocol::message::{
    ComputerActionCancelPayload, RemoteReadRequestPayload, SessionKey,
};
use desk_signal_facade::model::signal::SignalingType;

fn test_manager() -> (WorkerManager, WorkerMessageReceiver) {
    let settings = web::Data::from(Arc::new(crate::model::settings::SharedSettings::from(
        crate::model::settings::Settings::default(),
    )));
    WorkerManager::new(settings, PcRegistry::new())
}

fn key(name: &str) -> WorkerKey {
    WorkerKey {
        session: SessionKey {
            platform_session_id: name.to_string(),
            session_generation: 1,
        },
        desktop: DesktopTarget::LinuxSession,
    }
}

fn agent_ready(manager: &WorkerManager, key: &WorkerKey) {
    manager.session_targets.upsert(SessionCandidate {
        session: key.session.clone(),
        display_name: key.session.platform_session_id.clone(),
        session_type: Some("wayland".to_string()),
        seat: None,
        foreground: true,
        remote_desktop_ready: false,
        terminal_ready: false,
        file_ready: false,
        agent_ready: true,
    });
}

fn read(request_id: &str) -> ServiceToWorker {
    use desk_agent_protocol::{ContextKind, SystemInfoParams};
    read_context(
        request_id,
        ContextKind::SystemInfo(SystemInfoParams::default()),
    )
}

fn read_context(request_id: &str, kind: desk_agent_protocol::ContextKind) -> ServiceToWorker {
    use desk_agent_protocol::*;
    let input = OperationInput::ReadContext(ReadContextInput { kind });
    let envelope = AgentEnvelope {
        protocol_version: ProtocolVersion::default(),
        request_id: RequestId(request_id.into()),
        parent_task_id: None,
        target: TargetRef::default(),
        actor: ActorRef {
            actor_type: ActorType::System,
            actor_id: "central".into(),
        },
        caller: CallerRef {
            caller_type: CallerType::AiModel,
            model_provider: None,
            model_name: None,
            adapter: None,
        },
        scope: AgentScope {
            granted: vec![input.capability().unwrap()],
            expires_at: None,
            policy_name: None,
        },
        operation: AgentOperation {
            risk_hint: None,
            input,
        },
        audit: AuditMeta {
            approval_id: None,
            reason: None,
        },
    };
    ServiceToWorker::InvokeRemoteRead(RemoteReadRequestPayload {
        ui_ancestors: Default::default(),
        agent_session_upload_dir: None,
        request_id: request_id.into(),
        envelope: envelope.try_into().unwrap(),
    })
}

fn cancel(request_id: &str, generation: &str) -> ServiceToWorker {
    ServiceToWorker::ComputerActionCancel(ComputerActionCancelPayload {
        request_id: request_id.into(),
        connection_id: None,
        approved_actor_id: "1".into(),
        cancel: desk_agent_protocol::computer_use::ComputerActionCancel {
            work_id: "work".into(),
            action_request_id: "action".into(),
            execution_generation: generation.into(),
            reason: "stop".into(),
        },
    })
}

#[tokio::test]
async fn the_single_ready_session_takes_central_work_and_only_its_worker_answers() {
    let (manager, _messages) = test_manager();
    manager.enable_session_targeting_for_test();
    let only = key("only");
    agent_ready(&manager, &only);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let incarnation = manager.install_resident_for_test(only.clone(), tx).await;
    let (connection, _connection_rx) = mpsc::unbounded_channel();
    let dispatch_id = manager
        .reply_routes()
        .register(
            "central-read",
            &connection,
            SignalingType::RemoteToolOutputUpdated,
            "lost".into(),
        )
        .unwrap();

    manager
        .send_to_central_worker(read(&dispatch_id))
        .await
        .unwrap();
    assert!(matches!(
        rx.recv().await,
        Some(ServiceToWorker::InvokeRemoteRead(payload)) if payload.request_id == dispatch_id
    ));
    let routes = manager.reply_routes();
    assert!(!routes.is_bound_to(
        &dispatch_id,
        Some(&key("other")),
        incarnation,
        SignalingType::RemoteToolOutputUpdated,
        false
    ));
    assert!(routes.is_bound_to(
        &dispatch_id,
        Some(&only),
        incarnation,
        SignalingType::RemoteToolOutputUpdated,
        false
    ));
}

/// A requester-bound dispatch records the resident worker instance it went
/// to, so only that instance's end can end it.
#[tokio::test]
async fn a_resident_dispatch_is_bound_to_the_worker_instance_it_went_to() {
    let (manager, _messages) = test_manager();
    manager.enable_session_targeting_for_test();
    let only = key("only");
    agent_ready(&manager, &only);
    let (tx, _rx) = mpsc::unbounded_channel();
    let incarnation = manager.install_resident_for_test(only.clone(), tx).await;
    let (connection, mut connection_rx) = mpsc::unbounded_channel();
    let dispatch_id = manager
        .reply_routes()
        .register(
            "central-read",
            &connection,
            SignalingType::RemoteToolOutputUpdated,
            "lost".into(),
        )
        .unwrap();

    manager
        .send_to_central_worker(read(&dispatch_id))
        .await
        .unwrap();

    let routes = manager.reply_routes();
    routes.end_worker(None, incarnation);
    routes.end_worker(Some(&key("other")), incarnation);
    assert!(connection_rx.try_recv().is_err());
    routes.end_worker(Some(&only), incarnation);
    assert_eq!(connection_rx.try_recv().unwrap(), "lost");
    assert!(routes.take(&dispatch_id).is_none());
}

/// A dispatch whose send to the first candidate worker fails is bound only to
/// the worker that actually took it, so the end of the first cannot end it.
#[tokio::test]
async fn a_failed_send_leaves_the_dispatch_unbound() {
    let (manager, _messages) = test_manager();
    manager.enable_session_targeting_for_test();
    let only = key("only");
    agent_ready(&manager, &only);
    let (tx, rx) = mpsc::unbounded_channel();
    let incarnation = manager.install_resident_for_test(only.clone(), tx).await;
    drop(rx);
    let (connection, mut connection_rx) = mpsc::unbounded_channel();
    let dispatch_id = manager
        .reply_routes()
        .register(
            "central-read",
            &connection,
            SignalingType::RemoteToolOutputUpdated,
            "lost".into(),
        )
        .unwrap();

    assert!(
        manager
            .send_to_central_worker(read(&dispatch_id))
            .await
            .is_err()
    );
    let routes = manager.reply_routes();
    assert!(!routes.is_bound_to(
        &dispatch_id,
        Some(&only),
        incarnation,
        SignalingType::RemoteToolOutputUpdated,
        false
    ));
    routes.end_worker(Some(&only), incarnation);
    assert!(connection_rx.try_recv().is_err());
    assert!(routes.take(&dispatch_id).is_some());
}

#[tokio::test]
async fn several_ready_sessions_are_refused_rather_than_guessed_between() {
    use desk_agent_protocol::{
        ContextKind,
        computer_use::{ObjectKind, ObjectRef, TerminalOutputInspectParams},
    };
    let (manager, _messages) = test_manager();
    manager.enable_session_targeting_for_test();
    let mut receivers = Vec::new();
    for name in ["first", "second"] {
        agent_ready(&manager, &key(name));
        let (tx, rx) = mpsc::unbounded_channel();
        manager.install_resident_for_test(key(name), tx).await;
        receivers.push(rx);
    }
    let terminal = ContextKind::TerminalOutputInspect(TerminalOutputInspectParams {
        selection_ids: Vec::new(),
        roots: vec![ObjectRef {
            token: "opaque-terminal".into(),
            snapshot_id: "first".into(),
            object_kind: ObjectKind::TerminalOutput,
            expires_at: desk_utils::datetime::rfc3339(
                jiff::Timestamp::now() + jiff::SignedDuration::from_mins(5),
            ),
        }],
        max_bytes: 4096,
    });
    // An opaque snapshot ID matching a desktop is not a routing instruction.
    for request in [read("read-1"), read_context("read-terminal", terminal)] {
        let error = manager.send_to_central_worker(request).await.unwrap_err();
        assert!(error.contains("several desktop sessions"), "{error}");
        assert!(!error.contains("opaque-terminal"));
    }
    for mut rx in receivers {
        assert!(rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn a_stop_request_reaches_only_the_worker_still_running_its_action() {
    let (manager, _messages) = test_manager();
    manager.enable_session_targeting_for_test();
    let only = key("only");
    agent_ready(&manager, &only);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let incarnation = manager.install_resident_for_test(only.clone(), tx).await;
    let (connection, _rx) = mpsc::unbounded_channel();
    let routes = manager.reply_routes();
    assert!(routes.occupy("gen-1", &connection, "lost".into()));
    routes.bind_worker("gen-1", Some(&only), incarnation);
    let stop = routes
        .register(
            "stop-1",
            &connection,
            SignalingType::ComputerActionStateReported,
            "unknown".into(),
        )
        .unwrap();
    manager
        .send_to_central_worker(cancel(&stop, "gen-1"))
        .await
        .unwrap();
    assert!(
        matches!(rx.recv().await, Some(ServiceToWorker::ComputerActionCancel(p)) if p.request_id == stop)
    );
    assert!(routes.is_bound_to(
        &stop,
        Some(&only),
        incarnation,
        SignalingType::ComputerActionStateReported,
        false
    ));

    // A stop request for an action nobody dispatched goes nowhere.
    assert!(
        manager
            .send_to_central_worker(cancel("stop-2", "gen-unknown"))
            .await
            .is_err()
    );
    assert!(rx.try_recv().is_err());

    // The action's worker was replaced: its successor must not get the stop.
    let (successor_tx, mut successor_rx) = mpsc::unbounded_channel();
    manager
        .install_resident_for_test(only.clone(), successor_tx)
        .await;
    assert!(
        manager
            .send_to_central_worker(cancel("stop-3", "gen-1"))
            .await
            .is_err()
    );
    assert!(successor_rx.try_recv().is_err());
}

#[tokio::test]
async fn without_resident_workers_the_single_worker_takes_central_work() {
    let (manager, _messages) = test_manager();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let incarnation = manager.install_active_for_test(tx).await;
    let (connection, _rx) = mpsc::unbounded_channel();
    manager
        .reply_routes()
        .occupy("gen-1", &connection, "lost".into());
    manager
        .reply_routes()
        .bind_worker("gen-1", None, incarnation);
    manager
        .send_to_central_worker(read("read-1"))
        .await
        .unwrap();
    assert!(matches!(
        rx.recv().await,
        Some(ServiceToWorker::InvokeRemoteRead(_))
    ));
    manager
        .send_central_or_connection_worker(None, cancel("stop-1", "gen-1"))
        .await
        .unwrap();
    assert!(matches!(
        rx.recv().await,
        Some(ServiceToWorker::ComputerActionCancel(_))
    ));
}
