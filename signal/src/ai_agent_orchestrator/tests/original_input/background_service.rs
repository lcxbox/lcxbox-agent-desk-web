//! A `run_in_background` command on the OSS host: its foreground wait ends
//! with a definitive result or its task id, its task keeps running through
//! unknown answers until its dispatch deadline, and the model reads its output
//! and stops it through the host's own tools.
use super::command_exemption::{DEVICE, HOST_FIXTURE, Host, Parent, RUN, new_host_with};
use super::*;
use desk_agent_protocol::edge_exec::{
    EdgeExecDisposition, EdgeExecRequestPayload, EdgeExecResultPayload,
};
use desk_agent_protocol::exec_lifecycle::{
    ExecControlAction, ExecControlPayload, ExecOutputTail, ExecState, ExecStateReplyPayload,
};
use desk_agent_protocol::{AgentOutcome, ExecOutput, ExecOutputStreams, OperationOutput};
use desk_diagnose_core::seam::{ExecOutcome, StopTaskOutcome, ToolSeam};
use desk_signal_facade::service::{EdgeExecObserver, ExecStateReplyObserver};

const CONNECTION: &str = "live-exempt-host";

fn background_call() -> serde_json::Value {
    serde_json::json!({
        "target_ref": DEVICE, "shell": "bash", "command": "docker ps", "run_in_background": true
    })
}

fn foreground_call() -> serde_json::Value {
    serde_json::json!({
        "target_ref": DEVICE, "shell": "bash", "command": "docker ps", "timeout_ms": 1000
    })
}

/// The live receipt of a duplicate frame: it ends the foreground wait at
/// once without a result.
fn duplicate() -> Option<EdgeExecDisposition> {
    Some(EdgeExecDisposition::ExecutionStateUnknown {
        reason: "duplicate frame".into(),
    })
}

fn exec_output(stdout: &str) -> AgentOutcome {
    AgentOutcome::Ok(OperationOutput::Exec(ExecOutput {
        started: true,
        termination_signal: None,
        failure: None,
        diagnostics: vec![],
        exit_code: Some(0),
        duration_ms: 1,
        redactions: vec![],
        streams: ExecOutputStreams::Split {
            stdout: stdout.into(),
            stderr: String::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            stdout_total_bytes: stdout.len() as u64,
            stderr_total_bytes: 0,
        },
        file_changes: None,
    }))
}

async fn source(connections: &SharedConnectionMap) -> ConnectionState {
    connections
        .read()
        .await
        .current_oss_server(DEVICE)
        .unwrap()
        .clone()
}

/// Receive the command frame and answer it live with `disposition`.
async fn answer_plan(
    host: &Host,
    device: &mut actix_web::body::BoxBody,
    disposition: Option<EdgeExecDisposition>,
) -> desk_agent_protocol::exec::ExecPlan {
    let frame = receive_device_frame_from(device).await;
    assert_eq!(frame.signaling_type, SignalingType::ExecuteEdgePlan);
    let payload: serde_json::Value = frame.get_data().unwrap();
    let EdgeExecRequestPayload::Agentic { plan, .. } =
        serde_json::from_value(payload["inner"].clone()).unwrap();
    if let Some(disposition) = disposition {
        let reply = SignalingModel::new(
            &frame.request_id,
            SignalingType::EdgeExecutionCompleted,
            None,
            None,
            Some(
                serde_json::to_value(EdgeExecResultPayload {
                    request_id: frame.request_id.clone(),
                    disposition,
                })
                .unwrap(),
            ),
            None,
        );
        crate::agent_exec::SignalEdgeExecObserver::new(
            crate::agent_exec::global_agent_exec_pending(),
            host.db.clone(),
        )
        .on_edge_exec_result(&source(&host.connections).await, &reply)
        .await;
    }
    plan
}

/// Receive one control frame and answer it with `state`, `result` and
/// `tail` under the frame's own request id. Returns the control action.
async fn answer_control(
    host: &Host,
    device: &mut actix_web::body::BoxBody,
    state: ExecState,
    result: Option<AgentOutcome>,
    tail: Option<ExecOutputTail>,
) -> ExecControlAction {
    let frame = receive_device_frame_from(device).await;
    assert_eq!(frame.signaling_type, SignalingType::ControlExecution);
    let control: ExecControlPayload = frame.get_data().unwrap();
    let reply = SignalingModel::new(
        &frame.request_id,
        SignalingType::ExecutionStateReported,
        None,
        None,
        Some(
            serde_json::to_value(ExecStateReplyPayload {
                execution_generation: control.execution_generation,
                state,
                containment_identity: None,
                running_ms: None,
                detail: None,
                result_json: result.map(|outcome| serde_json::to_string(&outcome).unwrap()),
                output_tail: tail,
            })
            .unwrap(),
        ),
        None,
    );
    crate::agent_exec::SignalExecStateReplyObserver::new(
        crate::agent_exec::global_agent_exec_pending(),
    )
    .on_exec_state_reply(&source(&host.connections).await, &reply)
    .await;
    control.action
}

async fn task_of(host: &Host) -> crate::entity::agent_exec_task::Model {
    crate::entity::agent_exec_task::Entity::find()
        .one(&host.db)
        .await
        .unwrap()
        .unwrap()
}

async fn services(host: &Host) -> Vec<String> {
    crate::controller::ai_agent_session::background_services(&host.db, &host.connections, "1")
        .await
        .unwrap()
        .into_iter()
        .map(|service| service.task_id)
        .collect()
}

/// Dispatch the background call while the device answers its frame with
/// `disposition`.
async fn dispatch(
    host: &Host,
    tools: &crate::remote_tool_edge::SignalAiAgentTools,
    device: &mut actix_web::body::BoxBody,
    disposition: Option<EdgeExecDisposition>,
) -> Result<ExecOutcome, AgentError> {
    let (outcome, plan) = tokio::join!(host.execute(tools), answer_plan(host, device, disposition));
    let _ = plan;
    outcome
}

/// A duplicate frame's `ExecutionStateUnknown` receipt ends the foreground
/// wait with the task id and leaves the task running; the reconcile's
/// `Running` answer ends its dispatch deadline and it stays listed. The same
/// receipt makes a foreground command unknown.
#[actix_web::test]
async fn an_unknown_live_receipt_returns_the_background_task_and_keeps_it_running() {
    let _fixture = HOST_FIXTURE.lock().await;
    let (host, mut device) = new_host_with(Parent::Current, background_call()).await;
    let tools = host.tools(host.destination.clone());
    let (outcome, plan) = tokio::join!(
        host.execute(&tools),
        answer_plan(&host, &mut device, duplicate())
    );
    assert!(plan.run_mode.is_background());
    let Ok(ExecOutcome::Dispatched(action)) = outcome else {
        panic!("expected the task id, got {outcome:?}");
    };
    let task = task_of(&host).await;
    assert_eq!(action.action_request_id, task.exec_request_id);
    assert_eq!(task.status, crate::agent_exec_store::STATUS_RUNNING);
    assert_eq!(task.run_mode, crate::agent_exec_store::RUN_MODE_BACKGROUND);
    assert!(task.deadline.is_some());
    assert_eq!(services(&host).await, vec![task.exec_request_id.clone()]);

    let pending = crate::agent_exec::global_agent_exec_pending();
    let (settled, action) = tokio::join!(
        crate::agent_exec::reconcile_background(&host.db, &host.connections, &pending, &task),
        answer_control(&host, &mut device, ExecState::Running, None, None)
    );
    assert!(!settled.unwrap());
    assert_eq!(action, ExecControlAction::QueryState);
    let task = task_of(&host).await;
    assert_eq!(task.status, crate::agent_exec_store::STATUS_RUNNING);
    assert_eq!(task.deadline, None);
    assert_eq!(services(&host).await, vec![task.exec_request_id.clone()]);
    // Without a deadline, a later pass without an answer changes nothing.
    crate::agent_exec_store::SignalAgentExecStore::new(host.db.clone())
        .expire_unconfirmed_background(
            &task.execution_generation,
            desk_agent_data_store::datetime::utc_now()
                + desk_agent_data_store::datetime::database_interval(
                    jiff::SignedDuration::from_hours(48),
                ),
        )
        .await
        .unwrap();
    assert_eq!(
        task_of(&host).await.status,
        crate::agent_exec_store::STATUS_RUNNING
    );

    let (host, mut device) = new_host_with(Parent::Current, foreground_call()).await;
    let tools = host.tools(host.destination.clone());
    assert!(matches!(
        dispatch(&host, &tools, &mut device, duplicate()).await,
        Ok(ExecOutcome::Unknown(_))
    ));
    assert_eq!(
        task_of(&host).await.status,
        crate::agent_exec_store::STATUS_UNKNOWN
    );
    assert!(services(&host).await.is_empty());
}

/// A start that fails within the foreground wait returns like a foreground
/// command and leaves nothing running.
#[actix_web::test]
async fn a_background_start_failure_returns_like_a_foreground_command() {
    let _fixture = HOST_FIXTURE.lock().await;
    let (host, mut device) = new_host_with(Parent::Current, background_call()).await;
    let tools = host.tools(host.destination.clone());
    let error = dispatch(
        &host,
        &tools,
        &mut device,
        Some(EdgeExecDisposition::HostAtCapacity {
            error: EdgeExecDisposition::safe_error(
                AgentErrorKind::HostAtCapacity,
                "this device already runs 4 background tasks (limit 4)",
                true,
            ),
        }),
    )
    .await
    .unwrap_err();
    assert!(
        error.message.contains("background tasks"),
        "{}",
        error.message
    );
    assert_eq!(
        task_of(&host).await.status,
        crate::agent_exec_store::STATUS_DONE
    );
    assert!(services(&host).await.is_empty());
}

/// The device connection closes during the foreground wait after the frame
/// was written: the call returns the task id and the task stays running.
#[actix_web::test]
async fn a_short_disconnect_after_the_frame_returns_the_task_id() {
    let _fixture = HOST_FIXTURE.lock().await;
    let (host, mut device) = new_host_with(Parent::Current, background_call()).await;
    let tools = host.tools(host.destination.clone());
    let (outcome, ()) = tokio::join!(host.execute(&tools), async {
        answer_plan(&host, &mut device, None).await;
        crate::agent_exec::global_agent_exec_pending().drain_for_connection(CONNECTION);
    });
    assert!(
        matches!(outcome, Ok(ExecOutcome::Dispatched(_))),
        "{outcome:?}"
    );
    let task = task_of(&host).await;
    assert_eq!(task.status, crate::agent_exec_store::STATUS_RUNNING);
    assert_eq!(services(&host).await, vec![task.exec_request_id]);
}

/// `read_task_output` reads the running tail from the device under the
/// command's label exported to the current model only; once the command
/// exited, the stored result answers. Another conversation's task is
/// refused.
#[actix_web::test]
async fn read_task_output_reads_the_running_tail_and_then_the_stored_result() {
    let _fixture = HOST_FIXTURE.lock().await;
    let (host, mut device) = new_host_with(Parent::Current, background_call()).await;
    let tools = host.tools(host.destination.clone());
    assert!(matches!(
        dispatch(&host, &tools, &mut device, duplicate()).await,
        Ok(ExecOutcome::Dispatched(_))
    ));
    let task = task_of(&host).await;

    let tail = ExecOutputTail {
        stdout: "VITE ready on :5173\n".into(),
        stdout_total_bytes: 4096,
        stdout_truncated: true,
        ..Default::default()
    };
    let (read, action) = tokio::join!(
        tools.read_task_output(&task.exec_request_id, 1024),
        answer_control(&host, &mut device, ExecState::Running, None, Some(tail))
    );
    assert_eq!(action, ExecControlAction::ReadOutput { max_bytes: 1024 });
    let read = read.unwrap();
    let content: serde_json::Value = serde_json::from_str(&read.output.content).unwrap();
    assert_eq!(content["status"], "running");
    assert_eq!(content["stdout"], "VITE ready on :5173\n");
    assert_eq!(content["stdout_total_bytes"], 4096);
    let envelope = read.data_envelope.unwrap();
    assert_eq!(envelope.provenance.source_tool_name, "exec_command");
    assert_eq!(
        envelope.allowed_destinations,
        vec![host.destination.clone()]
    );
    assert_eq!(
        envelope.content.size_bytes(),
        read.output.content.len() as u64
    );

    // Another model cannot read it.
    let other = desk_agent_protocol::data_lineage::DestinationIdentity::Model {
        connection_id: "another-gateway".into(),
        connection_revision: 1,
        model_id: "another-model".into(),
        profile_revision: 1,
    };
    let error = host
        .tools(other)
        .read_task_output(&task.exec_request_id, 1024)
        .await
        .unwrap_err();
    assert!(error.safe_for_model && error.message.contains("not available"));

    // The device reports the command finished without its result; the host
    // asks its state, settles the stored result and answers with its tail.
    let (read, ()) = tokio::join!(tools.read_task_output(&task.exec_request_id, 6), async {
        answer_control(&host, &mut device, ExecState::Terminal, None, None).await;
        assert_eq!(
            answer_control(
                &host,
                &mut device,
                ExecState::Terminal,
                Some(exec_output("server stopped")),
                None,
            )
            .await,
            ExecControlAction::QueryState
        );
    });
    let content: serde_json::Value = serde_json::from_str(&read.unwrap().output.content).unwrap();
    assert_eq!(content["status"], "exited");
    assert_eq!(content["stdout"], "topped");
    assert_eq!(content["stdout_truncated"], true);
    assert_eq!(
        task_of(&host).await.status,
        crate::agent_exec_store::STATUS_DONE
    );
    assert!(services(&host).await.is_empty());

    // Another conversation's task is not this conversation's to read.
    let store = crate::agent_exec_store::SignalAgentExecStore::new(host.db.clone());
    store
        .create(
            "other-task",
            "other-generation",
            "other-run",
            "other-call",
            CONNECTION,
            DEVICE,
            desk_agent_data_store::datetime::utc_now(),
        )
        .await
        .unwrap();
    for id in ["other-task", "missing-task"] {
        let error = tools.read_task_output(id, 1024).await.unwrap_err();
        assert!(
            error
                .message
                .contains("not name a command of this conversation")
        );
        let error = tools.stop_task(id).await.unwrap_err();
        assert!(
            error
                .message
                .contains("not name a command of this conversation")
        );
    }
    assert_ne!(RUN, "other-run");
}

/// `stop_task` records the stop, which the stop scan delivers; the command
/// settles within the wait and its receipt becomes the stop call's result,
/// with its notification window opened at its terminal time.
#[actix_web::test]
async fn stop_task_returns_the_settled_result_under_its_delivery_id() {
    let _fixture = HOST_FIXTURE.lock().await;
    let (host, mut device) = new_host_with(Parent::Current, background_call()).await;
    let tools = host.tools(host.destination.clone());
    assert!(matches!(
        dispatch(&host, &tools, &mut device, duplicate()).await,
        Ok(ExecOutcome::Dispatched(_))
    ));
    let task = task_of(&host).await;
    let dispatcher = crate::agent_exec::SignalCommandCancelDispatcher::new(
        host.db.clone(),
        host.connections.clone().into_inner(),
    );
    let (stopped, ()) = tokio::join!(tools.stop_task(&task.exec_request_id), async {
        // The stop is durable before the scan picks it up.
        while task_of(&host).await.cancel_requested_at.is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let (sent, action) = tokio::join!(
            dispatcher.scan_once(0),
            answer_control(
                &host,
                &mut device,
                ExecState::Terminal,
                Some(exec_output("stopped by the owner")),
                None,
            )
        );
        assert_eq!(sent.unwrap().1, 1);
        assert!(matches!(action, ExecControlAction::Cancel { .. }));
    });
    let Ok(StopTaskOutcome::Stopped {
        output,
        event_id,
        data_envelope,
    }) = stopped
    else {
        panic!("expected a settled stop, got {stopped:?}");
    };
    let settled = task_of(&host).await;
    assert_eq!(event_id, settled.event_id);
    assert!(output.content.contains("stopped by the owner"));
    let window = settled.updated_at.timestamp_millis() as u64
        + desk_diagnose_core::command_completion::COMPLETION_GRACE_MS;
    assert_eq!(
        data_envelope.unwrap().retention.expires_at_unix_ms,
        Some(window)
    );
    let original = crate::capability_grant_store::computer_binding::original_on(
        &host.db,
        &settled.execution_generation,
    )
    .await
    .unwrap();
    let payload = &original.2;
    let origin = payload.command_origin.as_ref().unwrap();
    assert_eq!(
        origin
            .command_completion
            .as_ref()
            .unwrap()
            .expires_at_unix_ms,
        Some(window)
    );
    assert_eq!(
        serde_json::to_value(payload.command_export.as_ref().unwrap()).unwrap()["expires_at_unix_ms"],
        serde_json::json!(window)
    );
    // An ended task cannot be stopped again.
    let error = tools.stop_task(&task.exec_request_id).await.unwrap_err();
    assert!(error.message.contains("already ended"), "{}", error.message);
    assert!(services(&host).await.is_empty());
}

/// With the device offline the stop stays requested and the call returns
/// after its wait without a result.
#[actix_web::test]
async fn stop_task_reports_a_requested_stop_when_the_device_is_offline() {
    let _fixture = HOST_FIXTURE.lock().await;
    let (host, mut device) = new_host_with(Parent::Current, background_call()).await;
    let tools = host.tools(host.destination.clone());
    assert!(matches!(
        dispatch(&host, &tools, &mut device, duplicate()).await,
        Ok(ExecOutcome::Dispatched(_))
    ));
    host.connections.write().await.remove(CONNECTION);
    let task = task_of(&host).await;
    assert!(matches!(
        tools.stop_task(&task.exec_request_id).await,
        Ok(StopTaskOutcome::StopRequested)
    ));
    let task = task_of(&host).await;
    assert!(task.cancel_requested_at.is_some());
    assert_eq!(task.status, crate::agent_exec_store::STATUS_RUNNING);
}

/// A call re-entered after a restart marked its dispatch unknown answers from
/// the task: the original task id while it runs, unknown only after its
/// dispatch deadline expired, and nothing is sent again.
#[actix_web::test]
async fn a_reentered_background_call_answers_from_its_task() {
    let _fixture = HOST_FIXTURE.lock().await;
    let (host, mut device) = new_host_with(Parent::Current, background_call()).await;
    let tools = host.tools(host.destination.clone());
    let Ok(ExecOutcome::Dispatched(first)) =
        dispatch(&host, &tools, &mut device, duplicate()).await
    else {
        panic!("expected the task id");
    };
    crate::capability_grant_store::SignalCapabilityGrantStore::new(host.db.clone())
        .recover_unfinished_dispatches_after_restart(jiff::Timestamp::now().as_millisecond() as u64)
        .await
        .unwrap();
    let Ok(ExecOutcome::Dispatched(again)) = host.execute(&tools).await else {
        panic!("expected the original task id");
    };
    assert_eq!(again, first);
    assert_eq!(
        task_of(&host).await.status,
        crate::agent_exec_store::STATUS_RUNNING
    );

    let task = task_of(&host).await;
    let store = crate::agent_exec_store::SignalAgentExecStore::new(host.db.clone());
    assert!(
        store
            .expire_unconfirmed_background(&task.execution_generation, task.deadline.unwrap(),)
            .await
            .unwrap()
    );
    assert!(matches!(
        host.execute(&tools).await,
        Ok(ExecOutcome::Unknown(action)) if action == first
    ));
    let sent = tokio::time::timeout(
        std::time::Duration::from_millis(300),
        receive_device_frame_from(&mut device),
    )
    .await;
    assert!(sent.is_err(), "a re-entered call sent another frame");
}
