use super::*;
use crate::daemon::signaling_proxy::{WorkerOutputState, handle_worker_message};
use crate::daemon::worker_manager::{WorkerIncarnation, WorkerMessage};
use desk_ipc_protocol::message::{ComputerActionStartedPayload, WorkerToService};

pub(super) async fn from_socket(
    ctx: &RouterContext,
    model: &SignalingModel,
    stamp: Option<desk_agent_protocol::authz::AuthorizationBlock>,
) {
    let frame = if let Some(authz) = stamp {
        let body = desk_agent_protocol::authz::AuthorizedControlPayload {
            inner: model.get_raw_data(),
            authz,
        };
        SignalingModel::new(
            &model.request_id,
            model.signaling_type,
            None,
            None,
            Some(serde_json::to_value(body).unwrap()),
            None,
        )
    } else {
        model.clone()
    };
    crate::daemon::signaling_proxy::inbound::handle_inbound_signaling_text(
        serde_json::to_string(&frame).unwrap(),
        ctx,
    )
    .await;
}

pub(super) async fn send_action(
    ctx: &mut RouterContext,
) -> (
    SealedComputerActionPlan,
    WorkerIncarnation,
    tokio::sync::mpsc::UnboundedReceiver<ServiceToWorker>,
) {
    send_action_plan(ctx, plan()).await
}

pub(super) async fn send_action_plan(
    ctx: &mut RouterContext,
    mut p: SealedComputerActionPlan,
) -> (
    SealedComputerActionPlan,
    WorkerIncarnation,
    tokio::sync::mpsc::UnboundedReceiver<ServiceToWorker>,
) {
    p.device_id = ctx
        .settings
        .write()
        .await
        .system
        .get_or_generate_client_id();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let incarnation = ctx.worker_mgr.install_active_for_test(tx).await;
    from_socket(ctx, &dispatch(&p), Some(dispatch_stamp(&p))).await;
    (p, incarnation, rx)
}

pub(super) async fn retire_closed_worker(ctx: &RouterContext) {
    let policy = ctx
        .settings
        .read()
        .await
        .computer_use
        .local_policy(Default::default());
    assert!(
        ctx.worker_mgr
            .publish_local_policy(policy, std::time::Duration::from_millis(100))
            .await
            .is_err()
    );
}

async fn report(ctx: &RouterContext, incarnation: WorkerIncarnation, message: WorkerToService) {
    report_from(ctx, None, incarnation, message).await;
}

async fn report_from(
    ctx: &RouterContext,
    worker: Option<&desk_ipc_protocol::message::WorkerKey>,
    incarnation: WorkerIncarnation,
    message: WorkerToService,
) {
    handle_worker_message(
        ctx,
        &Default::default(),
        &mut WorkerOutputState::default(),
        WorkerMessage {
            worker_key: worker.cloned(),
            incarnation,
            message,
        },
    )
    .await;
}

#[tokio::test]
async fn lock_after_cold_start_answers_only_the_dispatch_and_releases_its_generation() {
    let (mut ctx, mut original) = make_ctx_with_rx().await;
    let mut other = TestUpstream::new(&ctx.upstreams, "other-center");
    let (p, inc, mut worker) = send_action(&mut ctx).await;
    let ServiceToWorker::ComputerActionPlan(payload) = worker.try_recv().unwrap() else {
        panic!("missing dispatch")
    };
    let reply = crate::worker::session::lock_parked_plan(payload).await;
    report(&ctx, inc, reply.clone()).await;
    report(&ctx, inc, reply).await;
    let answer = read_response(&mut original);
    assert_eq!(answer.request_id, p.execution_generation);
    assert_eq!(
        answer.signaling_type,
        SignalingType::ComputerActionCompleted
    );
    let completed: ComputerActionCompleted = answer.get_data().unwrap();
    assert_eq!(
        completed.result,
        ComputerActionResultClass::DefinitelyNotStarted
    );
    assert!(
        ctx.worker_mgr
            .reply_routes()
            .action_worker(&p.execution_generation)
            .is_none()
    );
    assert!(original.try_recv().is_err());
    assert!(other.try_recv().is_err());
}

#[tokio::test]
async fn a_disconnected_dispatch_occupies_its_generation_until_the_worker_finishes() {
    let (mut ctx, mut original) = make_ctx_with_rx().await;
    let (p, inc, mut worker) = send_action(&mut ctx).await;
    assert!(matches!(
        worker.try_recv().unwrap(),
        ServiceToWorker::ComputerActionPlan(_)
    ));
    let started = WorkerToService::ComputerActionStarted(ComputerActionStartedPayload {
        request_id: p.execution_generation.clone(),
        connection_id: None,
        started: ComputerActionStarted {
            work_id: p.work_id.clone(),
            action_request_id: p.action_request_id.clone(),
            execution_generation: p.execution_generation.clone(),
            disposition: ComputerActionStartDisposition::MayHaveStarted,
            executor_accepted: true,
            reason: None,
        },
    });
    let mut other = TestUpstream::new(&ctx.upstreams, "other-center");
    report(&ctx, inc, started).await;
    let frame = read_response(&mut original);
    assert_eq!(frame.signaling_type, SignalingType::ComputerActionStarted);
    assert_eq!(frame.request_id, p.execution_generation);
    assert!(other.try_recv().is_err());
    drop(original);
    ctx.connection_tx = Some(other.sender.clone());
    from_socket(&ctx, &dispatch(&p), Some(dispatch_stamp(&p))).await;
    let error = read_response(&mut other);
    assert_eq!(error.signaling_type, SignalingType::ComputerActionCompleted);
    assert_eq!(
        error.response_state.unwrap().error_code,
        DeskErrorCode::INVALID_STATE.code()
    );
    assert!(worker.try_recv().is_err());
    assert!(
        ctx.worker_mgr
            .reply_routes()
            .action_worker(&p.execution_generation)
            .is_some()
    );
    drop(worker);
    retire_closed_worker(&ctx).await;
    assert!(
        ctx.worker_mgr
            .reply_routes()
            .action_worker(&p.execution_generation)
            .is_none()
    );
    assert!(other.try_recv().is_err());
}

#[tokio::test]
async fn locked_cancel_and_terminal_list_settle_their_own_socket_and_keep_the_action_running() {
    let (mut ctx, mut action_link) = make_ctx_with_rx().await;
    use desk_ipc_protocol::message::{DesktopTarget, WorkerKey};
    let mut p = plan();
    p.device_id = ctx
        .settings
        .write()
        .await
        .system
        .get_or_generate_client_id();
    ctx.worker_mgr.enable_session_targeting_for_test();
    let mut selected = super::super::routing::agent_candidate("original-worker", 1);
    selected.terminal_ready = true;
    let key = WorkerKey {
        session: selected.session.clone(),
        desktop: DesktopTarget::LinuxSession,
    };
    ctx.worker_mgr.session_targets().upsert(selected);
    let (tx, mut worker) = tokio::sync::mpsc::unbounded_channel();
    let inc = ctx
        .worker_mgr
        .install_resident_for_test(key.clone(), tx)
        .await;
    from_socket(&ctx, &dispatch(&p), Some(dispatch_stamp(&p))).await;
    let second = super::super::routing::agent_candidate("another-ready-worker", 2);
    let second_key = WorkerKey {
        session: second.session.clone(),
        desktop: DesktopTarget::LinuxSession,
    };
    ctx.worker_mgr.session_targets().upsert(second);
    let (tx, mut other_worker) = tokio::sync::mpsc::unbounded_channel();
    ctx.worker_mgr
        .install_resident_for_test(second_key, tx)
        .await;
    assert!(matches!(
        worker.try_recv().unwrap(),
        ServiceToWorker::ComputerActionPlan(_)
    ));
    let started = WorkerToService::ComputerActionStarted(ComputerActionStartedPayload {
        request_id: p.execution_generation.clone(),
        connection_id: None,
        started: ComputerActionStarted {
            work_id: p.work_id.clone(),
            action_request_id: p.action_request_id.clone(),
            execution_generation: p.execution_generation.clone(),
            disposition: ComputerActionStartDisposition::MayHaveStarted,
            executor_accepted: true,
            reason: None,
        },
    });
    report_from(&ctx, Some(&key), inc, started).await;
    assert_eq!(
        read_response(&mut action_link).signaling_type,
        SignalingType::ComputerActionStarted
    );
    let mut other = TestUpstream::new(&ctx.upstreams, "test-center");
    let mut manager = TestUpstream::new(&ctx.upstreams, "manager");
    // The terminal backlog exceeds the old resident-route capacity, and the
    // action outlives its former dispatch deadline before its original stop.
    ctx.connection_tx = Some(manager.sender.clone());
    tokio::time::pause();
    for index in 0..1025 {
        let list = SignalingModel::new(
            &format!("backlog-{index}"),
            SignalingType::ListTerminalCommands,
            None,
            None,
            None,
            None,
        );
        from_socket(&ctx, &list, None).await;
    }
    tokio::time::advance(std::time::Duration::from_secs(601)).await;
    for index in 0..1025 {
        let ServiceToWorker::ListTerminalCommands(list) = worker.try_recv().unwrap() else {
            panic!("terminal list was not queued")
        };
        let reply = WorkerToService::TerminalCommandsListed(
            desk_ipc_protocol::message::TerminalCommandsListedPayload {
                request_id: list.request_id,
                connection_id: None,
                terminals: desk_signal_facade::model::terminal::TerminalList {
                    commands: vec![vec!["terminal-marker".into()]],
                    current: 0,
                },
            },
        );
        report_from(&ctx, Some(&key), inc, reply).await;
        let answer = read_response(&mut manager);
        assert_eq!(answer.request_id, format!("backlog-{index}"));
        assert_eq!(
            answer
                .get_data::<desk_signal_facade::model::terminal::TerminalList>()
                .unwrap()
                .commands[0][0],
            "terminal-marker"
        );
    }
    tokio::time::resume();
    let cancel = ComputerActionCancel {
        work_id: p.work_id.clone(),
        action_request_id: p.action_request_id.clone(),
        execution_generation: p.execution_generation.clone(),
        reason: "stopped by owner".into(),
    };
    let stop = SignalingModel::new(
        "cancel",
        SignalingType::CancelComputerAction,
        None,
        None,
        Some(serde_json::to_value(cancel).unwrap()),
        None,
    );
    ctx.connection_tx = Some(other.sender.clone());
    let mut stamp = dispatch_stamp(&p);
    stamp.request_id = stop.request_id.clone();
    from_socket(&ctx, &stop, Some(stamp)).await;
    let cmd = worker.try_recv().unwrap();
    let ServiceToWorker::ComputerActionCancel(cancel) = &cmd else {
        panic!("cancel was not dispatched")
    };
    assert_ne!(cancel.request_id, stop.request_id);
    let answer = crate::worker::session::locked_worker_reply(&cmd);
    report_from(&ctx, Some(&key), inc, answer.clone()).await;
    report_from(&ctx, Some(&key), inc, answer).await;
    assert!(other_worker.try_recv().is_err());
    let state = read_response(&mut other);
    assert_eq!(state.request_id, stop.request_id);
    assert_eq!(
        state.signaling_type,
        SignalingType::ComputerActionStateReported
    );
    assert_eq!(
        state.get_data::<ComputerActionStateReport>().unwrap().phase,
        ComputerActionPhase::OutcomeUnknown
    );

    let list = SignalingModel::new(
        "list",
        SignalingType::ListTerminalCommands,
        None,
        None,
        None,
        None,
    );
    ctx.connection_tx = Some(manager.sender.clone());
    from_socket(&ctx, &list, None).await;
    let cmd = worker.try_recv().unwrap();
    let ServiceToWorker::ListTerminalCommands(listed) = &cmd else {
        panic!("terminal list was not dispatched")
    };
    assert_ne!(listed.request_id, list.request_id);
    let answer = crate::worker::session::locked_worker_reply(&cmd);
    report_from(&ctx, Some(&key), inc, answer.clone()).await;
    report_from(&ctx, Some(&key), inc, answer).await;
    let reply = read_response(&mut manager);
    assert_eq!(reply.signaling_type, SignalingType::TerminalCommandsListed);
    assert_eq!(reply.request_id, list.request_id);
    assert_eq!(
        reply.response_state.unwrap().error_code,
        DeskErrorCode::REMOTE_ACCESS_LOCKED.code()
    );
    assert!(
        manager.try_recv().is_err() && other.try_recv().is_err() && action_link.try_recv().is_err()
    );

    let output = ComputerActionOutput::FileArtifact(CreatedFileArtifactOutput {
        file: p.actions[0].target.clone(),
        file_name: "private-output-marker.xlsx".into(),
        media_type: office_batch::XLSX_MEDIA_TYPE.into(),
        size_bytes: 12,
        digest_sha256: "a".repeat(64),
        content: desk_agent_protocol::data_lineage::ContentRef::Artifact {
            artifact_id: p.actions[0].target.clone().token,
            sha256: "a".repeat(64),
            size_bytes: 12,
            media_type: office_batch::XLSX_MEDIA_TYPE.into(),
        },
    });
    let completed = ComputerActionCompleted {
        work_id: p.work_id,
        action_request_id: p.action_request_id,
        execution_generation: p.execution_generation.clone(),
        result: ComputerActionResultClass::Verified,
        facts: vec![],
        message: None,
        output: Some(output.clone()),
    };
    let answer = WorkerToService::ComputerActionCompleted(
        desk_ipc_protocol::message::ComputerActionCompletedPayload {
            request_id: p.execution_generation.clone(),
            connection_id: None,
            completed,
        },
    );
    report_from(&ctx, Some(&key), inc, answer.clone()).await;
    report_from(&ctx, Some(&key), inc, answer).await;
    let reply = read_response(&mut action_link);
    assert_eq!(reply.request_id, p.execution_generation);
    assert_eq!(
        reply.get_data::<ComputerActionCompleted>().unwrap().output,
        Some(output)
    );
    assert!(
        manager.try_recv().is_err() && other.try_recv().is_err() && action_link.try_recv().is_err()
    );
    assert!(
        ctx.worker_mgr
            .reply_routes()
            .action_worker(&p.execution_generation)
            .is_none()
    );
}

#[tokio::test]
async fn action_and_command_with_the_same_generation_finish_on_their_own_sockets() {
    use super::super::exec_confirm::{authz_block, exec_enabled_ctx};
    use super::super::exec_edge::{edge_exec_model, operator_plan, operator_template};
    use desk_agent_protocol::edge_exec::{EdgeExecDisposition, EdgeExecResultPayload};
    use desk_agent_protocol::exec::ExecResultPayload;
    use desk_ipc_protocol::message::ExecResultIpcPayload;

    let (mut ctx, mut action_socket) = exec_enabled_ctx(true).await;
    let mut command_socket = TestUpstream::new(&ctx.upstreams, "command-center");
    let (action, incarnation, mut worker) = send_action(&mut ctx).await;
    let ServiceToWorker::ComputerActionPlan(action_ipc) = worker.try_recv().unwrap() else {
        panic!("expected action dispatch");
    };
    let generation = action.execution_generation.as_str();
    let template = operator_template();
    let command = operator_plan(&template, generation);
    ctx.command_templates.replace(
        vec![template],
        desk_agent_protocol::command_template::COMMAND_TEMPLATE_SYNC_EPOCH,
        Some(1),
    );
    let mut stamp = authz_block(
        vec![Capability::CommandRunConfirmed],
        vec![],
        desk_agent_protocol::RiskLevel::High,
    );
    stamp.request_id = generation.to_owned();
    stamp.audience = action.device_id.clone();
    ctx.connection_tx = Some(command_socket.sender.clone());
    ctx.file_recovery_authority = Some("command-center".into());
    from_socket(&ctx, &edge_exec_model(generation, &command), Some(stamp)).await;
    let ServiceToWorker::ExecPlan(exec_ipc) = worker.try_recv().unwrap() else {
        panic!("expected command dispatch");
    };
    assert_eq!(exec_ipc.request_id, generation);
    assert!(ctx.exec_capacity.binding(generation).is_some());

    let action_reply = crate::worker::session::lock_parked_plan(action_ipc).await;
    report(&ctx, incarnation, action_reply).await;
    let response = read_response(&mut action_socket);
    assert_eq!(
        response.signaling_type,
        SignalingType::ComputerActionCompleted
    );
    assert_eq!(response.request_id, generation);
    assert!(command_socket.try_recv().is_err());
    assert!(ctx.exec_capacity.binding(generation).is_some());

    let outcome = AgentOutcome::Err(agent_error(
        AgentErrorKind::Internal,
        "command output",
        false,
        true,
    ));
    let result = WorkerToService::ExecutionCompleted(ExecResultIpcPayload {
        request_id: exec_ipc.request_id,
        connection_id: None,
        result: ExecResultPayload {
            exec_request_id: command.exec_request_id,
            outcome: outcome.clone(),
        },
        audit_source_request_id: None,
    });
    report(&ctx, incarnation, result.clone()).await;
    report(&ctx, incarnation, result).await;
    let response = read_response(&mut command_socket);
    assert_eq!(
        response.signaling_type,
        SignalingType::EdgeExecutionCompleted
    );
    assert_eq!(response.request_id, generation);
    assert_eq!(
        response
            .get_data::<EdgeExecResultPayload>()
            .unwrap()
            .disposition,
        EdgeExecDisposition::Executed { outcome }
    );
    assert!(command_socket.try_recv().is_err() && action_socket.try_recv().is_err());
    assert!(ctx.exec_capacity.binding(generation).is_none());
    assert_eq!(
        ctx.exec_ledger
            .get(generation)
            .await
            .unwrap()
            .unwrap()
            .state,
        crate::daemon::exec_ledger::State::Terminal.as_str()
    );
}
