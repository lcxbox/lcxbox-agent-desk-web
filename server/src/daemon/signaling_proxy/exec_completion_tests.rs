use super::*;
use crate::daemon::exec_capacity::ExecBinding;
use crate::daemon::exec_ledger::State;
use crate::daemon::worker_manager::{ExecWorkerTarget, RetiredWorkerReceiver, WorkerIncarnation};
use desk_agent_protocol::edge_exec::EdgeExecResultPayload;
use desk_agent_protocol::exec::{ExecRequestId, ExecResultPayload};
use desk_ipc_protocol::message::{DesktopTarget, ServiceToWorker, SessionKey, WorkerKey};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

const SLOT_TIMEOUT: Duration = Duration::from_secs(60);

fn pending_route(ctx: &RouterContext, generation: &str, binding: &ExecBinding) {
    let worker = (!binding.daemon_pty).then(|| RetiredWorker {
        worker_key: binding.target.worker_key.clone(),
        incarnation: binding.target.source_incarnation,
    });
    ctx.edge_exec_pending.lock().unwrap().insert(
        generation.into(),
        super::super::EdgeExecRoute {
            connection: ctx.connection_tx.clone().unwrap(),
            worker,
        },
    );
}

fn worker_key(session: &str) -> WorkerKey {
    WorkerKey {
        session: SessionKey {
            platform_session_id: session.into(),
            session_generation: 1,
        },
        desktop: DesktopTarget::LinuxSession,
    }
}

fn central_binding(key: Option<&WorkerKey>, incarnation: WorkerIncarnation) -> ExecBinding {
    ExecBinding {
        target: ExecWorkerTarget {
            worker_key: key.cloned(),
            source_incarnation: incarnation,
            session_target_id: key.map_or("legacy".into(), |key| {
                key.session.platform_session_id.clone()
            }),
            registration_generation: 1,
            wire_worker_incarnation: incarnation.get(),
        },
        owner_connection_id: None,
        daemon_pty: false,
    }
}

/// Admit, bind and start one execution the way a dispatch does, registering
/// the central correlation when `central` is set.
async fn running_execution(
    ctx: &RouterContext,
    generation: &str,
    binding: ExecBinding,
    central: bool,
) {
    assert!(
        ctx.exec_capacity
            .try_admit(
                generation,
                desk_agent_protocol::exec::ExecRunMode::Foreground,
                16,
                SLOT_TIMEOUT
            )
            .unwrap()
    );
    ctx.exec_capacity.bind(generation, binding.clone()).unwrap();
    ctx.exec_ledger
        .reserve(&format!("task-{generation}"), generation, "fp", None)
        .await
        .unwrap();
    assert!(
        ctx.exec_ledger
            .mark_running(generation, None)
            .await
            .unwrap()
    );
    if central {
        pending_route(ctx, generation, &binding);
    }
}

async fn ledger_state(ctx: &RouterContext, generation: &str) -> String {
    ctx.exec_ledger
        .get(generation)
        .await
        .unwrap()
        .expect("ledger row")
        .state
}

async fn next_retired(rx: &mut RetiredWorkerReceiver) -> RetiredWorker {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("the removal path must announce the departed worker")
        .expect("the manager keeps the sender")
}

fn frames(rx: &mut mpsc::UnboundedReceiver<String>) -> Vec<SignalingModel> {
    std::iter::from_fn(|| rx.try_recv().ok())
        .map(|text| serde_json::from_str(&text).unwrap())
        .collect()
}

fn edge_result(frame: &SignalingModel) -> EdgeExecResultPayload {
    assert_eq!(frame.signaling_type, SignalingType::EdgeExecutionCompleted);
    frame.get_data::<EdgeExecResultPayload>().unwrap()
}

async fn query_from_connection(
    ctx: &RouterContext,
    generation: &str,
    rx: &mut mpsc::UnboundedReceiver<String>,
) -> desk_agent_protocol::exec_lifecycle::ExecStateReplyPayload {
    use desk_agent_protocol::exec_lifecycle::{ExecControlAction, ExecControlPayload};
    ctx.host_control_hub
        .remote_access_gate()
        .initialize_from_store(crate::daemon::remote_access::RemoteAccessState::unlocked(1));
    let frame = SignalingModel::new(
        "query",
        SignalingType::ControlExecution,
        None,
        None,
        Some(
            serde_json::to_value(ExecControlPayload {
                execution_generation: generation.into(),
                action: ExecControlAction::QueryState,
            })
            .unwrap(),
        ),
        None,
    );
    signaling_router::route(&frame, ctx).await.unwrap();
    let response = frames(rx);
    assert_eq!(response.len(), 1);
    assert_eq!(response[0].request_id, "query");
    assert_eq!(
        response[0].signaling_type,
        SignalingType::ExecutionStateReported
    );
    response[0].get_data().unwrap()
}

fn worker_result(generation: &str, connection_id: Option<&str>) -> ExecResultIpcPayload {
    ExecResultIpcPayload {
        request_id: generation.into(),
        connection_id: connection_id.map(str::to_string),
        result: ExecResultPayload {
            exec_request_id: ExecRequestId(format!("task-{generation}")),
            outcome: AgentOutcome::Ok(desk_agent_protocol::OperationOutput::Exec(
                desk_agent_protocol::ExecOutput {
                    started: true,
                    exit_code: Some(0),
                    termination_signal: None,
                    failure: None,
                    diagnostics: Vec::new(),
                    streams: desk_agent_protocol::ExecOutputStreams::Split {
                        stdout: String::new(),
                        stderr: String::new(),
                        stdout_truncated: false,
                        stderr_truncated: false,
                        stdout_total_bytes: 0,
                        stderr_total_bytes: 0,
                    },
                    duration_ms: 1,
                    redactions: Vec::new(),
                    file_changes: None,
                },
            )),
        },
        audit_source_request_id: Some(generation.into()),
    }
}

#[tokio::test]
async fn anonymous_worker_output_belongs_to_its_command_and_origin() {
    use super::super::{WorkerOutputState, handle_worker_message};
    use crate::daemon::worker_manager::WorkerMessage;
    use desk_ipc_protocol::message::{
        ExecHeartbeatPayload, ExecSpawnReport, ExecSpawnReportPayload, WorkerToService,
    };

    let (ctx, mut outbound) = super::super::tests::make_router_ctx().await;
    assert!(ctx.upstreams.claim("browser", "test-center"));
    let (tx, _ipc) = mpsc::unbounded_channel();
    let old = ctx.worker_mgr.install_active_for_test(tx.clone()).await;
    running_execution(&ctx, "old", central_binding(None, old), true).await;
    let current = ctx.worker_mgr.install_active_for_test(tx).await;
    let binding = central_binding(None, current);
    let mut root = binding.clone();
    root.daemon_pty = true;
    running_execution(&ctx, "root", root, true).await;
    running_execution(&ctx, "central", binding, true).await;
    let carriers = ExecPtyCarrierRegistry::new();
    let mut state = WorkerOutputState::default();
    for (generation, browser) in [("old", None), ("root", None), ("central", Some("browser"))] {
        for message in [
            WorkerToService::ExecSpawnReport(ExecSpawnReportPayload {
                request_id: generation.into(),
                connection_id: browser.map(str::to_owned),
                report: ExecSpawnReport::Failed {
                    reason: "wrong origin".into(),
                },
            }),
            WorkerToService::ExecHeartbeat(ExecHeartbeatPayload {
                request_id: generation.into(),
                connection_id: browser.map(str::to_owned),
                running_ms: 1,
            }),
            WorkerToService::ExecutionCompleted(worker_result(generation, browser)),
        ] {
            handle_worker_message(
                &ctx,
                &carriers,
                &mut state,
                WorkerMessage {
                    incarnation: current,
                    worker_key: None,
                    message,
                },
            )
            .await;
        }
        assert!(frames(&mut outbound).is_empty(), "{generation}");
        assert!(
            ctx.edge_exec_pending
                .lock()
                .unwrap()
                .contains_key(generation)
        );
        assert_eq!(
            ledger_state(&ctx, generation).await,
            State::Running.as_str()
        );
        assert!(ctx.exec_capacity.binding(generation).is_some());
    }
    handle_worker_message(
        &ctx,
        &carriers,
        &mut state,
        WorkerMessage {
            incarnation: current,
            worker_key: None,
            message: WorkerToService::ExecutionCompleted(worker_result("central", None)),
        },
    )
    .await;
    let answers = frames(&mut outbound);
    assert_eq!(answers.len(), 1);
    assert_eq!(edge_result(&answers[0]).request_id, "central");
    assert_eq!(
        ledger_state(&ctx, "central").await,
        State::Terminal.as_str()
    );
}

/// A resident worker that fails is removed through the real recovery path,
/// and only the central executions of that worker instance settle: once, as
/// an unknown outcome, with their slots kept until their deadlines.
#[tokio::test]
async fn a_failed_resident_worker_settles_only_its_own_central_executions() {
    let (ctx, mut outbound) = super::super::tests::make_router_ctx().await;
    let mut retired_rx = ctx.worker_mgr.take_retired_worker_receiver().unwrap();
    let carriers = ExecPtyCarrierRegistry::new();
    let failed = worker_key("session-1");
    let healthy = worker_key("session-2");
    let (tx, _worker_rx) = tokio::sync::mpsc::unbounded_channel();
    let failed_incarnation = ctx
        .worker_mgr
        .install_resident_for_test(failed.clone(), tx.clone())
        .await;
    let healthy_incarnation = ctx
        .worker_mgr
        .install_resident_for_test(healthy.clone(), tx)
        .await;
    let earlier_incarnation = WorkerIncarnation::for_test(failed_incarnation.get() + 100);

    let lost = central_binding(Some(&failed), failed_incarnation);
    let mut root_pty = lost.clone();
    root_pty.daemon_pty = true;
    let mut browser = lost.clone();
    browser.owner_connection_id = Some("browser".into());
    running_execution(&ctx, "lost", lost, true).await;
    running_execution(&ctx, "root-pty", root_pty, true).await;
    running_execution(&ctx, "browser", browser, false).await;
    running_execution(
        &ctx,
        "other-worker",
        central_binding(Some(&healthy), healthy_incarnation),
        true,
    )
    .await;
    running_execution(
        &ctx,
        "other-incarnation",
        central_binding(Some(&failed), earlier_incarnation),
        true,
    )
    .await;
    running_execution(
        &ctx,
        "legacy",
        central_binding(None, failed_incarnation),
        true,
    )
    .await;

    ctx.worker_mgr.handle_worker_transport_failure(
        Some(failed.clone()),
        failed_incarnation,
        0,
        None,
    );
    let retired = next_retired(&mut retired_rx).await;
    assert_eq!(
        retired,
        RetiredWorker {
            worker_key: Some(failed.clone()),
            incarnation: failed_incarnation,
        }
    );
    settle_retired_worker(&ctx, &carriers, retired.clone()).await;

    let sent = frames(&mut outbound);
    assert_eq!(sent.len(), 1, "exactly one answer leaves the device");
    assert_eq!(
        edge_result(&sent[0]),
        EdgeExecResultPayload {
            request_id: "lost".into(),
            disposition: EdgeExecDisposition::outcome_lost_with_worker(),
        }
    );
    assert_eq!(
        ledger_state(&ctx, "lost").await,
        State::Indeterminate.as_str()
    );
    for untouched in [
        "root-pty",
        "browser",
        "other-worker",
        "other-incarnation",
        "legacy",
    ] {
        assert_eq!(
            ledger_state(&ctx, untouched).await,
            State::Running.as_str(),
            "{untouched}"
        );
        assert!(
            ctx.exec_capacity.binding(untouched).is_some(),
            "{untouched}"
        );
    }
    {
        let pending = ctx.edge_exec_pending.lock().unwrap();
        assert!(!pending.contains_key("lost"));
        for central in ["root-pty", "other-worker", "other-incarnation", "legacy"] {
            assert!(pending.contains_key(central), "{central}");
        }
    }
    assert_eq!(ctx.exec_capacity.binding("lost"), None);
    assert_eq!(
        ctx.exec_capacity
            .in_flight(desk_agent_protocol::exec::ExecRunMode::Foreground),
        6,
        "the lost command keeps its slot until its deadline"
    );

    // A repeated notice answers nothing a second time.
    settle_retired_worker(&ctx, &carriers, retired).await;
    assert!(frames(&mut outbound).is_empty());
}

/// The anonymous worker of the legacy and in-process topologies is
/// identified by its incarnation alone.
#[tokio::test]
async fn a_retired_anonymous_worker_settles_its_central_executions() {
    let (ctx, mut outbound) = super::super::tests::make_router_ctx().await;
    let carriers = ExecPtyCarrierRegistry::new();
    let (tx, _worker_rx) = tokio::sync::mpsc::unbounded_channel();
    let incarnation = ctx.worker_mgr.install_active_for_test(tx).await;
    running_execution(&ctx, "lost", central_binding(None, incarnation), true).await;

    settle_retired_worker(
        &ctx,
        &carriers,
        RetiredWorker {
            worker_key: None,
            incarnation,
        },
    )
    .await;

    let sent = frames(&mut outbound);
    assert_eq!(sent.len(), 1);
    assert_eq!(
        edge_result(&sent[0]).disposition,
        EdgeExecDisposition::outcome_lost_with_worker()
    );
    assert_eq!(
        ledger_state(&ctx, "lost").await,
        State::Indeterminate.as_str()
    );
}

/// The worker's real result answers the central and leaves nothing for the
/// departed-worker settlement to answer.
#[tokio::test]
async fn a_real_result_first_leaves_nothing_to_settle() {
    let (ctx, mut outbound) = super::super::tests::make_router_ctx().await;
    let carriers = ExecPtyCarrierRegistry::new();
    let key = worker_key("session-1");
    let incarnation = WorkerIncarnation::for_test(3);
    running_execution(&ctx, "gen", central_binding(Some(&key), incarnation), true).await;

    relay_execution_completed(&ctx, worker_result("gen", None)).await;
    settle_retired_worker(
        &ctx,
        &carriers,
        RetiredWorker {
            worker_key: Some(key),
            incarnation,
        },
    )
    .await;

    let sent = frames(&mut outbound);
    assert_eq!(sent.len(), 1);
    assert!(matches!(
        edge_result(&sent[0]).disposition,
        EdgeExecDisposition::Executed {
            outcome: AgentOutcome::Ok(desk_agent_protocol::OperationOutput::Exec(ref output))
        } if output.exit_code == Some(0)
    ));
    assert_eq!(ledger_state(&ctx, "gen").await, State::Terminal.as_str());
    assert_eq!(
        ctx.exec_capacity
            .in_flight(desk_agent_protocol::exec::ExecRunMode::Foreground),
        0
    );
}

/// Once the departed-worker settlement has answered, a late connection-less
/// result is dropped: no second answer, and the recorded outcome stands.
#[tokio::test]
async fn a_settled_execution_drops_a_late_central_result() {
    let (ctx, mut outbound) = super::super::tests::make_router_ctx().await;
    let carriers = ExecPtyCarrierRegistry::new();
    let key = worker_key("session-1");
    let incarnation = WorkerIncarnation::for_test(3);
    running_execution(&ctx, "gen", central_binding(Some(&key), incarnation), true).await;

    settle_retired_worker(
        &ctx,
        &carriers,
        RetiredWorker {
            worker_key: Some(key),
            incarnation,
        },
    )
    .await;
    relay_execution_completed(&ctx, worker_result("gen", None)).await;

    let sent = frames(&mut outbound);
    assert_eq!(sent.len(), 1);
    assert_eq!(
        edge_result(&sent[0]).disposition,
        EdgeExecDisposition::outcome_lost_with_worker()
    );
    assert_eq!(
        ledger_state(&ctx, "gen").await,
        State::Indeterminate.as_str()
    );
    assert_eq!(
        ctx.exec_capacity
            .in_flight(desk_agent_protocol::exec::ExecRunMode::Foreground),
        1,
        "the slot is kept"
    );
}

/// A browser-owned result has no central correlation and still reaches its
/// connection as `ExecutionCompleted`.
#[tokio::test]
async fn a_browser_result_still_reaches_its_connection() {
    let (ctx, mut outbound) = super::super::tests::make_router_ctx().await;
    assert!(ctx.upstreams.claim("browser", "test-center"));
    let mut binding = central_binding(None, WorkerIncarnation::for_test(3));
    binding.owner_connection_id = Some("browser".into());
    running_execution(&ctx, "gen", binding, false).await;

    relay_execution_completed(&ctx, worker_result("gen", Some("browser"))).await;

    let sent = frames(&mut outbound);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].signaling_type, SignalingType::ExecutionCompleted);
    assert_eq!(sent[0].to_connection_id.as_deref(), Some("browser"));
    assert_eq!(ledger_state(&ctx, "gen").await, State::Terminal.as_str());
    assert_eq!(
        ctx.exec_capacity
            .in_flight(desk_agent_protocol::exec::ExecRunMode::Foreground),
        0
    );
}

const BG: desk_agent_protocol::exec::ExecRunMode =
    desk_agent_protocol::exec::ExecRunMode::Background;

/// Admit, bind and queue a background execution the way a dispatch does.
async fn queued_background(ctx: &RouterContext, generation: &str, binding: ExecBinding) {
    assert!(
        ctx.exec_capacity
            .try_admit(generation, BG, 1, SLOT_TIMEOUT)
            .unwrap()
    );
    ctx.exec_capacity.bind(generation, binding.clone()).unwrap();
    ctx.exec_capacity.enqueue(generation, || Ok(())).unwrap();
    ctx.exec_ledger
        .reserve(&format!("task-{generation}"), generation, "fp", None)
        .await
        .unwrap();
    ctx.exec_ledger
        .mark_running(generation, None)
        .await
        .unwrap();
    pending_route(ctx, generation, &binding);
}

/// Turning the command switch off cancels a queued background command on its
/// worker; reopened at once, its slot still counts; its normal result is
/// still relayed and only then frees the slot.
#[tokio::test]
async fn a_switch_off_cancels_queued_background_commands_and_keeps_their_results() {
    let (ctx, mut outbound) = super::super::tests::make_router_ctx().await;
    // A commit persists, so the settings need a file of their own.
    let dir = tempfile::tempdir().unwrap();
    {
        let mut settings = ctx.settings.write().await;
        *settings = crate::model::settings::Settings::for_test_config(&dir.path().join("config"));
        settings.ai_agent.enabled = true;
        settings.ai_policy.exec_enabled = true;
    }
    ctx.settings_coordinator
        .bind_exec_capacity(Arc::clone(&ctx.exec_capacity));
    ctx.settings_coordinator
        .bind_worker_manager(ctx.worker_mgr.clone());
    let (tx, mut worker_rx) = tokio::sync::mpsc::unbounded_channel();
    let incarnation = ctx.worker_mgr.install_active_for_test(tx).await;
    queued_background(&ctx, "bg", central_binding(None, incarnation)).await;

    ctx.settings_coordinator
        .commit(|settings| {
            settings.ai_policy.exec_enabled = false;
            Ok(())
        })
        .await
        .unwrap();
    let cancelled = std::iter::from_fn(|| worker_rx.try_recv().ok())
        .filter_map(|message| match message {
            ServiceToWorker::ExecCancel(payload) => Some(payload.execution_generation),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(cancelled, ["bg"]);

    ctx.settings_coordinator
        .commit(|settings| {
            settings.ai_policy.exec_enabled = true;
            Ok(())
        })
        .await
        .unwrap();
    assert!(
        ctx.exec_capacity
            .try_admit("next", BG, 1, SLOT_TIMEOUT)
            .is_err(),
        "the stopping command still counts"
    );

    relay_execution_completed(&ctx, worker_result("bg", None)).await;
    let sent = frames(&mut outbound);
    assert_eq!(sent.len(), 1);
    assert!(matches!(
        edge_result(&sent[0]).disposition,
        EdgeExecDisposition::Executed { .. }
    ));
    assert!(
        ctx.exec_capacity
            .try_admit("next", BG, 1, SLOT_TIMEOUT)
            .unwrap()
    );
}

/// A worker that is shut down settles its background executions and gives
/// their slots back at once, so a new worker can take them.
#[tokio::test]
async fn a_retired_worker_releases_its_background_slots() {
    let (ctx, _outbound) = super::super::tests::make_router_ctx().await;
    let carriers = ExecPtyCarrierRegistry::new();
    let (tx, _worker_rx) = tokio::sync::mpsc::unbounded_channel();
    let incarnation = ctx.worker_mgr.install_active_for_test(tx).await;
    queued_background(&ctx, "bg", central_binding(None, incarnation)).await;
    assert!(
        ctx.exec_capacity
            .try_admit("next", BG, 1, SLOT_TIMEOUT)
            .is_err()
    );

    settle_retired_worker(
        &ctx,
        &carriers,
        RetiredWorker {
            worker_key: None,
            incarnation,
        },
    )
    .await;

    assert_eq!(
        ledger_state(&ctx, "bg").await,
        State::Indeterminate.as_str()
    );
    let (tx, _replacement_rx) = tokio::sync::mpsc::unbounded_channel();
    let replacement = ctx.worker_mgr.install_active_for_test(tx).await;
    assert!(
        ctx.exec_capacity
            .try_admit("next", BG, 1, SLOT_TIMEOUT)
            .unwrap()
    );
    ctx.exec_capacity
        .bind("next", central_binding(None, replacement))
        .unwrap();
}

#[tokio::test]
async fn retirement_still_answers_once_after_foreground_capacity_was_reclaimed() {
    let (mut ctx, mut sent) = super::super::tests::make_router_ctx().await;
    let (audit_tx, mut audit_rx) = mpsc::unbounded_channel();
    let _audit = ctx
        .upstreams
        .register("audit-manager".into(), true, audit_tx);
    ctx.audit = Arc::new(crate::worker::agent::audit_sink::RemoteAuditSink::new(
        Arc::clone(&ctx.upstreams),
        Arc::new(crate::daemon::manager_link_gate::ManagerLinkGate::new(true)),
    ));
    let incarnation = WorkerIncarnation::for_test(4);
    running_execution(&ctx, "expired", central_binding(None, incarnation), true).await;
    ctx.exec_capacity.expire_foreground_for_test("expired");
    ctx.exec_capacity
        .try_admit(
            "next",
            desk_agent_protocol::exec::ExecRunMode::Foreground,
            1,
            SLOT_TIMEOUT,
        )
        .unwrap();
    assert!(ctx.exec_capacity.binding("expired").is_none());
    let retired = RetiredWorker {
        worker_key: None,
        incarnation,
    };
    let carriers = ExecPtyCarrierRegistry::new();
    settle_retired_worker(&ctx, &carriers, retired.clone()).await;
    settle_retired_worker(&ctx, &carriers, retired).await;
    assert_eq!(
        ledger_state(&ctx, "expired").await,
        State::Indeterminate.as_str()
    );
    let replies = frames(&mut sent);
    assert_eq!(replies.len(), 1);
    assert_eq!(
        edge_result(&replies[0]).disposition,
        EdgeExecDisposition::outcome_lost_with_worker()
    );
    let audit = frames(&mut audit_rx);
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].signaling_type, SignalingType::ReportAiAuditEvent);
    drop(sent);
    let mut new_link = crate::daemon::upstreams::TestUpstream::new(&ctx.upstreams, "test-center");
    ctx.connection_tx = Some(new_link.sender.clone());
    let reply = query_from_connection(&ctx, "expired", &mut new_link).await;
    assert_eq!(
        reply.state,
        desk_agent_protocol::exec_lifecycle::ExecState::Indeterminate
    );
}

#[tokio::test]
async fn a_reconnected_central_does_not_receive_the_old_commands_result() {
    let (mut ctx, old) = super::super::tests::make_router_ctx().await;
    running_execution(
        &ctx,
        "old",
        central_binding(None, WorkerIncarnation::for_test(4)),
        true,
    )
    .await;
    drop(old);
    let (tx, mut reconnected) = mpsc::unbounded_channel();
    let _new_link = ctx
        .upstreams
        .register("test-center".into(), true, tx.clone());
    ctx.connection_tx = Some(tx);
    relay_execution_completed(&ctx, worker_result("old", None)).await;
    assert_eq!(ledger_state(&ctx, "old").await, State::Terminal.as_str());
    assert!(reconnected.try_recv().is_err());
    let reply = query_from_connection(&ctx, "old", &mut reconnected).await;
    assert_eq!(
        reply.state,
        desk_agent_protocol::exec_lifecycle::ExecState::Terminal
    );
    assert_eq!(
        serde_json::from_str::<AgentOutcome>(reply.result_json.as_deref().unwrap()).unwrap(),
        worker_result("old", None).result.outcome
    );
}

#[tokio::test]
async fn a_policy_failure_settles_the_removed_workers_even_if_a_replacement_is_already_running() {
    let (ctx, mut connection) = super::super::tests::make_router_ctx().await;
    let mut notices = ctx.worker_mgr.take_retired_worker_receiver().unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let old = ctx.worker_mgr.install_active_for_test(tx).await;
    running_execution(&ctx, "original", central_binding(None, old), true).await;
    let policy = ctx
        .settings
        .read()
        .await
        .computer_use
        .local_policy(Default::default());
    let publish = ctx
        .worker_mgr
        .publish_local_policy(policy, Duration::from_secs(5));
    let install_during_publish = async {
        let ServiceToWorker::UpdateComputerUseLocalPolicy(mut policy) = rx.recv().await.unwrap()
        else {
            panic!("expected policy");
        };
        let late_key = worker_key("appeared-during-policy-check");
        let (tx, _rx) = mpsc::unbounded_channel();
        let late = ctx
            .worker_mgr
            .install_resident_for_test(late_key.clone(), tx)
            .await;
        running_execution(&ctx, "late", central_binding(Some(&late_key), late), true).await;
        policy.revision += 1;
        ctx.worker_mgr.note_local_policy_applied(policy);
    };
    let (result, ()) = tokio::join!(publish, install_during_publish);
    assert!(result.is_err());
    let (tx, _rx) = mpsc::unbounded_channel();
    let new = ctx.worker_mgr.install_active_for_test(tx).await;
    running_execution(&ctx, "replacement", central_binding(None, new), true).await;
    let carriers = ExecPtyCarrierRegistry::new();
    for _ in 0..2 {
        settle_retired_worker(&ctx, &carriers, notices.try_recv().unwrap()).await;
    }
    assert!(notices.try_recv().is_err());
    let mut settled: Vec<_> = frames(&mut connection)
        .into_iter()
        .map(|frame| {
            let result = edge_result(&frame);
            assert_eq!(
                result.disposition,
                EdgeExecDisposition::outcome_lost_with_worker()
            );
            result.request_id
        })
        .collect();
    settled.sort();
    assert_eq!(settled, ["late", "original"]);
    for generation in settled {
        assert_eq!(
            ledger_state(&ctx, &generation).await,
            State::Indeterminate.as_str()
        );
    }
    assert_eq!(
        ledger_state(&ctx, "replacement").await,
        State::Running.as_str()
    );
    relay_execution_completed(&ctx, worker_result("replacement", None)).await;
    assert_eq!(
        ledger_state(&ctx, "replacement").await,
        State::Terminal.as_str()
    );
    assert_eq!(frames(&mut connection).len(), 1);
}
