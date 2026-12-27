//! Background executions on the device: their own slots, the PEP, the
//! switch-off and the connection-private output read.
use super::exec_confirm::*;
use super::exec_edge::*;
use super::*;
use desk_agent_protocol::exec::ExecRunMode;
use desk_agent_protocol::exec_lifecycle::{ExecOutputTail, ExecState, ExecStateReplyPayload};

fn background_input() -> desk_agent_protocol::ExecInput {
    let mut input = agentic_input("Get-Service -Name Spooler", None, 0);
    input.run_mode = ExecRunMode::Background;
    input
}

/// A dispatch-ready context with a worker, the switches on and a central
/// authorization, allowing one command of each kind.
async fn background_ctx() -> (
    RouterContext,
    TestUpstream,
    tokio::sync::mpsc::UnboundedReceiver<ServiceToWorker>,
) {
    let (mut ctx, rx, ipc_rx) = make_ctx_with_attached_supervisor().await;
    ctx.exec_supported = true;
    {
        let mut settings = ctx.settings.write().await;
        settings.ai_policy.exec_enabled = true;
        settings.ai_policy.max_concurrent_executions = 1;
        settings.ai_policy.max_background_executions = 1;
    }
    ctx.inbound_authz = Some(authz_block(
        vec![Capability::CommandRunConfirmed],
        vec![],
        desk_agent_protocol::RiskLevel::High,
    ));
    (ctx, rx, ipc_rx)
}

async fn dispatch(ctx: &RouterContext, generation: &str, input: &desk_agent_protocol::ExecInput) {
    let plan = agentic_plan_from_input(input, &[], generation);
    handle_edge_exec_request_inbound(ctx, &agentic_exec_model(generation, &plan, input))
        .await
        .unwrap();
}

fn queued_plan(ipc_rx: &mut tokio::sync::mpsc::UnboundedReceiver<ServiceToWorker>) -> ExecPlan {
    match ipc_rx.try_recv().expect("ExecPlan IPC") {
        ServiceToWorker::ExecPlan(payload) => payload.plan,
        other => panic!("expected ExecPlan IPC, got {other:?}"),
    }
}

/// A background command takes a background slot; with that ceiling reached
/// the next one is refused as busy while a foreground command still runs.
#[tokio::test]
async fn background_and_foreground_commands_have_separate_ceilings() {
    let (ctx, mut rx, mut ipc_rx) = background_ctx().await;

    dispatch(&ctx, "bg-1", &background_input()).await;
    assert_eq!(queued_plan(&mut ipc_rx).run_mode, ExecRunMode::Background);
    assert_eq!(ctx.exec_capacity.in_flight(ExecRunMode::Background), 1);
    assert_eq!(ctx.exec_capacity.in_flight(ExecRunMode::Foreground), 0);

    dispatch(&ctx, "bg-2", &background_input()).await;
    match read_edge_result(&mut rx).disposition {
        EdgeExecDisposition::HostAtCapacity { error } => {
            assert!(
                error.message.contains("background tasks"),
                "{}",
                error.message
            )
        }
        other => panic!("expected HostAtCapacity, got {other:?}"),
    }
    assert!(ipc_rx.try_recv().is_err());

    let foreground = agentic_input("Get-Service -Name Spooler", None, 5_000);
    dispatch(&ctx, "fg-1", &foreground).await;
    assert_eq!(queued_plan(&mut ipc_rx).run_mode, ExecRunMode::Foreground);
    dispatch(&ctx, "fg-2", &foreground).await;
    assert!(matches!(
        read_edge_result(&mut rx).disposition,
        EdgeExecDisposition::HostAtCapacity { .. }
    ));
}

/// A background task never runs in a PTY, whatever the central sent.
#[tokio::test]
async fn a_background_pty_plan_is_rejected() {
    let (ctx, mut rx, mut ipc_rx) = background_ctx().await;
    let mut plan = agentic_plan_from_input(&background_input(), &[], "bg-pty");
    plan.io_mode = desk_agent_protocol::exec::ExecIoMode::Pty {
        initial_rows: 24,
        initial_cols: 80,
    };
    let payload = EdgeExecRequestPayload::Agentic {
        plan,
        validation_input: background_input(),
        session_connection_id: None,
        carrier_id: Some("carrier".into()),
        secrets: Default::default(),
    };
    let model = SignalingModel::new(
        "bg-pty",
        SignalingType::ExecuteEdgePlan,
        None,
        None,
        Some(serde_json::to_value(&payload).unwrap()),
        None,
    );
    handle_edge_exec_request_inbound(&ctx, &model)
        .await
        .unwrap();
    assert!(matches!(read_edge_result(&mut rx).disposition,
        EdgeExecDisposition::RejectedBeforeDispatch { error }
        if error.message == "pep_rejected:background_interactive"));
    assert!(ipc_rx.try_recv().is_err());
}

/// With either switch off before the reservation, a background command is
/// refused without taking a slot.
#[tokio::test]
async fn a_switch_off_before_the_reservation_refuses_the_background_command() {
    let (ctx, _rx, _ipc_rx) = background_ctx().await;
    let plan = agentic_plan_from_input(&background_input(), &[], "bg-1");
    ctx.settings.write().await.ai_policy.exec_enabled = false;
    assert!(matches!(
        admit_exec(&ctx, &plan).await,
        ExecAdmission::Refused(_)
    ));
    {
        let mut settings = ctx.settings.write().await;
        settings.ai_policy.exec_enabled = true;
        settings.ai_agent.enabled = false;
    }
    assert!(matches!(
        admit_exec(&ctx, &plan).await,
        ExecAdmission::Refused(_)
    ));
    assert_eq!(ctx.exec_capacity.in_flight(ExecRunMode::Background), 0);
    assert!(ctx.exec_ledger.get("bg-1").await.unwrap().is_none());
}

/// The central turning the AI switch off cancels a queued background command
/// on its worker; the slot keeps counting until the command's result.
#[tokio::test]
async fn a_central_ai_switch_off_cancels_queued_background_commands() {
    let (ctx, _rx, mut ipc_rx) = background_ctx().await;
    // A commit persists, so the settings need a file of their own.
    let dir = tempfile::tempdir().unwrap();
    {
        let mut settings = ctx.settings.write().await;
        let policy = settings.ai_policy.clone();
        *settings = crate::model::settings::Settings::for_test_config(&dir.path().join("config"));
        settings.ai_policy = policy;
    }
    ctx.settings_coordinator
        .bind_exec_capacity(Arc::clone(&ctx.exec_capacity));
    ctx.settings_coordinator
        .bind_worker_manager(ctx.worker_mgr.clone());
    dispatch(&ctx, "bg-1", &background_input()).await;
    queued_plan(&mut ipc_rx);
    let revision = ctx.settings.read().await.ai_agent.revision;

    let update = SignalingModel::new(
        "update-1",
        SignalingType::UpdateAiAgentSettings,
        None,
        None,
        Some(
            serde_json::to_value(crate::model::settings::AiAgentSettingsUpdate {
                expected_revision: revision,
                enabled: false,
            })
            .unwrap(),
        ),
        None,
    );
    handle_ai_agent_settings_update_inbound(&ctx, &update)
        .await
        .unwrap();

    let cancelled = std::iter::from_fn(|| ipc_rx.try_recv().ok())
        .filter_map(|message| match message {
            ServiceToWorker::ExecCancel(payload) => Some(payload.execution_generation),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(cancelled, ["bg-1"]);
    assert_eq!(ctx.exec_capacity.in_flight(ExecRunMode::Background), 1);
}

/// The browser's direct confirmation runs foreground commands only.
#[tokio::test]
async fn a_browser_confirmation_refuses_a_background_command() {
    let (ctx, mut rx) = exec_enabled_ctx(true).await;
    let foreground = confirm_exec_model("req-1", "Get-Service -Name Spooler");
    let mut data = foreground
        .get_data::<desk_agent_protocol::exec::ConfirmExecData>()
        .unwrap();
    let OperationInput::Exec(input) = &mut data.operation.input else {
        unreachable!()
    };
    input.run_mode = ExecRunMode::Background;
    let model = SignalingModel::new(
        "req-1",
        SignalingType::PreviewExecution,
        Some("conn-1".to_string()),
        None,
        Some(serde_json::to_value(&data).unwrap()),
        None,
    );

    handle_confirm_exec_inbound(&ctx, &model).await.unwrap();
    let preview = read_preview(&mut rx);
    assert!(!preview.executable);
    assert_eq!(
        preview.blocked_reason.as_deref(),
        Some("ConfirmExec must run in the foreground")
    );
}

fn read_output_model(generation: &str) -> SignalingModel {
    SignalingModel::new(
        "read-1",
        SignalingType::ControlExecution,
        None,
        None,
        Some(
            serde_json::to_value(desk_agent_protocol::exec_lifecycle::ExecControlPayload {
                execution_generation: generation.into(),
                action: ExecControlAction::ReadOutput { max_bytes: 4096 },
            })
            .unwrap(),
        ),
        None,
    )
}

async fn private_reply(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
) -> ExecStateReplyPayload {
    let text = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("no reply on the asking connection")
        .expect("connection channel open");
    let frame: SignalingModel = serde_json::from_str(&text).unwrap();
    assert_eq!(frame.signaling_type, SignalingType::ExecutionStateReported);
    assert_eq!(frame.request_id, "read-1");
    frame.get_data().unwrap()
}

/// A read of a running background command asks its worker for the tail and
/// returns the answer only on the requesting central connection.
#[tokio::test]
async fn an_output_read_answers_only_the_asking_connection() {
    let (mut ctx, mut other_rx, mut ipc_rx) = background_ctx().await;
    let (connection_tx, mut connection_rx) = tokio::sync::mpsc::unbounded_channel();
    ctx.connection_tx = Some(connection_tx);
    dispatch(&ctx, "bg-1", &background_input()).await;
    queued_plan(&mut ipc_rx);
    ctx.exec_ledger.mark_running("bg-1", None).await.unwrap();

    handle_exec_control_inbound(&ctx, &read_output_model("bg-1"))
        .await
        .unwrap();
    let request = loop {
        match tokio::time::timeout(Duration::from_secs(10), ipc_rx.recv())
            .await
            .expect("the worker was not asked")
            .unwrap()
        {
            ServiceToWorker::ReadExecOutput(request) => break request,
            _ => continue,
        }
    };
    assert_eq!(request.execution_generation, "bg-1");
    assert_eq!(request.max_bytes, 4096);
    let tail = ExecOutputTail {
        stdout: "listening on :5173\n".into(),
        stdout_total_bytes: 19,
        ..Default::default()
    };
    ctx.exec_output_reads
        .complete(desk_ipc_protocol::message::ExecOutputReadPayload {
            request_id: request.request_id,
            execution_generation: "bg-1".into(),
            tail: Some(tail.clone()),
        });

    let reply = private_reply(&mut connection_rx).await;
    assert_eq!(reply.state, ExecState::Running);
    assert_eq!(reply.output_tail, Some(tail));
    assert!(reply.result_json.is_none());
    assert!(
        other_rx.try_recv().is_err(),
        "the output reached the other upstreams"
    );
}

/// Once the execution has left its slot the read answers with the state
/// alone: no worker is asked and the stored result is not attached.
#[tokio::test]
async fn an_output_read_after_the_slot_is_released_carries_state_only() {
    let (mut ctx, mut other_rx, mut ipc_rx) = background_ctx().await;
    let (connection_tx, mut connection_rx) = tokio::sync::mpsc::unbounded_channel();
    ctx.connection_tx = Some(connection_tx);
    ctx.exec_ledger
        .reserve("task-1", "bg-done", "fp", None)
        .await
        .unwrap();
    ctx.exec_ledger
        .mark_terminal(
            "bg-done",
            crate::daemon::exec_ledger::Terminal::Completed("{\"secret\":1}".into()),
        )
        .await
        .unwrap();

    handle_exec_control_inbound(&ctx, &read_output_model("bg-done"))
        .await
        .unwrap();
    let reply = private_reply(&mut connection_rx).await;
    assert_eq!(reply.state, ExecState::Terminal);
    assert!(reply.output_tail.is_none());
    assert!(reply.result_json.is_none());
    assert!(ipc_rx.try_recv().is_err(), "a worker was asked");
    assert!(other_rx.try_recv().is_err());
}

#[tokio::test]
async fn pending_browser_output_reads_follow_reconnect_and_stop_after_removal() {
    use crate::daemon::exec_capacity::ExecBinding;
    use crate::daemon::exec_pty_carrier::ExecPtyCarrierRegistry;
    use crate::daemon::signaling_proxy::{WorkerOutputState, handle_worker_message};
    use crate::daemon::worker_manager::WorkerMessage;
    use desk_ipc_protocol::message::{ExecOutputReadPayload, WorkerToService};

    for removed in [false, true] {
        let (mut ctx, mut local) = make_ctx_with_rx().await;
        let mut manager = TestUpstream::new(&ctx.upstreams, "manager");
        let (socket, mut old_rx) = tokio::sync::mpsc::unbounded_channel();
        let original = ctx
            .upstreams
            .register("remote".into(), false, socket.clone());
        ctx.connection_tx = Some(socket);
        assert!(ctx.upstreams.claim("browser", "remote"));

        let (worker, mut ipc) = tokio::sync::mpsc::unbounded_channel();
        let incarnation = ctx.worker_mgr.install_active_for_test(worker).await;
        let target = ctx
            .worker_mgr
            .exec_worker_target_for_connection(Some("browser"))
            .await
            .unwrap();
        ctx.exec_capacity
            .try_admit("gen", ExecRunMode::Foreground, 1, Duration::from_secs(60))
            .unwrap();
        ctx.exec_capacity
            .bind(
                "gen",
                ExecBinding {
                    target,
                    owner_connection_id: Some("browser".into()),
                    daemon_pty: false,
                },
            )
            .unwrap();
        ctx.exec_ledger
            .reserve("task", "gen", "fp", None)
            .await
            .unwrap();
        ctx.exec_ledger.mark_running("gen", None).await.unwrap();

        let mut read = read_output_model("gen");
        read.from_connection_id = Some("browser".into());
        handle_exec_control_inbound(&ctx, &read).await.unwrap();
        let ServiceToWorker::ReadExecOutput(request) =
            tokio::time::timeout(Duration::from_secs(10), ipc.recv())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("expected a read on the bound worker");
        };
        assert_eq!(request.execution_generation, "gen");
        if removed {
            assert!(ctx.upstreams.end("browser", "remote"));
            assert!(!ctx.upstreams.claim("browser", "manager"));
        }
        drop(original);
        let mut current = TestUpstream::new(&ctx.upstreams, "remote");
        ctx.connection_tx = None;
        let tail = ExecOutputTail {
            stdout: "browser-only-tail".into(),
            stdout_total_bytes: 17,
            ..Default::default()
        };
        handle_worker_message(
            &ctx,
            &ExecPtyCarrierRegistry::new(),
            &mut WorkerOutputState::default(),
            WorkerMessage {
                incarnation,
                worker_key: None,
                message: WorkerToService::ExecOutputRead(ExecOutputReadPayload {
                    request_id: request.request_id,
                    execution_generation: request.execution_generation,
                    tail: Some(tail.clone()),
                }),
            },
        )
        .await;

        // The spawned reader retained the original sender. Its closure proves
        // the task finished sending, including when every recipient must be empty.
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), old_rx.recv())
                .await
                .unwrap(),
            None
        );
        if !removed {
            let response = private_reply(&mut current).await;
            assert_eq!(response.state, ExecState::Running);
            assert_eq!(response.output_tail, Some(tail));
            assert!(response.result_json.is_none());
        }
        for socket in [&mut current, &mut manager, &mut local] {
            assert!(socket.try_recv().is_err());
        }
    }
}
