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
    reply_control(host, &frame, state, result, tail).await
}

/// Answer the control `frame` the device received.
async fn reply_control(
    host: &Host,
    frame: &SignalingModel,
    state: ExecState,
    result: Option<AgentOutcome>,
    tail: Option<ExecOutputTail>,
) -> ExecControlAction {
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
        tools.command_read_output(&host.session, &task.exec_request_id, 1024),
        answer_control(&host, &mut device, ExecState::Running, None, Some(tail))
    );
    assert_eq!(action, ExecControlAction::ReadOutput { max_bytes: 1024 });
    let read = read.unwrap();
    let content: serde_json::Value = serde_json::from_str(&read.output.content).unwrap();
    assert_eq!(content["status"], "running");
    assert_eq!(content["stdout"], "VITE ready on :5173\n");
    assert_eq!(content["stdout_total_bytes"], 4096);
    let envelope = read.data_envelope.unwrap();
    assert_eq!(envelope.provenance.source_tool_name, "command_run");
    assert_eq!(
        envelope.allowed_destinations,
        vec![host.destination.clone()]
    );
    assert_eq!(
        envelope.content.size_bytes(),
        read.output.content.len() as u64
    );

    // A running answer without a tail (the worker did not answer in time)
    // is not an empty output: the model is told to read again.
    let (read, _) = tokio::join!(
        tools.command_read_output(&host.session, &task.exec_request_id, 1024),
        answer_control(&host, &mut device, ExecState::Running, None, None)
    );
    let error = read.unwrap_err();
    assert!(error.retryable && error.safe_for_model, "{error:?}");
    assert!(error.message.contains("read it again"), "{error:?}");

    // Another model cannot read it.
    let other = desk_agent_protocol::data_lineage::DestinationIdentity::Model {
        connection_id: "another-gateway".into(),
        connection_revision: 1,
        model_id: "another-model".into(),
        profile_revision: 1,
    };
    let error = host
        .tools(other)
        .command_read_output(&host.session, &task.exec_request_id, 1024)
        .await
        .unwrap_err();
    assert!(error.safe_for_model && error.message.contains("not available"));

    // The device reports the command finished without its result; the host
    // asks its state, settles the stored result and answers with its tail.
    let (read, ()) = tokio::join!(
        tools.command_read_output(&host.session, &task.exec_request_id, 8),
        async {
            answer_control(&host, &mut device, ExecState::Terminal, None, None).await;
            assert_eq!(
                answer_control(
                    &host,
                    &mut device,
                    ExecState::Terminal,
                    Some(exec_output("server\nstopped")),
                    None,
                )
                .await,
                ExecControlAction::QueryState
            );
        }
    );
    let read = read.unwrap();
    assert!(read.completion.is_none(), "truncated read must not settle");
    let content: serde_json::Value = serde_json::from_str(&read.output.content).unwrap();
    assert_eq!(content["status"], "exited");
    assert_eq!(content["exit_code"], 0);
    // The stored tail is cut at a line start.
    assert_eq!(content["stdout"], "stopped");
    assert_eq!(content["stdout_truncated"], true);
    let settled = task_of(&host).await;
    assert_eq!(settled.status, crate::agent_exec_store::STATUS_DONE);
    // Reading the full stored output returns the original receipt and acks delivery cleanly.
    let full = tools
        .command_read_output(&host.session, &task.exec_request_id, 1024)
        .await
        .unwrap();
    let full_json: serde_json::Value = serde_json::from_str(&full.output.content).unwrap();
    assert_eq!(full_json["status"], "exited");
    assert_eq!(full_json["exit_code"], 0);
    assert_eq!(full_json["stdout"], "server\nstopped");
    assert_eq!(full_json["stdout_truncated"], false);
    assert_eq!(
        full.completion.as_ref().map(|v| v.event_id.as_str()),
        Some(settled.event_id.as_str())
    );
    tools
        .ack_delivery(
            full.completion
                .as_ref()
                .map(|v| v.event_id.as_str())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        task_of(&host).await.delivery_state,
        crate::agent_exec_store::DELIVERY_CONSUMED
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
        let error = tools
            .command_read_output(&host.session, id, 1024)
            .await
            .unwrap_err();
        assert!(
            error
                .message
                .contains("not name a command of this conversation")
        );
        let error = tools.command_stop(&host.session, id).await.unwrap_err();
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
    let (stopped, ()) = tokio::join!(
        tools.command_stop(&host.session, &task.exec_request_id),
        async {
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
        }
    );
    let Ok(StopTaskOutcome::Stopped {
        output,
        event_id,
        data_envelope,
        ..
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
    let error = tools
        .command_stop(&host.session, &task.exec_request_id)
        .await
        .unwrap_err();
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
        tools
            .command_stop(&host.session, &task.exec_request_id)
            .await,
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

/// Store the session as an ended turn whose running task is `action` with
/// `run_mode`, as the dispatch save and the turn's settle leave it.
async fn end_turn_with(
    host: &Host,
    action: &desk_diagnose_core::session::ActionIdentity,
    run_mode: desk_agent_protocol::exec::ExecRunMode,
) -> desk_diagnose_core::session::PersistedAgentSession {
    use sea_orm::{ActiveModelTrait, Set};
    let row = crate::entity::agent_session::Entity::find()
        .one(&host.db)
        .await
        .unwrap()
        .unwrap();
    let mut session =
        desk_diagnose_core::session::PersistedAgentSession::decode_json(&row.state_json).unwrap();
    session.turn_state = desk_diagnose_core::session::TurnState::Idle;
    session.handled_input_seq = session.latest_input_seq;
    if !session
        .conversation
        .iter()
        .any(|message| message.tool_call_id.as_deref() == Some(host.call.id.as_str()))
    {
        session
            .conversation
            .push(desk_diagnose_core::chat::ChatMessage::tool_result(
                "background-running",
                &host.call.id,
                "running in the background",
            ));
    }
    session.execution_state = desk_diagnose_core::session::ExecutionState::Executing {
        action: action.clone(),
        run_mode,
    };
    session.version = row.version + 1;
    let mut active: crate::entity::agent_session::ActiveModel = row.into();
    active.state_json = Set(session.encode_json_for_storage().unwrap());
    active.version = Set(session.version);
    active.lease_deadline = Set(None);
    active.update(&host.db).await.unwrap();
    session
}

async fn slot_held(
    host: &Host,
    session: &desk_diagnose_core::session::PersistedAgentSession,
) -> bool {
    use sea_orm::TransactionTrait;
    let txn = host.db.begin().await.unwrap();
    crate::agent_run_event_store::main_requests::slot_held(&txn, session)
        .await
        .unwrap()
}

async fn set_task(host: &Host, run_mode: &str, status: &str) {
    use sea_orm::{ActiveModelTrait, Set};
    let mut active: crate::entity::agent_exec_task::ActiveModel = task_of(host).await.into();
    active.run_mode = Set(run_mode.into());
    active.status = Set(status.into());
    active.update(&host.db).await.unwrap();
}

/// A running command does not hold the next owner input once its turn
/// ended, whether it is a background service or a foreground command that
/// outlasted its wait. A command whose outcome became unknown holds it, and
/// so does a command that exited with its result still pending.
#[actix_web::test]
async fn a_running_command_does_not_hold_the_next_input() {
    use desk_agent_protocol::exec::ExecRunMode;
    let _fixture = HOST_FIXTURE.lock().await;
    let (host, mut device) = new_host_with(Parent::Current, background_call()).await;
    let tools = host.tools(host.destination.clone());
    let Ok(ExecOutcome::Dispatched(action)) =
        dispatch(&host, &tools, &mut device, duplicate()).await
    else {
        panic!("expected the task id");
    };
    let session = end_turn_with(&host, &action, ExecRunMode::Background).await;
    assert!(!desk_agent_data_store::main_request::holds_input_slot(
        &session
    ));
    assert!(!slot_held(&host, &session).await);

    set_task(
        &host,
        crate::agent_exec_store::RUN_MODE_FOREGROUND,
        crate::agent_exec_store::STATUS_RUNNING,
    )
    .await;
    let foreground = end_turn_with(&host, &action, ExecRunMode::Foreground).await;
    assert!(!desk_agent_data_store::main_request::holds_input_slot(
        &foreground
    ));
    assert!(!slot_held(&host, &foreground).await);

    set_task(
        &host,
        crate::agent_exec_store::RUN_MODE_FOREGROUND,
        crate::agent_exec_store::STATUS_UNKNOWN,
    )
    .await;
    assert!(slot_held(&host, &foreground).await);

    set_task(
        &host,
        crate::agent_exec_store::RUN_MODE_BACKGROUND,
        crate::agent_exec_store::STATUS_DONE,
    )
    .await;
    assert_eq!(
        task_of(&host).await.delivery_state,
        crate::agent_exec_store::DELIVERY_PENDING
    );
    assert!(slot_held(&host, &session).await);
}

/// The owner's stop of the main conversation ends its turn but leaves a
/// running background service and its task item; deleting the conversation
/// stops the service.
#[actix_web::test]
async fn a_main_stop_keeps_a_background_service_and_deletion_stops_it() {
    use desk_agent_protocol::exec::ExecRunMode;
    let _fixture = HOST_FIXTURE.lock().await;
    let (host, mut device) = new_host_with(Parent::Current, background_call()).await;
    let tools = host.tools(host.destination.clone());
    let Ok(ExecOutcome::Dispatched(action)) =
        dispatch(&host, &tools, &mut device, duplicate()).await
    else {
        panic!("expected the task id");
    };
    let session = end_turn_with(&host, &action, ExecRunMode::Background).await;
    let stops = crate::agent_subagent_store::SubAgentStore::new(host.db.clone());
    stops
        .stop_for_owner(
            RUN,
            "1",
            "",
            &desk_agent_protocol::ai_agent::subagent::AiAgentStopControl {
                client_request_id: "stop-with-service".into(),
                expected_input_revision: session.input_revision,
                expected_control_revision: session.control_revision,
                subagent_choice: None,
            },
        )
        .await
        .unwrap();
    let task = task_of(&host).await;
    assert_eq!(task.status, crate::agent_exec_store::STATUS_RUNNING);
    assert_eq!(task.cancel_requested_at, None);
    assert_eq!(work_cancelled(&host).await, vec![false]);
    let row = crate::entity::agent_session::Entity::find()
        .one(&host.db)
        .await
        .unwrap()
        .unwrap();
    let stopped =
        desk_diagnose_core::session::PersistedAgentSession::decode_json(&row.state_json).unwrap();
    assert!(stopped.main_stopped);
    assert_eq!(stopped.execution_state.background_tasks(), vec![&action]);
    assert_eq!(services(&host).await, vec![task.exec_request_id.clone()]);

    crate::agent_session_store::SignalAgentSessionStore::new(host.db.clone())
        .delete_for_subject(RUN, "1", "")
        .await
        .unwrap();
    assert!(task_of(&host).await.cancel_requested_at.is_some());
}

async fn work_cancelled(host: &Host) -> Vec<bool> {
    crate::entity::agent_action_item::Entity::find()
        .all(&host.db)
        .await
        .unwrap()
        .into_iter()
        .map(|item| item.cancel_requested_at.is_some())
        .collect()
}

/// A main stop still stops a command running past its wait in the
/// foreground: only background services keep running.
#[actix_web::test]
async fn a_main_stop_stops_a_running_foreground_command() {
    use desk_agent_protocol::exec::ExecRunMode;
    let _fixture = HOST_FIXTURE.lock().await;
    let (host, mut device) = new_host_with(Parent::Current, background_call()).await;
    let tools = host.tools(host.destination.clone());
    let Ok(ExecOutcome::Dispatched(action)) =
        dispatch(&host, &tools, &mut device, duplicate()).await
    else {
        panic!("expected the task id");
    };
    set_task(
        &host,
        crate::agent_exec_store::RUN_MODE_FOREGROUND,
        crate::agent_exec_store::STATUS_RUNNING,
    )
    .await;
    let session = end_turn_with(&host, &action, ExecRunMode::Foreground).await;
    crate::agent_subagent_store::SubAgentStore::new(host.db.clone())
        .stop_for_owner(
            RUN,
            "1",
            "",
            &desk_agent_protocol::ai_agent::subagent::AiAgentStopControl {
                client_request_id: "stop-foreground".into(),
                expected_input_revision: session.input_revision,
                expected_control_revision: session.control_revision,
                subagent_choice: None,
            },
        )
        .await
        .unwrap();
    assert!(task_of(&host).await.cancel_requested_at.is_some());
    assert_eq!(work_cancelled(&host).await, vec![true]);
}

/// A later request that no longer admits the task's device can neither read
/// nor stop it: no device query, no stored tail, no stop written.
#[actix_web::test]
async fn task_tools_refuse_a_device_outside_the_current_request() {
    let _fixture = HOST_FIXTURE.lock().await;
    let (host, mut device) = new_host_with(Parent::Current, background_call()).await;
    let tools = host.tools(host.destination.clone());
    assert!(matches!(
        dispatch(&host, &tools, &mut device, duplicate()).await,
        Ok(ExecOutcome::Dispatched(_))
    ));
    let task = task_of(&host).await;
    let mut later = host.session.clone();
    later.input_revision += 1;
    later.focus_epoch.input_revision = later.input_revision;
    later.capability_disclosure.focus_input_revision = later.input_revision;
    later
        .bind_agent_request_targets(vec!["another-device".into()])
        .unwrap();
    let error = tools
        .command_read_output(&later, &task.exec_request_id, 1024)
        .await
        .unwrap_err();
    assert!(error.message.contains("outside"), "{}", error.message);
    let error = tools
        .command_stop(&later, &task.exec_request_id)
        .await
        .unwrap_err();
    assert!(error.message.contains("outside"), "{}", error.message);
    assert!(task_of(&host).await.cancel_requested_at.is_none());
}

/// A main stop committed meanwhile (new control revision and lease token)
/// fences an older model's stop: the service the main stop kept still runs.
#[actix_web::test]
async fn a_stale_turn_cannot_stop_a_service() {
    let _fixture = HOST_FIXTURE.lock().await;
    let (host, mut device) = new_host_with(Parent::Current, background_call()).await;
    let tools = host.tools(host.destination.clone());
    assert!(matches!(
        dispatch(&host, &tools, &mut device, duplicate()).await,
        Ok(ExecOutcome::Dispatched(_))
    ));
    let task = task_of(&host).await;
    let row = crate::entity::agent_session::Entity::find()
        .one(&host.db)
        .await
        .unwrap()
        .unwrap();
    let mut stopped =
        desk_diagnose_core::session::PersistedAgentSession::decode_json(&row.state_json).unwrap();
    stopped.control_revision += 1;
    stopped.lease_token += 1;
    let mut active: crate::entity::agent_session::ActiveModel = row.into();
    active.state_json = sea_orm::Set(stopped.encode_json_for_storage().unwrap());
    active.lease_token = sea_orm::Set(stopped.lease_token as i64);
    sea_orm::ActiveModelTrait::update(active, &host.db)
        .await
        .unwrap();

    let error = tools
        .command_stop(&host.session, &task.exec_request_id)
        .await
        .unwrap_err();
    assert!(error.message.contains("not requested"), "{}", error.message);
    assert!(task_of(&host).await.cancel_requested_at.is_none());
}

/// The lease of the turn that holds the fence expired without a takeover:
/// its stop is not written either.
#[actix_web::test]
async fn a_turn_whose_lease_expired_cannot_stop_a_service() {
    let _fixture = HOST_FIXTURE.lock().await;
    let (host, mut device) = new_host_with(Parent::Current, background_call()).await;
    let tools = host.tools(host.destination.clone());
    assert!(matches!(
        dispatch(&host, &tools, &mut device, duplicate()).await,
        Ok(ExecOutcome::Dispatched(_))
    ));
    let task = task_of(&host).await;
    crate::entity::agent_session::Entity::update_many()
        .col_expr(
            crate::entity::agent_session::Column::LeaseDeadline,
            sea_orm::sea_query::Expr::value(Some(
                desk_agent_data_store::datetime::utc_now()
                    - desk_agent_data_store::datetime::database_interval(
                        jiff::SignedDuration::from_mins(1),
                    ),
            )),
        )
        .exec(&host.db)
        .await
        .unwrap();
    let error = tools
        .command_stop(&host.session, &task.exec_request_id)
        .await
        .unwrap_err();
    assert!(error.message.contains("not requested"), "{}", error.message);
    assert!(task_of(&host).await.cancel_requested_at.is_none());
    // The same stop under a live lease is written.
    crate::entity::agent_session::Entity::update_many()
        .col_expr(
            crate::entity::agent_session::Column::LeaseDeadline,
            sea_orm::sea_query::Expr::value(Some(
                desk_agent_data_store::datetime::utc_now()
                    + desk_agent_data_store::datetime::database_interval(
                        jiff::SignedDuration::from_mins(1),
                    ),
            )),
        )
        .exec(&host.db)
        .await
        .unwrap();
    host.connections.write().await.remove(CONNECTION);
    assert!(matches!(
        tools
            .command_stop(&host.session, &task.exec_request_id)
            .await,
        Ok(StopTaskOutcome::StopRequested)
    ));
    assert!(task_of(&host).await.cancel_requested_at.is_some());
}

/// An active wait that finds the command's outcome unknown answers with the
/// command's own identity and original call, and keeps its dispatch
/// unknown; a request outside the device gets no answer at all.
#[actix_web::test]
async fn an_active_wait_reports_an_unknown_command_under_its_own_identity() {
    let _fixture = HOST_FIXTURE.lock().await;
    let (host, mut device) = new_host_with(Parent::Current, foreground_call()).await;
    let tools = host.tools(host.destination.clone());
    let _ = dispatch(&host, &tools, &mut device, duplicate()).await;
    let task = task_of(&host).await;
    crate::entity::agent_exec_task::Entity::update_many()
        .col_expr(
            crate::entity::agent_exec_task::Column::Status,
            sea_orm::sea_query::Expr::value(crate::agent_exec_store::STATUS_UNKNOWN),
        )
        .exec(&host.db)
        .await
        .unwrap();

    let mut later = host.session.clone();
    later.input_revision += 1;
    later.focus_epoch.input_revision = later.input_revision;
    later.capability_disclosure.focus_input_revision = later.input_revision;
    later
        .bind_agent_request_targets(vec!["another-device".into()])
        .unwrap();
    let error = tools
        .background_wait_task(&later, &task.exec_request_id, &task.execution_generation)
        .await
        .unwrap_err();
    assert!(error.message.contains("outside"), "{}", error.message);

    let outcome = tools
        .background_wait_task(
            &host.session,
            &task.exec_request_id,
            &task.execution_generation,
        )
        .await
        .unwrap();
    let desk_diagnose_core::seam::WaitOutcome::UnknownWithIdentity {
        action,
        original_call_id,
    } = outcome
    else {
        panic!("expected the command's identity, got {outcome:?}")
    };
    assert_eq!(
        action,
        desk_diagnose_core::session::ActionIdentity::agent_exec(
            task.id,
            &task.exec_request_id,
            &task.execution_generation,
        )
    );
    assert_eq!(original_call_id, host.call.id);
}

/// The command's device is removed and added again while an active wait
/// polls: the re-added device is a new member, so the wait returns no result
/// that settles afterwards.
#[actix_web::test]
async fn an_active_wait_rechecks_the_device_membership_before_returning_a_result() {
    use desk_agent_data_store::device_roster::replace;
    let _fixture = HOST_FIXTURE.lock().await;
    let (host, mut device) = new_host_with(Parent::Current, foreground_call()).await;
    let tools = host.tools(host.destination.clone());
    let _ = dispatch(&host, &tools, &mut device, duplicate()).await;
    crate::entity::agent_exec_task::Entity::update_many()
        .col_expr(
            crate::entity::agent_exec_task::Column::Status,
            sea_orm::sea_query::Expr::value(crate::agent_exec_store::STATUS_RUNNING),
        )
        .exec(&host.db)
        .await
        .unwrap();
    let task = task_of(&host).await;
    let joined = replace(&host.db, "1", RUN, 0, vec![DEVICE.into()])
        .await
        .unwrap();
    let mut later = host.session.clone();
    later.input_revision += 1;
    later.focus_epoch.input_revision = later.input_revision;
    later.capability_disclosure.focus_input_revision = later.input_revision;
    later
        .bind_agent_input_targets(&[desk_diagnose_core::dynamic_run::AgentInputTarget {
            reference: DEVICE.into(),
            device_id: DEVICE.into(),
            member_generation: joined.members.get(DEVICE).copied(),
        }])
        .unwrap();
    let (outcome, ()) = tokio::join!(
        tools.background_wait_task(&later, &task.exec_request_id, &task.execution_generation),
        async {
            // The wait has admitted the device and polls the running command.
            tokio::time::sleep(std::time::Duration::from_millis(600)).await;
            let removed = replace(&host.db, "1", RUN, joined.revision, vec![])
                .await
                .unwrap();
            replace(&host.db, "1", RUN, removed.revision, vec![DEVICE.into()])
                .await
                .unwrap();
            crate::agent_exec_store::SignalAgentExecStore::new(host.db.clone())
                .finalize(
                    &task.target_connection_id,
                    &task.execution_generation,
                    &EdgeExecDisposition::Executed {
                        outcome: exec_output("finished"),
                    },
                )
                .await
                .unwrap();
        }
    );
    let error = outcome.unwrap_err();
    assert!(error.message.contains("outside"), "{}", error.message);
}

/// The wait's last poll asks the device, and the command's device is removed
/// and added again before the device answers: the terminal answer it brings
/// is not handed to the turn, since the re-added device is a new member.
#[actix_web::test]
async fn a_wait_rechecks_the_device_membership_after_the_device_answers() {
    use desk_agent_data_store::device_roster::replace;
    let _fixture = HOST_FIXTURE.lock().await;
    let (host, mut device) = new_host_with(Parent::Current, foreground_call()).await;
    let tools = host.tools(host.destination.clone());
    let _ = dispatch(&host, &tools, &mut device, duplicate()).await;
    crate::entity::agent_exec_task::Entity::update_many()
        .col_expr(
            crate::entity::agent_exec_task::Column::Status,
            sea_orm::sea_query::Expr::value(crate::agent_exec_store::STATUS_RUNNING),
        )
        .exec(&host.db)
        .await
        .unwrap();
    let task = task_of(&host).await;
    let joined = replace(&host.db, "1", RUN, 0, vec![DEVICE.into()])
        .await
        .unwrap();
    let mut later = host.session.clone();
    later.input_revision += 1;
    later.focus_epoch.input_revision = later.input_revision;
    later.capability_disclosure.focus_input_revision = later.input_revision;
    later
        .bind_agent_input_targets(&[desk_diagnose_core::dynamic_run::AgentInputTarget {
            reference: DEVICE.into(),
            device_id: DEVICE.into(),
            member_generation: joined.members.get(DEVICE).copied(),
        }])
        .unwrap();
    let (outcome, action) = tokio::join!(
        tools.background_wait_task(&later, &task.exec_request_id, &task.execution_generation),
        async {
            // The wait's deadline query reaches the device.
            let frame = receive_device_frame_from(&mut device).await;
            let removed = replace(&host.db, "1", RUN, joined.revision, vec![])
                .await
                .unwrap();
            replace(&host.db, "1", RUN, removed.revision, vec![DEVICE.into()])
                .await
                .unwrap();
            reply_control(
                &host,
                &frame,
                ExecState::Terminal,
                Some(exec_output("finished")),
                None,
            )
            .await
        }
    );
    assert_eq!(action, ExecControlAction::QueryState);
    let error = outcome.unwrap_err();
    assert!(error.message.contains("outside"), "{}", error.message);
}

mod scheduled;
