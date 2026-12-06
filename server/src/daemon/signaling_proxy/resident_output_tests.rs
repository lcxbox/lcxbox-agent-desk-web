use super::*;
use crate::daemon::exec_capacity::ExecBinding;
use crate::daemon::reply_routes::ReplyRoutes;
use crate::daemon::worker_manager::ExecWorkerTarget;
use desk_ipc_protocol::message::{
    DesktopTarget, ExclusiveDirection, ExclusiveOutcome, ExclusiveResultPayload,
    ExecHeartbeatPayload, ExecSpawnReport, ExecSpawnReportPayload, FileRecoveryQuotaCommand,
    FileRecoveryQuotaRequest, RememberSecurityDecisionPayload, SessionKey, SignalingErrorPayload,
    TerminalCommandsListedPayload, VirtualDisplayAttachOutcome, VirtualDisplayAttachResultPayload,
};
use std::time::Duration;

fn key(session: &str) -> WorkerKey {
    WorkerKey {
        session: SessionKey {
            platform_session_id: session.into(),
            session_generation: 1,
        },
        desktop: DesktopTarget::LinuxSession,
    }
}

const INCARNATION: u64 = 5;

fn incarnation() -> WorkerIncarnation {
    WorkerIncarnation::for_test(INCARNATION)
}

fn admitted(
    message: &WorkerToService,
    from: &WorkerKey,
    capacity: &ExecCapacity,
    requests: &ResidentRequestRoutes,
) -> bool {
    resident_output_admitted(
        message,
        from,
        incarnation(),
        |connection| connection == "owned",
        false,
        capacity,
        requests,
        &ReplyRoutes::default(),
    )
}

fn bound(
    capacity: &ExecCapacity,
    generation: &str,
    worker: &WorkerKey,
    owner: Option<&str>,
    daemon_pty: bool,
) {
    capacity
        .try_admit(
            generation,
            desk_agent_protocol::exec::ExecRunMode::Foreground,
            8,
            Duration::from_secs(60),
        )
        .unwrap();
    capacity
        .bind(
            generation,
            ExecBinding {
                target: ExecWorkerTarget {
                    worker_key: Some(worker.clone()),
                    source_incarnation: incarnation(),
                    session_target_id: worker.session.platform_session_id.clone(),
                    registration_generation: 1,
                    wire_worker_incarnation: INCARNATION,
                },
                owner_connection_id: owner.map(str::to_owned),
                daemon_pty,
            },
        )
        .unwrap();
}

fn heartbeat(generation: &str) -> WorkerToService {
    WorkerToService::ExecHeartbeat(ExecHeartbeatPayload {
        request_id: generation.into(),
        connection_id: None,
        running_ms: 1,
    })
}

fn spawn_failed(generation: &str) -> WorkerToService {
    WorkerToService::ExecSpawnReport(ExecSpawnReportPayload {
        request_id: generation.into(),
        connection_id: None,
        report: ExecSpawnReport::Failed {
            reason: "refused".into(),
        },
    })
}

#[test]
fn central_execution_output_comes_only_from_its_dispatched_worker() {
    let capacity = ExecCapacity::new();
    let requests = ResidentRequestRoutes::default();
    bound(&capacity, "g1", &key("a"), None, false);
    assert!(admitted(&heartbeat("g1"), &key("a"), &capacity, &requests));
    assert!(!admitted(&heartbeat("g1"), &key("b"), &capacity, &requests));
    assert!(!resident_output_admitted(
        &heartbeat("g1"),
        &key("a"),
        WorkerIncarnation::for_test(INCARNATION + 1),
        |_| true,
        false,
        &capacity,
        &requests,
        &ReplyRoutes::default(),
    ));
    assert!(!admitted(
        &heartbeat("unbound"),
        &key("a"),
        &capacity,
        &requests
    ));
}

/// An output read is answered only by the worker running that execution:
/// another session's worker cannot supply (or overwrite) its tail.
#[test]
fn an_output_read_comes_only_from_the_dispatched_worker() {
    let capacity = ExecCapacity::new();
    let requests = ResidentRequestRoutes::default();
    bound(&capacity, "g1", &key("a"), None, false);
    let read = |generation: &str| {
        WorkerToService::ExecOutputRead(desk_ipc_protocol::message::ExecOutputReadPayload {
            request_id: "read-1".into(),
            execution_generation: generation.into(),
            tail: None,
        })
    };
    assert!(admitted(&read("g1"), &key("a"), &capacity, &requests));
    assert!(!admitted(&read("g1"), &key("b"), &capacity, &requests));
    assert!(!admitted(&read("unbound"), &key("a"), &capacity, &requests));
}

#[test]
fn a_failed_spawn_still_admits_the_result_that_follows() {
    let capacity = ExecCapacity::new();
    let requests = ResidentRequestRoutes::default();
    bound(&capacity, "g1", &key("a"), None, false);
    assert!(admitted(
        &spawn_failed("g1"),
        &key("a"),
        &capacity,
        &requests
    ));
    // Admission does not consume the binding; the result after it still passes.
    assert!(admitted(&heartbeat("g1"), &key("a"), &capacity, &requests));
}

#[test]
fn root_pty_and_browser_owned_executions_take_no_connection_less_worker_output() {
    let capacity = ExecCapacity::new();
    let requests = ResidentRequestRoutes::default();
    bound(&capacity, "root", &key("a"), None, true);
    bound(&capacity, "browser", &key("a"), Some("owned"), false);
    assert!(!admitted(
        &spawn_failed("root"),
        &key("a"),
        &capacity,
        &requests
    ));
    assert!(!admitted(
        &heartbeat("browser"),
        &key("a"),
        &capacity,
        &requests
    ));
}

#[test]
fn connection_less_replies_need_the_recorded_route_and_type() {
    let capacity = ExecCapacity::new();
    let requests = ResidentRequestRoutes::default();
    let listed = |request_id: &str| {
        WorkerToService::TerminalCommandsListed(TerminalCommandsListedPayload {
            request_id: request_id.into(),
            connection_id: None,
            terminals: desk_signal_facade::model::terminal::TerminalList {
                commands: vec![],
                current: 0,
            },
        })
    };
    let error = |request_id: &str, signaling_type| {
        WorkerToService::SignalingError(SignalingErrorPayload {
            request_id: request_id.into(),
            connection_id: String::new(),
            signaling_type,
            error_code: 1,
            error_message: None,
        })
    };
    let record = |request_id: &str| {
        crate::daemon::worker_manager::resident_request_routes::record_for_test(
            &requests,
            request_id,
            key("a"),
            incarnation(),
            crate::daemon::worker_manager::resident_request_routes::ExpectedReply::single_for_test(
                SignalingType::TerminalCommandsListed,
            ),
        )
    };
    assert!(!admitted(&listed("t1"), &key("a"), &capacity, &requests));
    record("t1");
    assert!(!admitted(&listed("t1"), &key("b"), &capacity, &requests));
    assert!(admitted(&listed("t1"), &key("a"), &capacity, &requests));
    // Answered once.
    assert!(!admitted(&listed("t1"), &key("a"), &capacity, &requests));

    record("t2");
    assert!(!admitted(
        &error("t2", SignalingType::FileRecoveryManaged),
        &key("a"),
        &capacity,
        &requests
    ));
    assert!(admitted(
        &error("t2", SignalingType::TerminalCommandsListed),
        &key("a"),
        &capacity,
        &requests
    ));
}

#[test]
fn connection_output_and_worker_requests_keep_their_own_checks() {
    let capacity = ExecCapacity::new();
    let requests = ResidentRequestRoutes::default();
    let browser_list = |connection: &str| {
        WorkerToService::TerminalCommandsListed(TerminalCommandsListedPayload {
            request_id: "t".into(),
            connection_id: Some(connection.into()),
            terminals: desk_signal_facade::model::terminal::TerminalList {
                commands: vec![],
                current: 0,
            },
        })
    };
    assert!(admitted(
        &browser_list("owned"),
        &key("a"),
        &capacity,
        &requests
    ));
    assert!(!admitted(
        &browser_list("other"),
        &key("a"),
        &capacity,
        &requests
    ));
    let quota = WorkerToService::FileRecoveryQuotaRequested(FileRecoveryQuotaRequest {
        request_id: "q".into(),
        os_user: "1000".into(),
        command: FileRecoveryQuotaCommand::BeginEpochCleanup { expected_epoch: 1 },
    });
    assert!(admitted(&quota, &key("a"), &capacity, &requests));
}

fn route(
    requests: &ResidentRequestRoutes,
    request_id: &str,
    terminal: SignalingType,
    interim: Option<SignalingType>,
) {
    crate::daemon::worker_manager::resident_request_routes::record_for_test(
        requests,
        request_id,
        key("a"),
        incarnation(),
        crate::daemon::worker_manager::resident_request_routes::ExpectedReply { terminal, interim },
    );
}

/// A central read or recovery is answered under its dispatch id, only by the
/// worker instance the dispatch was handed to, for as long as it is pending.
#[test]
fn a_central_read_answer_needs_its_route_and_worker() {
    use desk_ipc_protocol::message::{RemoteReadCompletedPayload, RemoteReadResult};
    let capacity = ExecCapacity::new();
    let requests = ResidentRequestRoutes::default();
    let reply_routes = ReplyRoutes::default();
    let (connection, _connection_rx) = tokio::sync::mpsc::unbounded_channel();
    let dispatch = reply_routes
        .register("central-read", &connection, "lost".into())
        .unwrap();
    let answer = WorkerToService::RemoteReadCompleted(RemoteReadCompletedPayload {
        request_id: dispatch.clone(),
        result: RemoteReadResult::Output(b"{}".to_vec()),
    });
    let from = |key: &WorkerKey, incarnation: WorkerIncarnation| {
        resident_output_admitted(
            &answer,
            key,
            incarnation,
            |_| false,
            false,
            &capacity,
            &requests,
            &reply_routes,
        )
    };
    // Not yet handed to a worker.
    assert!(!from(&key("a"), incarnation()));
    reply_routes.bind_worker(&dispatch, Some(&key("a")), incarnation());
    assert!(!from(
        &key("a"),
        WorkerIncarnation::for_test(INCARNATION + 1)
    ));
    assert!(!from(&key("b"), incarnation()));
    assert!(from(&key("a"), incarnation()));
    // Answered: the route is gone and a repeat is refused.
    reply_routes.take(&dispatch);
    assert!(!from(&key("a"), incarnation()));
}

#[test]
fn a_central_action_reports_start_and_completion_and_a_stop_its_state() {
    use desk_agent_protocol::computer_use::{
        ComputerActionCompleted, ComputerActionPhase, ComputerActionResultClass,
        ComputerActionStartDisposition, ComputerActionStarted, ComputerActionStateReport,
    };
    use desk_ipc_protocol::message::{
        ComputerActionCompletedPayload, ComputerActionStartedPayload,
        ComputerActionStateReportedPayload,
    };
    let capacity = ExecCapacity::new();
    let requests = ResidentRequestRoutes::default();
    let started = WorkerToService::ComputerActionStarted(ComputerActionStartedPayload {
        request_id: "gen-1".into(),
        connection_id: None,
        started: ComputerActionStarted {
            work_id: "w".into(),
            action_request_id: "a".into(),
            execution_generation: "gen-1".into(),
            disposition: ComputerActionStartDisposition::MayHaveStarted,
            executor_accepted: true,
            reason: None,
        },
    });
    let completed = WorkerToService::ComputerActionCompleted(ComputerActionCompletedPayload {
        request_id: "gen-1".into(),
        connection_id: None,
        completed: ComputerActionCompleted {
            work_id: "w".into(),
            action_request_id: "a".into(),
            execution_generation: "gen-1".into(),
            result: ComputerActionResultClass::Verified,
            facts: vec![],
            message: None,
            output: None,
        },
    });
    let stopped =
        WorkerToService::ComputerActionStateReported(ComputerActionStateReportedPayload {
            request_id: "stop-1".into(),
            connection_id: None,
            state: ComputerActionStateReport {
                work_id: "w".into(),
                action_request_id: "a".into(),
                execution_generation: "gen-1".into(),
                phase: ComputerActionPhase::CancelRequested,
                result: None,
            },
        });
    for unrouted in [&started, &completed, &stopped] {
        assert!(!admitted(unrouted, &key("a"), &capacity, &requests));
    }
    route(
        &requests,
        "gen-1",
        SignalingType::ComputerActionCompleted,
        Some(SignalingType::ComputerActionStarted),
    );
    route(
        &requests,
        "stop-1",
        SignalingType::ComputerActionStateReported,
        None,
    );
    assert!(!admitted(&started, &key("b"), &capacity, &requests));
    assert!(admitted(&started, &key("a"), &capacity, &requests));
    assert!(admitted(&stopped, &key("a"), &capacity, &requests));
    assert!(admitted(&completed, &key("a"), &capacity, &requests));
    assert!(!admitted(&completed, &key("a"), &capacity, &requests));
}

fn attach_result() -> WorkerToService {
    WorkerToService::VirtualDisplayAttachResult(VirtualDisplayAttachResultPayload {
        instance_id: r"SWD\LcxboxVirtualDisplay\LcxboxVirtualDisplay".into(),
        outcome: VirtualDisplayAttachOutcome::Attached(r"\\.\DISPLAY4".into()),
    })
}

fn exclusive_result() -> WorkerToService {
    WorkerToService::ExclusiveResult(ExclusiveResultPayload {
        op_id: 7,
        direction: ExclusiveDirection::Entering,
        outcome: ExclusiveOutcome::Entered,
    })
}

fn from_worker(message: &WorkerToService, is_virtual_display_worker: bool) -> bool {
    resident_output_admitted(
        message,
        &key("a"),
        incarnation(),
        |_| false,
        is_virtual_display_worker,
        &ExecCapacity::new(),
        &ResidentRequestRoutes::default(),
        &ReplyRoutes::default(),
    )
}

/// Regression (on device 2026-11-20): the resident worker that resolved the
/// IDD answered with a connection-less `VirtualDisplayAttachResult`, which was
/// dropped, so the supervisor never reached Attached and the browser was never
/// told which display is virtual.
#[test]
fn virtual_display_results_come_only_from_the_virtual_display_worker() {
    for message in [attach_result(), exclusive_result()] {
        assert!(from_worker(&message, true));
        // Another session's worker, or the console's sign-in desktop worker.
        assert!(!from_worker(&message, false));
    }
}

#[test]
fn being_the_virtual_display_worker_admits_nothing_else_connection_less() {
    let other = WorkerToService::RememberSecurityDecision(RememberSecurityDecisionPayload {
        capability:
            desk_signal_facade::model::security_settings::SecurityPermissionType::RemoteControl,
        approved: true,
        expected_generation: 1,
    });
    assert!(!from_worker(&other, true));
    assert!(!from_worker(&heartbeat("unbound"), true));
}

fn physical_mode_reply(request_id: &str, connection_id: &str) -> WorkerToService {
    WorkerToService::PhysicalDisplayMode(
        desk_ipc_protocol::message::PhysicalDisplayModeResponsePayload {
            request_id: request_id.into(),
            connection_id: connection_id.into(),
            connection_epoch: "epoch".into(),
            operation_id: 1,
            outcome: desk_ipc_protocol::message::PhysicalDisplayModeOutcome::Failed("x".into()),
        },
    )
}

/// The restore after the last connection left names no connection; only the
/// worker it was sent to may answer it, once (fast user switch: the last
/// connection was bound to another session's worker).
#[test]
fn a_connection_less_physical_mode_reply_needs_its_route() {
    let capacity = ExecCapacity::new();
    let requests = ResidentRequestRoutes::default();
    crate::daemon::worker_manager::resident_request_routes::record_for_test(
        &requests,
        "restore-1",
        key("a"),
        incarnation(),
        crate::daemon::worker_manager::resident_request_routes::ExpectedReply::single_for_test(
            SignalingType::DisplaySettingsChanged,
        ),
    );
    let reply = physical_mode_reply("restore-1", "");
    assert!(!admitted(&reply, &key("b"), &capacity, &requests));
    assert!(admitted(&reply, &key("a"), &capacity, &requests));
    // Consumed.
    assert!(!admitted(&reply, &key("a"), &capacity, &requests));
    // Without a route, nothing.
    assert!(!admitted(
        &physical_mode_reply("unknown", ""),
        &key("a"),
        &capacity,
        &requests
    ));
    // A reply naming a connection still needs to own it.
    assert!(admitted(
        &physical_mode_reply("r", "owned"),
        &key("a"),
        &capacity,
        &requests
    ));
    assert!(!admitted(
        &physical_mode_reply("r", "other"),
        &key("a"),
        &capacity,
        &requests
    ));
}
