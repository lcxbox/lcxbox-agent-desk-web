//! Admission and execution of a device action after worker profile and access checks.
use super::*;
use crate::worker::agent::computer_use_broker::ComputerUseBroker;
use desk_ipc_protocol::message::ComputerActionPlanPayload;

pub(super) struct Dispatch<'a> {
    pub computer_use_broker: &'a Arc<ComputerUseBroker>,
    pub shared_settings: &'a Arc<SharedSettings>,
    pub worker_data_dir: Option<&'a std::path::Path>,
    pub file_recovery_quota: &'a QuotaClient,
    pub writer_tx: &'a mpsc::UnboundedSender<WorkerToService>,
    pub action_requeue_tx: &'a mpsc::UnboundedSender<Option<ServiceToWorker>>,
    pub desktop_fence: &'a crate::desktop_interrupt::DesktopFence,
    pub cold_start_waits: &'a mut super::input_window_admission::ColdStartWaits,
}

impl Dispatch<'_> {
    pub(super) async fn start(self, payload: ComputerActionPlanPayload) {
        let Self {
            computer_use_broker,
            shared_settings,
            worker_data_dir,
            file_recovery_quota,
            writer_tx,
            action_requeue_tx,
            cold_start_waits,
            desktop_fence,
        } = self;
        let file_recovery_quota = file_recovery_quota.clone();
        let plan = payload.plan;
        let raw = plan.turn_scope.as_ref().and_then(|s| s.desktop.as_ref());
        let desktop = raw
            .zip(payload.turn_authority.as_deref())
            .map(|(b, a)| crate::desktop_interrupt::scoped(a, b));
        let revoked = raw.is_some() && desktop.as_ref().is_none_or(|b| desktop_fence.revoked(b));
        let reject_reason = plan
            .validate()
            .err()
            .map(|error| format!("invalid Computer Use plan: {error}"))
            .or_else(|| revoked.then(|| "desktop action was revoked".to_string()))
            .or_else(|| {
                (plan.actions.len() != 1
                    && !crate::worker::agent::application_batch::supports(&plan.actions))
                .then(|| "the edge Computer Action broker accepts exactly one action".to_string())
            });
        if let Some(reason) = reject_reason {
            cold_start_waits.discard(&plan.execution_generation);
            let _ = writer_tx.send(WorkerToService::ComputerActionStarted(
                ComputerActionStartedPayload {
                    request_id: payload.request_id.clone(),
                    connection_id: payload.connection_id.clone(),
                    started: ComputerActionStarted {
                        work_id: plan.work_id.clone(),
                        action_request_id: plan.action_request_id.clone(),
                        execution_generation: plan.execution_generation.clone(),
                        disposition: ComputerActionStartDisposition::DefinitelyNotStarted,
                        executor_accepted: false,
                        reason: Some(reason.clone()),
                    },
                },
            ));
            let _ = writer_tx.send(WorkerToService::ComputerActionCompleted(
                ComputerActionCompletedPayload {
                    request_id: payload.request_id,
                    connection_id: payload.connection_id,
                    completed: ComputerActionCompleted {
                        work_id: plan.work_id,
                        action_request_id: plan.action_request_id,
                        execution_generation: plan.execution_generation,
                        result: ComputerActionResultClass::DefinitelyNotStarted,
                        facts: vec![],
                        message: Some(reason),
                        output: None,
                    },
                },
            ));
            return;
        }

        #[cfg(target_os = "linux")]
        let linux_input_control = computer_use_broker.linux_input_control_generation();
        if let Some(completed) =
            crate::worker::agent::application_launch::admitted::replay(worker_data_dir, &plan)
        {
            let _ = writer_tx.send(WorkerToService::ComputerActionCompleted(
                ComputerActionCompletedPayload {
                    request_id: payload.request_id,
                    connection_id: payload.connection_id,
                    completed,
                },
            ));
            return;
        }

        // Every action that uses the input monitor extends
        // its window to the plan's expiry. A cold monitor
        // starts off the loop; the plan re-enters here.
        let monitor_admission = match cold_start_waits.finish(&plan) {
            Some(admission) => admission,
            None => {
                let need =
                    crate::worker::agent::computer_use_writer::plan_input_monitor_need(&plan);
                match computer_use_broker.input_window() {
                    Some(window)
                        if need != crate::worker::agent::computer_use_writer::InputMonitorNeed::None
                            && !window
                                .extend(super::input_window_admission::plan_deadline(&plan)) =>
                    {
                        let requeue_tx = action_requeue_tx.clone();
                        let parked = desk_ipc_protocol::message::ComputerActionPlanPayload {
                            ui_readback: payload.ui_readback,
                            request_id: payload.request_id,
                            connection_id: payload.connection_id,
                            plan: plan.clone(),
                            file_recovery: payload.file_recovery,
                            turn_authority: payload.turn_authority,
                        };
                        cold_start_waits.begin(&plan, need, window, move || {
                            let _ =
                                requeue_tx.send(Some(ServiceToWorker::ComputerActionPlan(parked)));
                        });
                        return;
                    }
                    _ => Ok(()),
                }
            }
        };
        let action_settings = shared_settings.read().await;
        let ceiling = action_settings.computer_use.clone();
        let selected_display = action_settings.desk.video_device_name.clone();
        drop(action_settings);
        let lease = crate::worker::agent::computer_use_writer::WriterLeaseRequest {
            scope: crate::worker::agent::computer_use_writer::scope_for_action(
                &plan.actions[0].action,
                &plan.adapter,
            ),
            work_id: plan.work_id.clone(),
            action_request_id: plan.action_request_id.clone(),
            execution_generation: plan.execution_generation.clone(),
            interactive_session_incarnation: plan.interactive_session_incarnation.clone(),
            approved_actor_id: plan.approved_actor_id.clone(),
            expires_at: desk_utils::datetime::parse_rfc3339(&plan.expires_at)
                .unwrap_or_else(|_| jiff::Timestamp::now() - jiff::SignedDuration::from_secs(1)),
        };
        let admitted = monitor_admission.and_then(|()| {
            super::input_window_admission::admit_unexpired(&plan, jiff::Timestamp::now())
        });
        let action_preflight = if let Err(reason) = admitted {
            Err(reason)
        } else if crate::worker::agent::application_batch::supports(&plan.actions) {
            let broker = computer_use_broker.clone();
            let steps = plan.actions.clone();
            let settings = shared_settings.clone();
            let snapshot = ceiling.clone();
            tokio::task::spawn_blocking(move || {
                if matches!(steps[0].action, ComputerActionKind::BackgroundInput { .. }) {
                    return broker.preflight_application_batch(&steps, &snapshot);
                }
                let expected = snapshot.clone();
                crate::worker::agent::native_ui_identity::run_guarded(
                    move || Ok(broker.preflight_application_batch(&steps, &snapshot)),
                    move || check_ui_policy(&settings, &expected),
                )
                .map_err(|failure| failure.error.message)?
            })
            .await
            .unwrap_or_else(|_| Err("Application preflight interrupted before dispatch".into()))
        } else {
            match &plan.actions[0].action {
                ComputerActionKind::UiInApplication {
                    application,
                    action,
                } => computer_use_broker
                    .require_ui_application(&plan.actions[0].target, application)
                    .and_then(|_| {
                        computer_use_broker.preflight_ui_action(
                            &plan.actions[0].target,
                            action,
                            &ceiling,
                        )
                    })
                    .map_err(|error| error.message),
                ComputerActionKind::BackgroundInput {
                    application,
                    input,
                    geometry,
                } => computer_use_broker
                    .preflight_background_input(
                        &plan.actions[0].target,
                        application,
                        input,
                        geometry.as_ref(),
                        &ceiling,
                    )
                    .map_err(|e| e.message),
                ComputerActionKind::WaylandOutputInput(action) => {
                    #[cfg(target_os = "linux")]
                    {
                        computer_use_broker
                            .preflight_wayland_output(&plan.actions[0].target, action, &ceiling)
                            .map_err(|error| error.message)
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        let _ = action;
                        Err("Wayland output input is unavailable on this platform".into())
                    }
                }
                ComputerActionKind::RawInput(action) => computer_use_broker
                    .preflight_raw_input(
                        &plan.actions[0].target,
                        action,
                        &plan.adapter,
                        &ceiling,
                        &selected_display,
                    )
                    .map_err(|error| error.message),
                // The file workspace is not Computer Use. Each file
                // operation is checked against its approved directory,
                // file version and recovery storage where it runs.
                ComputerActionKind::File(FilePatchAction::MaterializeSkillBundle {
                    bundle_sha256,
                    ..
                }) => {
                    if computer_use_broker.staged_payloads.has_ready(
                        &plan.work_id,
                        &plan.action_request_id,
                        &plan.execution_generation,
                        bundle_sha256,
                    ) {
                        Ok(())
                    } else {
                        Err("staged skill bundle payload is missing or expired".to_string())
                    }
                }
                ComputerActionKind::File(_) | ComputerActionKind::DocumentConversion(_) => Ok(()),
                ComputerActionKind::Browser(request) => {
                    if !ceiling.enabled || !ceiling.browser_semantic {
                        Err(
                            "browser semantic control is disabled by the host-local ceiling"
                                .to_string(),
                        )
                    } else {
                        computer_use_broker
                            .preflight_browser_action(&plan.actions[0].target, request)
                            .map_err(|error| error.to_string())
                    }
                }
                ComputerActionKind::LaunchApplication(binding) => computer_use_broker
                    .preflight_launch(binding, &ceiling)
                    .map_err(|error| error.message),
                ComputerActionKind::Communication(request) => {
                    if !ceiling.communication_handoff_enabled() {
                        Err(
                            "communication handoff is disabled by the host-local ceiling"
                                .to_string(),
                        )
                    } else {
                        computer_use_broker
                            .preflight_outlook_new_handoff(&plan.actions[0].target, request)
                            .map_err(|error| error.message)
                    }
                }
                ComputerActionKind::SpreadsheetLive(_)
                | ComputerActionKind::DocumentLive(_)
                | ComputerActionKind::PresentationLive(_) => {
                    #[cfg(target_os = "macos")]
                    {
                        computer_use_broker
                            .preflight_iwork_action(
                                &plan.actions[0].target,
                                &plan.actions[0].action,
                                &ceiling,
                            )
                            .map_err(|error| error.message)
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        Err("the live document adapter is unavailable on this platform".to_string())
                    }
                }
                ComputerActionKind::SpreadsheetCopy(_)
                | ComputerActionKind::DocumentCopy(_)
                | ComputerActionKind::PresentationCopy(_) => {
                    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                    {
                        crate::worker::agent::office_files::preflight(
                            computer_use_broker,
                            &plan,
                            &ceiling,
                        )
                        .map_err(|error| error.message)
                    }
                    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
                    {
                        Err("office files unavailable on this platform".into())
                    }
                }
            }
        };
        let preflight = action_preflight.and_then(|()| {
            computer_use_broker
                .acquire_desktop_writer(lease, desktop)
                .map(|_| ())
                .map_err(|error| error.message)?;
            #[cfg(target_os = "linux")]
            if let Err(error) = computer_use_broker.bind_linux_input_action(
                linux_input_control,
                &plan,
                payload.turn_authority.as_deref(),
            ) {
                computer_use_broker.release_writer_lease(&plan.execution_generation);
                return Err(error.message);
            }
            Ok(())
        });
        if let Err(reason) = preflight {
            let _ = writer_tx.send(WorkerToService::ComputerActionStarted(
                ComputerActionStartedPayload {
                    request_id: payload.request_id.clone(),
                    connection_id: payload.connection_id.clone(),
                    started: ComputerActionStarted {
                        work_id: plan.work_id.clone(),
                        action_request_id: plan.action_request_id.clone(),
                        execution_generation: plan.execution_generation.clone(),
                        disposition: ComputerActionStartDisposition::DefinitelyNotStarted,
                        executor_accepted: false,
                        reason: Some(reason.clone()),
                    },
                },
            ));
            let _ = writer_tx.send(WorkerToService::ComputerActionCompleted(
                ComputerActionCompletedPayload {
                    request_id: payload.request_id,
                    connection_id: payload.connection_id,
                    completed: ComputerActionCompleted {
                        work_id: plan.work_id,
                        action_request_id: plan.action_request_id,
                        execution_generation: plan.execution_generation,
                        result: ComputerActionResultClass::DefinitelyNotStarted,
                        facts: vec![],
                        message: Some(reason),
                        output: None,
                    },
                },
            ));
            return;
        }

        let _ = writer_tx.send(WorkerToService::ComputerActionStarted(
            ComputerActionStartedPayload {
                request_id: payload.request_id.clone(),
                connection_id: payload.connection_id.clone(),
                started: ComputerActionStarted {
                    work_id: plan.work_id.clone(),
                    action_request_id: plan.action_request_id.clone(),
                    execution_generation: plan.execution_generation.clone(),
                    disposition: ComputerActionStartDisposition::MayHaveStarted,
                    executor_accepted: true,
                    reason: None,
                },
            },
        ));
        let action_data_root = worker_data_dir.map(std::path::Path::to_owned);
        let action_writer = writer_tx.clone();
        let action_broker = computer_use_broker.clone();
        let application_settings = shared_settings.clone();
        tokio::spawn(async move {
            let generation = plan.execution_generation.clone();
            if matches!(
                &plan.actions[0].action,
                ComputerActionKind::LaunchApplication(_)
            ) {
                let completed = crate::worker::agent::application_launch::admitted::run(
                    action_broker,
                    application_settings,
                    action_data_root,
                    plan,
                )
                .await;
                let _ = action_writer.send(WorkerToService::ComputerActionCompleted(
                    ComputerActionCompletedPayload {
                        request_id: payload.request_id,
                        connection_id: payload.connection_id,
                        completed,
                    },
                ));
                return;
            }
            if crate::worker::agent::application_batch::supports(&plan.actions) {
                let steps = plan.actions.clone();
                let broker = action_broker.clone();
                let generation_for_call = generation.clone();
                let result = tokio::task::spawn_blocking(move || {
                    execute_application_batch(
                        steps,
                        broker,
                        generation_for_call,
                        application_settings,
                        payload.ui_readback,
                        #[cfg(target_os = "linux")]
                        linux_input_control,
                    )
                })
                .await;
                action_broker.release_writer_lease(&generation);
                let (class, message) = match result {
                    Ok(Ok(result)) => result,
                    Ok(Err(error)) => (
                        error.result_class(),
                        format!(
                            "Batch native execution stopped: {}. Read current state before replanning.",
                            error.error.message
                        ),
                    ),
                    Err(error) => (
                        ComputerActionResultClass::OutcomeUnknown,
                        format!(
                            "Batch worker interrupted: {error}. Effects may have occurred; remaining steps are not replayed. Read current UI before choosing a new operation."
                        ),
                    ),
                };
                let _ = action_writer.send(WorkerToService::ComputerActionCompleted(
                    ComputerActionCompletedPayload {
                        request_id: payload.request_id,
                        connection_id: payload.connection_id,
                        completed: ComputerActionCompleted {
                            work_id: plan.work_id,
                            action_request_id: plan.action_request_id,
                            execution_generation: generation,
                            result: class,
                            facts: vec![],
                            message: Some(message),
                            output: None,
                        },
                    },
                ));
                return;
            }
            let step = plan
                .actions
                .first()
                .cloned()
                .expect("preflight checked one action");
            #[cfg(target_os = "linux")]
            if matches!(&step.action, ComputerActionKind::WaylandOutputInput(_)) {
                let completed = crate::worker::agent::linux_desktop::output_input::execute(
                    action_broker.clone(),
                    application_settings.clone(),
                    plan,
                    linux_input_control,
                )
                .await;
                let _ = action_writer.send(WorkerToService::ComputerActionCompleted(
                    ComputerActionCompletedPayload {
                        request_id: payload.request_id,
                        connection_id: payload.connection_id,
                        completed,
                    },
                ));
                return;
            }
            if matches!(&step.action, ComputerActionKind::RawInput(_)) {
                let target = step.target.clone();
                let action = step.action.clone();
                let broker = action_broker.clone();
                let generation_for_call = generation.clone();
                let selected_display = selected_display.clone();
                let result = tokio::task::spawn_blocking(
                    move || -> Result<_, desk_agent_protocol::AgentError> {
                        let settings = application_settings.blocking_read();
                        let ceiling = &settings.computer_use;
                        broker.require_writer_lease(&generation_for_call)?;
                        let result = match &action {
                            ComputerActionKind::RawInput(input) => broker.execute_raw_input(
                                &target,
                                input,
                                &plan.adapter,
                                ceiling,
                                &selected_display,
                                &generation_for_call,
                            )?,
                            _ => unreachable!(),
                        };
                        broker.require_writer_lease(&generation_for_call)?;
                        Ok(result)
                    },
                )
                .await
                .map_err(|error| format!("input worker failed to join: {error}"))
                .and_then(|result| result.map_err(|error| error.message));
                action_broker.release_writer_lease(&generation);
                let (class, facts, message) = match result {
            Ok(result) => (
                ComputerActionResultClass::ChangedButUnverified,
                vec![ComputerActionStepFact {
                    index: 0,
                    changed: result.changed,
                    verified: false,
                    summary: result.summary,
                }],
                Some("Input events were dispatched. This is not confirmation of application state; read the target UI or screenshot before deciding completion.".to_string()),
            ),
            Err(reason) => (
                ComputerActionResultClass::OutcomeUnknown,
                vec![],
                Some(reason),
            ),
        };
                let _ = action_writer.send(WorkerToService::ComputerActionCompleted(
                    ComputerActionCompletedPayload {
                        request_id: payload.request_id,
                        connection_id: payload.connection_id,
                        completed: ComputerActionCompleted {
                            work_id: plan.work_id,
                            action_request_id: plan.action_request_id,
                            execution_generation: generation,
                            result: class,
                            facts,
                            message,
                            output: None,
                        },
                    },
                ));
                return;
            }
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            if desk_agent_protocol::computer_use::office_batch::is_pptx(&plan.adapter)
                || desk_agent_protocol::computer_use::office_batch::is_docx(&plan.adapter)
                || desk_agent_protocol::computer_use::office_batch::is_xlsx(&plan.adapter)
            {
                let completed = crate::worker::agent::office_files::execute_admitted(
                    action_broker.clone(),
                    plan.clone(),
                    ceiling.clone(),
                )
                .await;
                let _ = action_writer.send(WorkerToService::ComputerActionCompleted(
                    ComputerActionCompletedPayload {
                        request_id: payload.request_id,
                        connection_id: payload.connection_id,
                        completed,
                    },
                ));
                return;
            }
            if matches!(
                &step.action,
                ComputerActionKind::SpreadsheetLive(_)
                    | ComputerActionKind::DocumentLive(_)
                    | ComputerActionKind::PresentationLive(_)
                    | ComputerActionKind::SpreadsheetCopy(_)
                    | ComputerActionKind::DocumentCopy(_)
                    | ComputerActionKind::PresentationCopy(_)
            ) {
                #[cfg(target_os = "macos")]
                let result = {
                    let target = step.target.clone();
                    let action = step.action.clone();
                    let broker = action_broker.clone();
                    let generation_for_call = generation.clone();
                    let ceiling = ceiling.clone();
                    tokio::task::spawn_blocking(
                        move || -> Result<_, desk_agent_protocol::AgentError> {
                            broker.require_writer_lease(&generation_for_call)?;
                            // Recheck the lease right before the native
                            // write as well: user input between target
                            // verification and the write must stop it.
                            let result =
                                broker.execute_iwork_action(&target, &action, &ceiling, &|| {
                                    broker
                                        .require_writer_lease(&generation_for_call)
                                        .map(|_| ())
                                })?;
                            broker.require_writer_lease(&generation_for_call)?;
                            Ok(result)
                        },
                    )
                    .await
                    .map_err(|error| {
                        format!("iWork semantic action worker failed to join: {error}")
                    })
                    .and_then(|result| result.map_err(|error| error.message))
                };
                #[cfg(not(target_os = "macos"))]
                let result: Result<
                    crate::worker::agent::computer_use_broker::SemanticActionResult,
                    String,
                > = Err("the live document adapter is unavailable on this platform".into());
                action_broker.release_writer_lease(&generation);
                let (class, facts, message, output) = match result {
                    Ok(result) => (
                        if result.verified {
                            ComputerActionResultClass::Verified
                        } else {
                            ComputerActionResultClass::ChangedButUnverified
                        },
                        vec![ComputerActionStepFact {
                            index: 0,
                            changed: result.changed,
                            verified: result.verified,
                            summary: result.summary,
                        }],
                        Some(if result.verified {
                            "iWork action completed with exact semantic read-back".to_string()
                        } else {
                            "iWork changed the document but exact semantic read-back was unavailable".to_string()
                        }),
                        result.output,
                    ),
                    Err(reason) => (
                        ComputerActionResultClass::OutcomeUnknown,
                        vec![],
                        Some(reason),
                        None,
                    ),
                };
                let _ = action_writer.send(WorkerToService::ComputerActionCompleted(
                    ComputerActionCompletedPayload {
                        request_id: payload.request_id,
                        connection_id: payload.connection_id,
                        completed: ComputerActionCompleted {
                            work_id: plan.work_id,
                            action_request_id: plan.action_request_id,
                            execution_generation: generation,
                            result: class,
                            facts,
                            message,
                            output,
                        },
                    },
                ));
                return;
            }
            if let ComputerActionKind::Browser(request) = &step.action {
                let mut mutation_may_have_started = matches!(
                    &request.action,
                    BrowserAction::OpenPage { .. }
                        | BrowserAction::NavigatePage { .. }
                        | BrowserAction::FillForm { .. }
                        | BrowserAction::UploadFile { .. }
                        | BrowserAction::ActivateElement { .. }
                );
                let lease_valid = action_broker
                    .require_writer_lease(&generation)
                    .map_err(|error| error.message);
                let result = match lease_valid {
                    Ok(_) => match action_broker
                        .execute_browser_action(&step.target, request, &generation)
                        .await
                        .map_err(|error| {
                            mutation_may_have_started &= error.may_have_started();
                            error.model_message().to_string()
                        }) {
                        Ok(result) => action_broker
                            .require_writer_lease(&generation)
                            .map(|_| result)
                            .map_err(|error| error.message),
                        Err(reason) => Err(reason),
                    },
                    Err(reason) => {
                        mutation_may_have_started = false;
                        Err(reason)
                    }
                };
                action_broker.release_writer_lease(&generation);
                let (class, facts, message, output) = match result {
                    Ok(result) => {
                        let (class, changed, verified, summary, message) = (
                            ComputerActionResultClass::Verified,
                            mutation_may_have_started,
                            true,
                            if mutation_may_have_started {
                                "browser action completed with bounded semantic read-back"
                            } else {
                                "browser observation completed with bounded semantic projection"
                            },
                            "browser adapter returned a typed, page-bound result",
                        );
                        (
                            class,
                            vec![ComputerActionStepFact {
                                index: 0,
                                changed,
                                verified,
                                summary: summary.into(),
                            }],
                            Some(message.into()),
                            Some(ComputerActionOutput::Browser(result)),
                        )
                    }
                    Err(reason) => (
                        if mutation_may_have_started {
                            ComputerActionResultClass::OutcomeUnknown
                        } else {
                            ComputerActionResultClass::Failed
                        },
                        vec![],
                        Some(reason),
                        None,
                    ),
                };
                let _ = action_writer.send(WorkerToService::ComputerActionCompleted(
                    ComputerActionCompletedPayload {
                        request_id: payload.request_id,
                        connection_id: payload.connection_id,
                        completed: ComputerActionCompleted {
                            work_id: plan.work_id,
                            action_request_id: plan.action_request_id,
                            execution_generation: generation,
                            result: class,
                            facts,
                            message,
                            output,
                        },
                    },
                ));
                return;
            }
            if let ComputerActionKind::Communication(request) = &step.action {
                let lease_valid = action_broker
                    .require_writer_lease(&generation)
                    .map_err(|error| error.message);
                let result = match lease_valid {
                    Ok(_) => action_broker
                        .execute_outlook_new_handoff(&step.target, request)
                        .map_err(|error| error.message),
                    Err(reason) => Err(reason),
                };
                action_broker.release_writer_lease(&generation);
                let (class, facts, message, output) = match result {
            Ok(handoff) => (
                ComputerActionResultClass::ChangedButUnverified,
                vec![ComputerActionStepFact {
                    index: 0,
                    changed: true,
                    verified: false,
                    summary: "Outlook (new) accepted a bounded mailto compose handoff; fields were not semantically read back and the user must review and send manually".into(),
                }],
                Some("HandedOffToUser: Outlook (new) compose was opened without AI send authority".into()),
                Some(ComputerActionOutput::CommunicationHandoff(handoff)),
            ),
            Err(reason) => (
                ComputerActionResultClass::OutcomeUnknown,
                vec![],
                Some(reason),
                None,
            ),
        };
                let _ = action_writer.send(WorkerToService::ComputerActionCompleted(
                    ComputerActionCompletedPayload {
                        request_id: payload.request_id,
                        connection_id: payload.connection_id,
                        completed: ComputerActionCompleted {
                            work_id: plan.work_id,
                            action_request_id: plan.action_request_id,
                            execution_generation: generation,
                            result: class,
                            facts,
                            message,
                            output,
                        },
                    },
                ));
                return;
            }
            if let ComputerActionKind::DocumentConversion(action) = step.action.clone() {
                let broker = action_broker.clone();
                let generation_for_call = generation.clone();
                let receipt = match crate::worker::agent::document_conversion::acquire_slot().await {
            Ok(permit) => {
                crate::worker::agent::computer_use_writer::spawn_writer_task(
                    broker.clone(),
                    generation.clone(),
                    move || {
                        let _permit = permit;
                        crate::worker::agent::document_conversion::convert_and_publish(
                            &action,
                            || broker.require_writer_lease(&generation_for_call).map(|_| ()),
                        )
                    },
                )
                .await
                .unwrap_or_else(|error| {
                    (
                        ComputerActionResultClass::OutcomeUnknown,
                        vec![],
                        Some(format!("document conversion worker failed to join: {error}; inspect the destination before retrying")),
                        None,
                    )
                })
            }
            Err(error) => (
                ComputerActionResultClass::Failed,
                vec![],
                Some(error.message),
                None,
            ),
        };
                action_broker.release_writer_lease(&generation);
                let (result, facts, message, output) = receipt;
                let _ = action_writer.send(WorkerToService::ComputerActionCompleted(
                    ComputerActionCompletedPayload {
                        request_id: payload.request_id,
                        connection_id: payload.connection_id,
                        completed: ComputerActionCompleted {
                            work_id: plan.work_id,
                            action_request_id: plan.action_request_id,
                            execution_generation: generation,
                            result,
                            facts,
                            message,
                            output,
                        },
                    },
                ));
                return;
            }
            if matches!(
                step.action,
                ComputerActionKind::File(FilePatchAction::RestoreChanges { .. })
            ) {
                let recovery = crate::worker::exec_snapshot::ActionRecovery {
                    binding: payload.file_recovery.clone(),
                    data_root: action_data_root.clone(),
                    quota: file_recovery_quota.clone(),
                    device: plan.device_id.clone(),
                    owner: plan.approved_actor_id.clone(),
                    operation_id: format!("{}:{}", plan.work_id, plan.action_request_id),
                    generation: generation.clone(),
                };
                let target = step.target.clone();
                let ComputerActionKind::File(action) = step.action.clone() else {
                    unreachable!()
                };
                let broker = action_broker.clone();
                let generation_for_call = generation.clone();
                let result = crate::worker::agent::computer_use_writer::spawn_writer_task(
                    broker.clone(),
                    generation.clone(),
                    move || {
                        broker.require_writer_lease(&generation_for_call)?;
                        crate::worker::exec_snapshot::restore_changes(
                            recovery,
                            &target,
                            &action,
                            || {
                                broker
                                    .require_writer_lease(&generation_for_call)
                                    .map(|_| ())
                            },
                        )
                    },
                )
                .await;
                let (class, facts, message, output) = match result {
            Ok(Ok(output)) => {
                let summary = crate::worker::exec_snapshot::restore_summary(&output);
                let verified = output.verified();
                let changed = output.file_changes.snapshot == desk_agent_protocol::exec::ExecSnapshotOutcome::Taken;
                (
                    if verified { ComputerActionResultClass::Verified } else { ComputerActionResultClass::OutcomeUnknown },
                    vec![ComputerActionStepFact { index: 0, changed, verified, summary: summary.clone() }],
                    Some(summary), Some(ComputerActionOutput::RestoreChanges(output)),
                )
            }
            Ok(Err(error)) => (ComputerActionResultClass::Failed, vec![], Some(error.message), None),
            Err(_) => (ComputerActionResultClass::OutcomeUnknown, vec![], Some("Restore worker ended without a verified receipt; do not retry automatically".into()), None),
        };
                let _ = action_writer.send(WorkerToService::ComputerActionCompleted(
                    ComputerActionCompletedPayload {
                        request_id: payload.request_id,
                        connection_id: payload.connection_id,
                        completed: ComputerActionCompleted {
                            work_id: plan.work_id,
                            action_request_id: plan.action_request_id,
                            execution_generation: generation,
                            result: class,
                            facts,
                            message,
                            output,
                        },
                    },
                ));
                return;
            }
            if desk_diagnose_core::provider_preflight::text_file::is_text_mutation(&step.action) {
                let quota = file_recovery_quota.clone();
                let recovery_binding = (
                    payload.file_recovery.clone(),
                    action_data_root.clone(),
                    plan.device_id.clone(),
                    plan.approved_actor_id.clone(),
                    format!("{}:{}", plan.work_id, plan.action_request_id),
                    generation.clone(),
                );
                let target = step.target.clone();
                let ComputerActionKind::File(action) = step.action.clone() else {
                    unreachable!()
                };
                let broker = action_broker.clone();
                let generation_for_call = generation.clone();
                let result = crate::worker::agent::computer_use_writer::spawn_writer_task(
            broker.clone(), generation.clone(), move || {
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            {
                broker.require_writer_lease(&generation_for_call)?;
                let (binding, data_root, device, owner, operation_id, generation) = recovery_binding;
                let (Some(binding), Some(data_root)) = (binding, data_root) else {
                    return Err(desk_agent_protocol::AgentError {
                        kind: desk_agent_protocol::AgentErrorKind::PermissionDenied,
                        message: "Trusted conversation backup context is unavailable; file was not changed".into(),
                        retryable: false, safe_for_model: true, error_code: None,
                    });
                };
                let os_user = crate::file_recovery_service::platform_user::current().map_err(|_| desk_agent_protocol::AgentError {
                    kind: desk_agent_protocol::AgentErrorKind::PermissionDenied,
                    message: "Backup execution user is unavailable; file was not changed".into(),
                    retryable: false, safe_for_model: true, error_code: None,
                })?;
                if binding.os_user != os_user {
                    return Err(desk_agent_protocol::AgentError {
                        kind: desk_agent_protocol::AgentErrorKind::PermissionDenied,
                        message: "Backup execution user changed after registration; file was not changed".into(),
                        retryable: false, safe_for_model: true, error_code: None,
                    });
                }
                let recovery_context = crate::worker::agent::file_reference_store::text_mutation::RecoveryContext {
        input_seq:binding.snapshot_input.as_ref().map(|input|input.seq),
                    #[cfg(test)]
                    _test_data: None,
                    execution_epoch: binding.execution_epoch,
                    data_root, quota: Some(quota), scope: desk_file_recovery::Scope {
                        authority: binding.authority, device, owner,
                        os_user,
                    }, conversation_id: binding.conversation_id, operation_id, generation,
                };
                crate::worker::agent::file_reference_store::text_mutation::execute(
                    &target, &action, &recovery_context,
                    || broker.require_writer_lease(&generation_for_call).map(|_| ()),
                )
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
            {
                let _ = (target, action, broker, generation_for_call, recovery_binding);
                Err::<(desk_agent_protocol::computer_use::TextFileMutationOutput, &'static str), _>(desk_agent_protocol::AgentError {
                    kind: desk_agent_protocol::AgentErrorKind::UnsupportedCapability,
                    message: "Native text mutation is not implemented on this platform".into(),
                    retryable: false, safe_for_model: true, error_code: None,
                })
            }
        }).await;
                let (class, facts, message, output) = match result {
            Ok(Ok((output, message))) => (
                if output.verified { ComputerActionResultClass::Verified } else { ComputerActionResultClass::OutcomeUnknown },
                vec![ComputerActionStepFact { index: 0, changed: true, verified: output.verified, summary: message.into() }],
                Some(message.into()), Some(ComputerActionOutput::TextFileMutation(output)),
            ),
            Ok(Err(error)) => (
                if error.kind == desk_agent_protocol::AgentErrorKind::VersionConflict { ComputerActionResultClass::VersionConflict } else { ComputerActionResultClass::Failed },
                vec![], Some(error.message), None,
            ),
            Err(_) => (ComputerActionResultClass::OutcomeUnknown, vec![], Some("Text worker ended without a verified receipt; do not retry automatically".into()), None),
        };
                let _ = action_writer.send(WorkerToService::ComputerActionCompleted(
                    ComputerActionCompletedPayload {
                        request_id: payload.request_id,
                        connection_id: payload.connection_id,
                        completed: ComputerActionCompleted {
                            work_id: plan.work_id,
                            action_request_id: plan.action_request_id,
                            execution_generation: generation,
                            result: class,
                            facts,
                            message,
                            output,
                        },
                    },
                ));
                return;
            }
            if let ComputerActionKind::File(FilePatchAction::CreateWorkDirectory {
                parent_path,
                name,
            }) = &step.action
            {
                let parent = parent_path.clone();
                let name = name.clone();
                let target = step.target.clone();
                let broker = action_broker.clone();
                let current = generation.clone();
                let created = crate::worker::agent::computer_use_writer::spawn_writer_task(
                    broker.clone(),
                    generation.clone(),
                    move || {
                        crate::worker::agent::file_reference_store::work_directory::create(
                            &target,
                            &parent,
                            &name,
                            action_data_root,
                            || broker.require_writer_lease(&current).map(|_| ()),
                        )
                    },
                )
                .await;
                let (result, facts, message, output) = created.unwrap_or_else(|_| {
                    (
                        ComputerActionResultClass::OutcomeUnknown,
                        vec![],
                        Some("Directory worker ended without a verified receipt".into()),
                        None,
                    )
                });
                let _ = action_writer.send(WorkerToService::ComputerActionCompleted(
                    ComputerActionCompletedPayload {
                        request_id: payload.request_id,
                        connection_id: payload.connection_id,
                        completed: ComputerActionCompleted {
                            work_id: plan.work_id,
                            action_request_id: plan.action_request_id,
                            execution_generation: generation,
                            result,
                            facts,
                            message,
                            output,
                        },
                    },
                ));
                return;
            }
            if let ComputerActionKind::File(FilePatchAction::CreateTextArtifact {
                file_name,
                content_utf8,
            }) = &step.action
            {
                let recovery = crate::worker::exec_snapshot::ActionRecovery {
                    binding: payload.file_recovery.clone(),
                    data_root: action_data_root.clone(),
                    quota: file_recovery_quota.clone(),
                    device: plan.device_id.clone(),
                    owner: plan.approved_actor_id.clone(),
                    operation_id: format!("{}:{}", plan.work_id, plan.action_request_id),
                    generation: generation.clone(),
                };
                let target = step.target.clone();
                let name = file_name.clone();
                let content = content_utf8.clone();
                let broker = action_broker.clone();
                let generation_for_call = generation.clone();
                let created = crate::worker::agent::computer_use_writer::spawn_writer_task(broker.clone(), generation.clone(), move || {
            #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
            {
                let context = recovery.context()?;
                crate::worker::agent::file_reference_store::publication::create_recoverable(&target, &name, &content, &context, || broker.require_writer_lease(&generation_for_call).map(|_| ()))
            }
            #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
            { let _ = (recovery, target, name, content, broker, generation_for_call);
              Err(crate::worker::agent::file_reference_store::publication::Failure { class: ComputerActionResultClass::Failed, message: "Recoverable text creation is unavailable on this platform".into() }) }
        }).await;
                let (result, facts, message, output) = match created {
                    Ok(Ok(receipt)) => receipt,
                    Ok(Err(failure)) => (failure.class, vec![], Some(failure.message), None),
                    Err(_) => (
                        ComputerActionResultClass::OutcomeUnknown,
                        vec![],
                        Some("Creation worker ended without a verified receipt".into()),
                        None,
                    ),
                };
                let _ = action_writer.send(WorkerToService::ComputerActionCompleted(
                    ComputerActionCompletedPayload {
                        request_id: payload.request_id,
                        connection_id: payload.connection_id,
                        completed: ComputerActionCompleted {
                            work_id: plan.work_id,
                            action_request_id: plan.action_request_id,
                            execution_generation: generation,
                            result,
                            facts,
                            message,
                            output,
                        },
                    },
                ));
                return;
            }
            if let ComputerActionKind::File(FilePatchAction::MaterializeSkillBundle {
                skill_name,
                version,
                bundle_sha256,
                file_count,
                asset_count,
                total_bytes,
                ..
            }) = &step.action
            {
                let Some(staged_bytes) = action_broker.staged_payloads.take_ready(
                    &plan.work_id,
                    &plan.action_request_id,
                    &generation,
                    bundle_sha256,
                ) else {
                    action_broker.release_writer_lease(&generation);
                    let _ = action_writer.send(WorkerToService::ComputerActionCompleted(
                        ComputerActionCompletedPayload {
                            request_id: payload.request_id,
                            connection_id: payload.connection_id,
                            completed: ComputerActionCompleted {
                                work_id: plan.work_id,
                                action_request_id: plan.action_request_id,
                                execution_generation: generation,
                                result: ComputerActionResultClass::DefinitelyNotStarted,
                                facts: vec![],
                                message: Some(
                                    "staged skill bundle payload is missing or expired".into(),
                                ),
                                output: None,
                            },
                        },
                    ));
                    return;
                };
                let target = step.target.clone();
                let skill_name = skill_name.clone();
                let version = *version;
                let expected_sha = bundle_sha256.clone();
                let expected_files = *file_count;
                let expected_assets = *asset_count;
                let expected_bytes = *total_bytes;
                let broker = action_broker.clone();
                let generation_for_call = generation.clone();
                let materialized = crate::worker::agent::computer_use_writer::spawn_writer_task(
                    broker.clone(),
                    generation.clone(),
                    move || {
                        broker.require_writer_lease(&generation_for_call)?;
                        Ok::<_, crate::worker::agent::file_reference_store::publication::Failure>(
                            crate::worker::agent::file_reference_store::skill_bundle::materialize(
                                &target,
                                &skill_name,
                                version,
                                &expected_sha,
                                expected_files,
                                expected_assets,
                                expected_bytes,
                                &staged_bytes,
                            ),
                        )
                    },
                )
                .await;
                action_broker.release_writer_lease(&generation);
                let (result, facts, message, output) = match materialized {
                    Ok(Ok(receipt)) => receipt,
                    Ok(Err(failure)) => (failure.class, vec![], Some(failure.message), None),
                    Err(_) => (
                        ComputerActionResultClass::OutcomeUnknown,
                        vec![],
                        Some("Materialization worker ended without a verified receipt".into()),
                        None,
                    ),
                };
                let _ = action_writer.send(WorkerToService::ComputerActionCompleted(
                    ComputerActionCompletedPayload {
                        request_id: payload.request_id,
                        connection_id: payload.connection_id,
                        completed: ComputerActionCompleted {
                            work_id: plan.work_id,
                            action_request_id: plan.action_request_id,
                            execution_generation: generation,
                            result,
                            facts,
                            message,
                            output,
                        },
                    },
                ));
                return;
            }
            let result = match step.action {
        ComputerActionKind::File(
            FilePatchAction::CreateSpreadsheetArtifact {
                source,
                file_name,
            },
        ) => {
            let target = step.target;
            let broker = action_broker.clone();
            let generation_for_call = generation.clone();
            crate::worker::agent::computer_use_writer::spawn_writer_task(broker.clone(), generation.clone(), move || {
                broker.require_writer_lease(&generation_for_call)?;
                if !file_name.to_ascii_lowercase().ends_with(".xlsx") {
                    return Err(desk_agent_protocol::AgentError {
                        kind: desk_agent_protocol::AgentErrorKind::InvalidInput,
                        message: "spreadsheet artifact name must end in .xlsx".into(),
                        retryable: false,
                        safe_for_model: true,
                        error_code: None,
                    }.into());
                }
                let bytes = crate::worker::agent::spreadsheet_file::materialize_xlsx(&source)?;
                broker.require_writer_lease(&generation_for_call)?;
                crate::worker::agent::file_reference_store::publication::create_binary_artifact(
                    &target,
                    &file_name,
                    &bytes,
                )
            })
            .await
            .map_err(|error| crate::worker::agent::file_reference_store::publication::Failure::unknown(format!("spreadsheet artifact worker failed to join: {error}")))
            .flatten()
            .map(|artifact| (artifact, "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"))
        }
        ComputerActionKind::File(
            FilePatchAction::CreateSpreadsheetFormulaArtifact {
                source,
                file_name,
                target_cell,
                formula,
                locale,
                formula_policy_digest_sha256,
            },
        ) => {
            let target = step.target;
            let broker = action_broker.clone();
            let generation_for_call = generation.clone();
            crate::worker::agent::computer_use_writer::spawn_writer_task(broker.clone(), generation.clone(), move || {
                broker.require_writer_lease(&generation_for_call)?;
                if !file_name.to_ascii_lowercase().ends_with(".xlsx") {
                    return Err(desk_agent_protocol::AgentError {
                        kind: desk_agent_protocol::AgentErrorKind::InvalidInput,
                        message: "spreadsheet formula artifact name must end in .xlsx".into(),
                        retryable: false,
                        safe_for_model: true,
                        error_code: None,
                    }.into());
                }
                let bytes = crate::worker::agent::spreadsheet_file::materialize_formula_xlsx(
                    &source,
                    &target_cell,
                    &formula,
                    &locale,
                    &formula_policy_digest_sha256,
                )?;
                broker.require_writer_lease(&generation_for_call)?;
                crate::worker::agent::file_reference_store::publication::create_binary_artifact(
                    &target,
                    &file_name,
                    &bytes,
                )
            })
            .await
            .map_err(|error| crate::worker::agent::file_reference_store::publication::Failure::unknown(format!("spreadsheet formula artifact worker failed to join: {error}")))
            .flatten()
            .map(|artifact| (artifact, "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"))
        }
        ComputerActionKind::File(
            FilePatchAction::CreateWordReportArtifact {
                source,
                file_name,
                title,
                web_sources,
            },
        ) => {
            let target = step.target;
            let broker = action_broker.clone();
            let generation_for_call = generation.clone();
            crate::worker::agent::computer_use_writer::spawn_writer_task(broker.clone(), generation.clone(), move || {
                broker.require_writer_lease(&generation_for_call)?;
                if !file_name.to_ascii_lowercase().ends_with(".docx") {
                    return Err(desk_agent_protocol::AgentError {
                        kind: desk_agent_protocol::AgentErrorKind::InvalidInput,
                        message: "Word report artifact name must end in .docx".into(),
                        retryable: false,
                        safe_for_model: true,
                        error_code: None,
                    }.into());
                }
                let bytes = crate::worker::agent::spreadsheet_file::materialize_docx(
                    &source,
                    &title,
                    &web_sources,
                )?;
                broker.require_writer_lease(&generation_for_call)?;
                crate::worker::agent::file_reference_store::publication::create_binary_artifact(
                    &target,
                    &file_name,
                    &bytes,
                )
            })
            .await
            .map_err(|error| crate::worker::agent::file_reference_store::publication::Failure::unknown(format!("Word report artifact worker failed to join: {error}")))
            .flatten()
            .map(|artifact| (artifact, "application/vnd.openxmlformats-officedocument.wordprocessingml.document"))
        }
        ComputerActionKind::File(
            FilePatchAction::CreateLocalCommunicationDraftArtifact {
                file_name,
                draft,
            },
        ) => {
            let target = step.target;
            let broker = action_broker.clone();
            let generation_for_call = generation.clone();
            crate::worker::agent::computer_use_writer::spawn_writer_task(broker.clone(), generation.clone(), move || {
                broker.require_writer_lease(&generation_for_call)?;
                if !file_name
                    .to_ascii_lowercase()
                    .ends_with(".draft.txt")
                {
                    return Err(desk_agent_protocol::AgentError {
                        kind: desk_agent_protocol::AgentErrorKind::InvalidInput,
                        message: "local communication draft name must end in .draft.txt".into(),
                        retryable: false,
                        safe_for_model: true,
                        error_code: None,
                    }.into());
                }
                let bytes = desk_diagnose_core::communication::render_local_draft_text(&draft)
                    .map_err(|error| desk_agent_protocol::AgentError {
                        kind: desk_agent_protocol::AgentErrorKind::InvalidInput,
                        message: format!("invalid local communication draft: {error}"),
                        retryable: false,
                        safe_for_model: true,
                        error_code: None,
                    })?;
                broker.require_writer_lease(&generation_for_call)?;
                crate::worker::agent::file_reference_store::publication::create_binary_artifact(
                    &target,
                    &file_name,
                    &bytes,
                )
            })
            .await
            .map_err(|error| crate::worker::agent::file_reference_store::publication::Failure::unknown(format!("local communication draft worker failed to join: {error}")))
            .flatten()
            .map(|artifact| (artifact, "text/plain;charset=utf-8"))
        }
        _ => Err("only create-new text, local communication draft, retained-preview XLSX/formula-XLSX, and retained-preview DOCX artifacts are enabled in this slice".to_string().into()),
    };
            action_broker.release_writer_lease(&generation);
            let (class, facts, message, output) =
                crate::worker::agent::file_reference_store::publication::receipt(result);
            let _ = action_writer.send(WorkerToService::ComputerActionCompleted(
                ComputerActionCompletedPayload {
                    request_id: payload.request_id,
                    connection_id: payload.connection_id,
                    completed: ComputerActionCompleted {
                        work_id: plan.work_id,
                        action_request_id: plan.action_request_id,
                        execution_generation: generation,
                        result: class,
                        facts,
                        message,
                        output,
                    },
                },
            ));
        });
    }
}

fn execute_application_batch(
    steps: Vec<desk_agent_protocol::computer_use::ComputerActionStep>,
    broker: Arc<ComputerUseBroker>,
    generation_for_call: String,
    application_settings: Arc<SharedSettings>,
    tuning: desk_ipc_protocol::message::UiReadbackTuning,
    #[cfg(target_os = "linux")] linux_input_control: Option<u64>,
) -> Result<
    (ComputerActionResultClass, String),
    crate::worker::agent::native_ui_identity::NativeExecutionError,
> {
    let background = matches!(&steps[0].action, ComputerActionKind::BackgroundInput { .. });
    use crate::worker::agent::{
        application_batch::{self, StepReceipt},
        native_ui_identity,
        ui_readback::ReadbackBudget,
    };
    let guard_broker = broker.clone();
    let guard_generation = generation_for_call.clone();
    let guard_settings = application_settings.clone();
    let guard_ceiling = application_settings.blocking_read().computer_use.clone();
    let run = move || {
        let mut budget = ReadbackBudget::new(tuning);
        Ok(application_batch::execute(&steps, |step| {
            let ceiling = application_settings.blocking_read().computer_use.clone();
            broker
                .require_writer_lease(&generation_for_call)
                .map_err(|e| (e, false))?;
            let receipt = match &step.action {
                ComputerActionKind::UiInApplication {
                    application,
                    action,
                } => {
                    native_ui_identity::check_mutation().map_err(|e| (e, false))?;
                    broker
                        .require_ui_application(&step.target, application)
                        .map_err(|e| (e, false))?;
                    let check = broker.execute_ui_action_with_effect(
                        &step.target,
                        action,
                        &ceiling,
                        &mut budget,
                    )?;
                    let submitted = check
                        != Some(
                            desk_diagnose_core::application_batch::UiCheckState::AlreadySatisfied,
                        );
                    native_ui_identity::check_mutation().map_err(|e| (e, submitted))?;
                    check.map(StepReceipt::Check)
                }
                ComputerActionKind::BackgroundInput {
                    application,
                    input,
                    geometry,
                } => {
                    let scroll = broker.execute_background_input_with_effect(
                        &step.target,
                        application,
                        input,
                        geometry.as_ref(),
                        &ceiling,
                        &generation_for_call,
                    )?;
                    broker
                        .require_writer_lease(&generation_for_call)
                        .map_err(|e| (e, true))?;
                    scroll.map(StepReceipt::Scroll)
                }
                _ => unreachable!(),
            };
            Ok(receipt)
        }))
    };
    if background {
        run().map_err(native_ui_identity::NativeExecutionError::maybe_started)
    } else {
        native_ui_identity::run_guarded(run, move || {
            guard_broker.require_writer_lease(&guard_generation)?;
            #[cfg(target_os = "linux")]
            guard_broker.require_linux_input_control(linux_input_control)?;
            check_ui_policy(&guard_settings, &guard_ceiling)
        })
    }
}

// AT-SPI invokes this synchronous guard inside its current-thread Tokio runtime.
fn check_ui_policy(
    settings: &SharedSettings,
    expected: &crate::model::settings::ComputerUseSettings,
) -> Result<(), desk_agent_protocol::AgentError> {
    use desk_agent_protocol::{AgentError, AgentErrorKind};
    let denied = |message: &str| AgentError {
        kind: AgentErrorKind::PermissionDenied,
        message: message.into(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    };
    let current = settings.try_read().map_err(|_| {
        denied("Cannot verify the current desktop policy while it is being updated")
    })?;
    if &current.computer_use != expected {
        return Err(denied("The local desktop policy changed during the action"));
    }
    Ok(())
}

#[cfg(test)]
mod readback_guard_tests {
    use super::*;
    use crate::worker::agent::native_ui_identity::{check_mutation, run_guarded};

    #[test]
    fn native_guard_handles_async_readback_contention_and_revocation() {
        let settings = Arc::new(SharedSettings::from(Settings::default()));
        let expected = settings.blocking_read().computer_use.clone();
        let guard = settings.clone();
        run_guarded(
            move || {
                tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap()
                    .block_on(async move {
                        check_mutation()?;
                        let mut lock = settings.write().await;
                        assert!(
                            check_mutation()
                                .unwrap_err()
                                .message
                                .contains("being updated")
                        );
                        lock.computer_use.observe = !lock.computer_use.observe;
                        drop(lock);
                        assert!(check_mutation().unwrap_err().message.contains("changed"));
                        Ok(())
                    })
            },
            move || check_ui_policy(&guard, &expected),
        )
        .unwrap();
    }
}
