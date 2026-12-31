//! Admit and dispatch one worker message through the host's live routes.

use super::*;
use crate::daemon::worker_manager::{WorkerIncarnation, WorkerMessage};
use desk_ipc_protocol::message::{SessionKey, WorkerKey};
use std::collections::HashMap;

#[derive(Default)]
pub(in crate::daemon) struct WorkerOutputState {
    capability_incarnations: HashMap<WorkerKey, WorkerIncarnation>,
    unkeyed_capability_incarnation: Option<WorkerIncarnation>,
    pushed_capabilities: HashMap<SessionKey, serde_json::Value>,
}

pub(in crate::daemon) async fn handle_worker_message(
    router_ctx: &RouterContext,
    exec_pty_carriers: &crate::daemon::exec_pty_carrier::ExecPtyCarrierRegistry,
    state: &mut WorkerOutputState,
    worker_message: WorkerMessage,
) {
    let worker_mgr = &router_ctx.worker_mgr;
    let pc_registry = &router_ctx.pc_registry;
    let virtual_display = &router_ctx.virtual_display;
    // Every IPC message — heartbeat, signaling, desktop change —
    // counts as a sign of life for the watchdog. Updating before
    // the match keeps the bookkeeping in one place and avoids the
    // watchdog firing on a worker that's actively talking but
    // hasn't happened to send a Heartbeat in the last interval.
    //
    // It counts for the worker that sent it, though, and only while that
    // worker is still the one running. Replacing a worker does not silence
    // it: what it had already queued arrives afterwards, and every handler
    // below assumes it is hearing from the worker in charge. A desktop
    // switch, a crash restart or a remote-access recycle would otherwise
    // let the outgoing worker overwrite its successor's capability
    // snapshot, order the successor replaced in turn, or stand in for the
    // successor's heartbeat while the successor has never spoken. When a
    // worker goes, everything it was doing goes with it — the daemon has
    // already cleared its capabilities and dropped its activity — so there
    // is nothing left for its backlog to say.
    if !worker_mgr
        .note_message_from(
            worker_message.worker_key.as_ref(),
            worker_message.incarnation,
        )
        .await
    {
        debug!(
            "[SignalingProxy] dropping a message from worker {} — it has been replaced",
            worker_message.incarnation
        );
        return;
    }

    let resident_worker_key = worker_message.worker_key.clone();
    let worker_incarnation = worker_message.incarnation;
    let requester_route = if let Some((id, kind, error)) =
        resident_output::requester_reply(&worker_message.message)
    {
        let Some(route) = worker_mgr.reply_routes().for_worker_reply(
            id,
            kind,
            error,
            resident_worker_key.as_ref(),
            worker_incarnation,
        ) else {
            return;
        };
        Some(route)
    } else {
        None
    };
    if resident_worker_key.is_none()
        && resident_output::central_exec_reply_admitted(
            &worker_message.message,
            None,
            worker_incarnation,
            &router_ctx.edge_exec_pending,
        ) == Some(false)
    {
        return;
    }
    if requester_route.is_none()
        && let Some(key) = resident_worker_key.as_ref()
    {
        let interactive_output = matches!(
            &worker_message.message,
            WorkerToService::CursorData(_)
                | WorkerToService::MediaPipelineState(_)
                | WorkerToService::AudioPipelineStateChanged(_)
                | WorkerToService::MediaSettingsApplied(_)
        );
        if interactive_output
            && !worker_mgr.resident_worker_is_active_interactive(key, worker_message.incarnation)
        {
            debug!(
                "[SignalingProxy] dropping inactive interactive output from resident worker {:?}",
                key
            );
            return;
        }
        if !resident_output::resident_output_admitted(
            &worker_message.message,
            key,
            worker_message.incarnation,
            |connection_id| worker_mgr.resident_worker_owns_connection(key, connection_id),
            worker_mgr.is_virtual_display_worker(key),
            &router_ctx.exec_capacity,
            &router_ctx.edge_exec_pending,
            worker_mgr.resident_requests(),
        ) {
            warn!(
                "[SignalingProxy] dropping unbound or cross-session {} from resident worker {:?}",
                worker_message_kind(&worker_message.message),
                key
            );
            return;
        }
    }

    match worker_message.message {
        WorkerToService::ComputerTurnQuery(request) => {
            #[cfg(target_os = "linux")]
            if worker_mgr
                .register_turn_query(resident_worker_key.as_ref(), worker_incarnation, &request)
                .await
                && let Some(text) = typed_signaling_text(
                    &request.request_id,
                    SignalingType::QueryComputerActionTurn,
                    None,
                    &request.query,
                )
            {
                router_ctx.upstreams.to_central(&request.authority, text);
            }
            #[cfg(not(target_os = "linux"))]
            let _ = request;
        }
        WorkerToService::LinuxAiInputEndpoint(path) => {
            #[cfg(target_os = "linux")]
            crate::daemon::linux_ai_input_route::publish(
                worker_mgr,
                &router_ctx.host_control_hub,
                resident_worker_key.as_ref(),
                worker_incarnation,
                path,
            );
            #[cfg(not(target_os = "linux"))]
            let _ = path;
        }
        WorkerToService::Ready => {
            info!("[SignalingProxy] Worker is Ready");
        }
        WorkerToService::WaylandPortalStatus(payload) => {
            worker_mgr.set_wayland_portal_snapshot(payload.snapshot);
        }
        WorkerToService::Capabilities(caps) => {
            info!(
                "[SignalingProxy] Worker reported capabilities: video={:?}, audio={:?}, \
                 desktop={:?}, has_tauri={}, is_admin={}",
                caps.video_codecs,
                caps.audio_codecs,
                caps.desktop_name,
                caps.has_tauri,
                caps.is_admin,
            );
            let notification_caps = caps.clone();
            if let Some(key) = resident_worker_key.as_ref() {
                if !worker_mgr.set_resident_worker_capabilities(key, caps).await {
                    debug!(
                        "[SignalingProxy] resident capabilities arrived after slot removal: {:?}",
                        key
                    );
                    return;
                }
                let previous_incarnation = state
                    .capability_incarnations
                    .insert(key.clone(), worker_incarnation);
                let fresh_incarnation = previous_incarnation != Some(worker_incarnation);
                if previous_incarnation.is_some()
                    && fresh_incarnation
                    && router_ctx
                        .physical_display
                        .abandon_pending_for_session(Some(&key.session))
                        .await
                {
                    warn!(
                        "[physical-display] unacknowledged mode operation lost with worker restart"
                    );
                }
                let recovering = fresh_incarnation
                    && router_ctx
                        .physical_display
                        .has_recorded_for_session(Some(&key.session))
                        .await;
                let external_changes = if recovering {
                    Vec::new()
                } else {
                    router_ctx
                        .physical_display
                        .reconcile_capabilities(
                            Some(&key.session),
                            &notification_caps.physical_display_capabilities,
                        )
                        .await
                };
                if recovering {
                    let physical = Arc::clone(&router_ctx.physical_display);
                    let registry = pc_registry.clone();
                    let workers = worker_mgr.clone();
                    let session_key = key.session.clone();
                    tokio::spawn(async move {
                        if !crate::daemon::physical_display::restore_before_exclusive(
                            &physical,
                            &registry,
                            &workers,
                            Some(&session_key),
                        )
                        .await
                        {
                            warn!(
                                "[physical-display] best-effort worker-restart restore was incomplete"
                            );
                            physical.forget_for_session(Some(&session_key)).await;
                        }
                    });
                }
                // Push what the device offers a remote desktop of this
                // session, not this worker's raw report: the secure-desktop
                // worker's report (no WGC, for example) must not replace
                // the page's list during a UAC prompt.
                if let Some((offer, fingerprint)) = resident_capabilities_push(
                    state.pushed_capabilities.get(&key.session),
                    worker_mgr.remote_desktop_offer_now(&key.session).await,
                    &external_changes,
                ) {
                    state
                        .pushed_capabilities
                        .insert(key.session.clone(), fingerprint);
                    send_media_capabilities_notifications(
                        pc_registry,
                        worker_mgr,
                        Some(key),
                        &offer,
                        &external_changes,
                        &router_ctx.upstreams,
                    )
                    .await;
                }
                // A fresh resident worker starts from the policy in its
                // Init at sequence zero, like the single worker below;
                // restate the current policy on one numbering.
                if fresh_incarnation {
                    router_ctx.settings_coordinator.republish().await;
                }
                // The worker that owns the virtual display re-attaches
                // it, as the single worker does below.
                if worker_mgr.is_virtual_display_worker(key)
                    && let Some(supervisor) = virtual_display.as_ref()
                {
                    supervisor.on_worker_capabilities().await;
                }
                return;
            }
            worker_mgr.set_worker_capabilities(caps);
            let previous_incarnation = state
                .unkeyed_capability_incarnation
                .replace(worker_incarnation);
            let fresh_incarnation = previous_incarnation != Some(worker_incarnation);
            let uncertain_inprocess_operation = previous_incarnation.is_some()
                && fresh_incarnation
                && router_ctx
                    .physical_display
                    .has_pending_for_session(None)
                    .await;
            if uncertain_inprocess_operation {
                warn!(
                    "[physical-display] keeping unacknowledged in-process mode operation fenced; an aborted spawn_blocking task may still write the OS mode"
                );
            }
            let recovering = fresh_incarnation
                && !uncertain_inprocess_operation
                && router_ctx
                    .physical_display
                    .has_recorded_for_session(None)
                    .await;
            let external_changes = if recovering {
                Vec::new()
            } else {
                router_ctx
                    .physical_display
                    .reconcile_capabilities(None, &notification_caps.physical_display_capabilities)
                    .await
            };
            if recovering {
                let physical = Arc::clone(&router_ctx.physical_display);
                let registry = pc_registry.clone();
                let workers = worker_mgr.clone();
                tokio::spawn(async move {
                    if !crate::daemon::physical_display::restore_before_exclusive(
                        &physical, &registry, &workers, None,
                    )
                    .await
                    {
                        warn!(
                            "[physical-display] best-effort in-process worker-restart restore was incomplete"
                        );
                        physical.forget_for_session(None).await;
                    }
                });
            }
            send_media_capabilities_notifications(
                pc_registry,
                worker_mgr,
                None,
                &notification_caps,
                &external_changes,
                &router_ctx.upstreams,
            )
            .await;
            // A fresh worker starts from the policy serialized into its Init
            // payload: the right values, but at sequence zero, which cannot
            // be compared with what the daemon has been counting. Restating
            // the current policy puts both sides back on one numbering.
            // Keyed off `Capabilities` rather than `Ready` because only the
            // named-pipe handshake sends `Ready` — an in-process worker
            // announces itself here.
            router_ctx.settings_coordinator.republish().await;
            // Keep-PC: every Capabilities arrival is the
            // signal the worker is ready to accept media work.
            // Re-issue cached `StartMedia` + `ForceKeyframe` for
            // every PC that already negotiated an offer; the
            // first IDR clears each PC's `media_paused` flag in
            // place. For the very first Capabilities (no PCs yet,
            // no cached offers) this is a no-op.
            pc_registry
                .resume_active_media(worker_mgr, virtual_display.as_ref())
                .await;
            // Virtual display reattach: tell the supervisor a
            // worker is alive, so a freshly-spawned worker that
            // arrives mid-session gets AttachVirtualDisplay
            // without polling. The supervisor decides whether
            // to actually send (no-op unless Attaching /
            // Attached).
            if let Some(supervisor) = virtual_display.as_ref() {
                supervisor.on_worker_capabilities().await;
            }
        }
        // Worker-emitted typed error response. Catches every
        // `service::signaling::DeskSession::send_error` call (terminal
        // permission denied, manager file errors, fallthrough
        // `_ => UNKNOWN_SIGNALING_TYPE`, ...) regardless of the
        // originating `SignalingType`. Daemon rebuilds the matching
        // error frame for the originating browser or pending central request.
        WorkerToService::SignalingError(payload) => {
            let response_state = SignalingResponseState {
                error_code: payload.error_code,
                message: payload.error_message.clone(),
            };
            let browser =
                (!payload.connection_id.is_empty()).then_some(payload.connection_id.as_str());
            requester_replies::relay_reply(
                router_ctx,
                &payload.request_id,
                requester_route,
                browser,
                |original| {
                    let model = SignalingModel::new_response::<()>(
                        original,
                        payload.signaling_type,
                        None,
                        browser.map(str::to_owned),
                        None,
                        response_state,
                    )
                    .ok()?;
                    serde_json::to_string(&model).ok()
                },
            );
        }
        WorkerToService::Heartbeat(hb) => {
            log::trace!(
                "[SignalingProxy] Heartbeat: connections={}, ts={}",
                hb.active_connections,
                hb.timestamp_ms
            );
        }
        WorkerToService::DesktopChanged(payload) => {
            if let Some(key) = resident_worker_key.as_ref() {
                // Any worker of the session, active or standby, reports
                // the input desktop; the manager decides from the latest
                // report of each. The switch waits for worker
                // acknowledgements, so run it outside this reader loop.
                let manager = worker_mgr.clone();
                let key = key.clone();
                let incarnation = worker_message.incarnation;
                tokio::spawn(async move {
                    let Some(decision) = manager
                        .record_desktop_observation(&key, incarnation, &payload)
                        .await
                    else {
                        return;
                    };
                    if let Err(error) = manager
                        .apply_interactive_desktop_decision(&key.session, decision)
                        .await
                    {
                        debug!(
                            "[SignalingProxy] {:?} input desktop '{}' is not served yet: {}",
                            key.session, payload.name, error
                        );
                    }
                });
                return;
            }
            // Only resident workers drive the interactive desktop. An
            // in-process worker (Default/DeskServer) cannot cross window
            // stations, and the macOS single worker never reports one.
            debug!(
                "[SignalingProxy] single worker reported input desktop '{}'; ignored",
                payload.name
            );
        }
        WorkerToService::Error(err) => {
            error!(
                "[SignalingProxy] Worker error: code={}, msg={}, recoverable={}, \
                 connection_id={:?}",
                err.code, err.message, err.recoverable, err.connection_id
            );
            // MediaTransportStuck self-heal: I-frame send timed out
            // on the worker side. The daemon (not the worker) owns
            // recovery — issue StopMedia +
            // StartMedia + ForceKeyframe so the encoder pipeline
            // is rebuilt and a fresh IDR clears the paused flag.
            if err.code == ERROR_CODE_MEDIA_TRANSPORT_STUCK {
                if let Some(connection_id) = err.connection_id.clone() {
                    let registry = pc_registry.clone();
                    let worker_mgr = worker_mgr.clone();
                    actix_web::rt::spawn(async move {
                        registry.reset_media_for(&connection_id, &worker_mgr).await;
                    });
                } else {
                    warn!(
                        "[SignalingProxy] MediaTransportStuck without connection_id; \
                         cannot scope reset — leaving stream paused"
                    );
                }
            }
        }
        WorkerToService::InteractiveRouteApplied(payload) => {
            let Some(key) = resident_worker_key.as_ref() else {
                warn!("[SignalingProxy] legacy worker sent an interactive-route ack");
                return;
            };
            if !worker_mgr.complete_interactive_route_ack(
                key,
                worker_message.incarnation,
                payload.clone(),
            ) {
                debug!(
                    "[SignalingProxy] stale/unexpected interactive-route ack from {:?} incarnation {} epoch {} active={}",
                    key, worker_message.incarnation, payload.route_epoch, payload.active
                );
            }
        }
        // Cursor sync: worker emits CursorData when its
        // capture loop sees a cursor shape / position update;
        // daemon writes the JSON bytes to the matching browser's
        // `cursor_sync_event` DC. Lookup happens in
        // `pc_manager::write_cursor_data` (silent-drop on
        // unknown connection / no DC).
        WorkerToService::CursorData(payload) => {
            crate::daemon::pc_manager::write_cursor_data(pc_registry, payload).await;
        }
        // Clipboard write-back: worker emits
        // ClipboardRead when its polling task observes a local
        // clipboard change (or in response to ClipboardRequest);
        // daemon writes the JSON to the matching browser's
        // `clipboard_event` DC. Permission gate
        // (`accept_clipboard_sync`) lives in
        // `pc_manager::write_clipboard_data` so the worker stays
        // ignorant of per-connection accept state.
        WorkerToService::ClipboardRead(payload) => {
            crate::daemon::pc_manager::write_clipboard_data(pc_registry, payload).await;
        }
        // A correlated settings reply and an unsolicited state update both
        // travel through the browser’s current signaling link.
        WorkerToService::PrivateScreenStateChanged(payload) => {
            let model = match payload.request_id.as_deref() {
                Some(request_id) => SignalingModel::success_response(
                    request_id,
                    SignalingType::PrivateScreenVisibilitySet,
                    None,
                    Some(payload.connection_id.clone()),
                    Some(&payload.data),
                ),
                None => SignalingModel::new_request(
                    SignalingType::PrivateScreenStateChanged,
                    Some(payload.connection_id.clone()),
                    Some(&payload.data),
                ),
            };
            match model {
                Ok(model) => send_browser_frame(&router_ctx.upstreams, &model),
                Err(e) => warn!(
                    "[SignalingProxy] Failed to build PrivateScreenStateChanged model \
                     for {}: {e}",
                    payload.connection_id
                ),
            }
        }
        WorkerToService::MediaPipelineState(payload) => {
            if !pc_registry
                .record_media_pipeline_state(
                    &payload.connection_id,
                    &payload.connection_epoch,
                    payload.video_generation,
                    payload.data.clone(),
                )
                .await
            {
                debug!(
                    "[SignalingProxy] dropping MediaPipelineState for unknown connection {}",
                    payload.connection_id
                );
                return;
            }
            match SignalingModel::new_request(
                SignalingType::MediaPipelineStateChanged,
                Some(payload.connection_id.clone()),
                Some(&payload.data),
            ) {
                Ok(model) => send_browser_frame(&router_ctx.upstreams, &model),
                Err(e) => warn!(
                    "[SignalingProxy] Failed to build MediaPipelineStateChanged for {}: {e}",
                    payload.connection_id
                ),
            }
        }
        WorkerToService::AudioPipelineStateChanged(payload) => {
            let Some(pc) = pc_registry.get(&payload.connection_id).await else {
                debug!(
                    "[SignalingProxy] dropping audio state for unknown connection {}",
                    payload.connection_id
                );
                return;
            };
            let pc = pc.read().await;
            if pc.connection_epoch != payload.connection_epoch {
                return;
            }
            let mut coordinator = pc.media_coordinator.lock().await;
            if coordinator.audio.generation != payload.audio_generation {
                return;
            }
            let expected_terminal = coordinator.audio_expected_terminal;
            if !audio_phase_is_authorized(
                expected_terminal,
                coordinator.audio_desired_active,
                payload.phase,
            ) {
                debug!(
                    "[SignalingProxy] ignoring late {:?} while audio generation {} is stopping for {}",
                    payload.phase, payload.audio_generation, payload.connection_id
                );
                return;
            }
            coordinator.actual_audio_phase = Some(payload.phase);
            let terminal = matches!(
                payload.phase,
                desk_ipc_protocol::message::AudioPipelinePhase::Off
                    | desk_ipc_protocol::message::AudioPipelinePhase::Active
                    | desk_ipc_protocol::message::AudioPipelinePhase::Failed
            );
            let expected_terminal_reached = terminal
                && (expected_terminal.is_none()
                    || expected_terminal == Some(payload.phase)
                    || payload.phase == desk_ipc_protocol::message::AudioPipelinePhase::Failed);
            if expected_terminal_reached {
                coordinator.audio.lifecycle = crate::daemon::pc_manager::MediaSlotLifecycle::Stable;
                coordinator.audio.pending_generation = None;
                coordinator.audio_expected_terminal = None;
                if matches!(
                    payload.phase,
                    desk_ipc_protocol::message::AudioPipelinePhase::Off
                        | desk_ipc_protocol::message::AudioPipelinePhase::Failed
                ) {
                    coordinator.audio_desired_active = false;
                }
            }
            if coordinator
                .audio_terminal_waiter
                .as_ref()
                .is_some_and(|(generation, _)| *generation == payload.audio_generation)
                && expected_terminal_reached
                && let Some((_, waiter)) = coordinator.audio_terminal_waiter.take()
            {
                let _ = waiter.send(Ok(payload.phase));
            }
            let state = match payload.phase {
                desk_ipc_protocol::message::AudioPipelinePhase::Off => SystemAudioCaptureState::Off,
                desk_ipc_protocol::message::AudioPipelinePhase::Starting => {
                    SystemAudioCaptureState::Starting
                }
                desk_ipc_protocol::message::AudioPipelinePhase::Active => {
                    SystemAudioCaptureState::Active
                }
                desk_ipc_protocol::message::AudioPipelinePhase::Restarting => {
                    SystemAudioCaptureState::Restarting
                }
                desk_ipc_protocol::message::AudioPipelinePhase::Failed => {
                    SystemAudioCaptureState::Failed
                }
            };
            {
                let mut fence = pc.media_output_fence.write().await;
                fence.audio_open =
                    state == SystemAudioCaptureState::Active && coordinator.audio_desired_active;
                fence.audio_epoch = payload.connection_epoch.clone();
                fence.audio_generation = payload.audio_generation;
            }
            pc_registry.set_system_audio_capture_activity(
                &payload.connection_id,
                state == SystemAudioCaptureState::Active,
            );
            let accepted_audio = coordinator
                .accepted_baseline
                .as_ref()
                .and_then(|settings| settings.audio.clone());
            drop(coordinator);
            let snapshot = SystemAudioCaptureStateData {
                connection_epoch: payload.connection_epoch,
                state,
                accepted_audio,
                resolved_audio_device_id: payload.resolved_audio_device_id,
                error_code: payload
                    .error_code
                    .and_then(|code| serde_json::from_value(serde_json::json!(code)).ok()),
            };
            if let Ok(model) = SignalingModel::new_request(
                SignalingType::SystemAudioCaptureStateChanged,
                Some(payload.connection_id),
                Some(&snapshot),
            ) {
                send_browser_frame(&router_ctx.upstreams, &model);
            }
        }
        WorkerToService::MediaSettingsApplied(payload) => {
            debug!(
                "[SignalingProxy] media action {:?} for {} generation={} outcome={:?}",
                payload.media_kind, payload.connection_id, payload.generation, payload.outcome
            );
            if payload.outcome != MediaSettingsApplyOutcome::Accepted
                && let Some(pc) = pc_registry.get(&payload.connection_id).await
            {
                let pc = pc.read().await;
                if pc.connection_epoch != payload.connection_epoch {
                    return;
                }
                let mut coordinator = pc.media_coordinator.lock().await;
                reject_media_settings_command(&mut coordinator, &payload);
            }
        }
        WorkerToService::FileManagerOpened(payload) => {
            router_ctx
                .host_control_hub
                .host_activity()
                .file_manager_opened(&payload.connection_id);
            log::info!(
                "[SignalingProxy] file manager opened for {}",
                payload.connection_id
            );
        }
        WorkerToService::FileTransferStarted(payload) => {
            router_ctx
                .host_control_hub
                .host_activity()
                .file_transfer_started(
                    &payload.connection_id,
                    &payload.transfer_id,
                    payload.direction,
                    &payload.file_name,
                    payload.total_bytes,
                );
            log::info!(
                "[SignalingProxy] file transfer started for {}: {} {:?} {} bytes",
                payload.connection_id,
                payload.transfer_id,
                payload.direction,
                payload.total_bytes
            );
        }
        WorkerToService::FileTransferFinished(payload) => {
            router_ctx
                .host_control_hub
                .host_activity()
                .file_transfer_finished(&payload.connection_id, &payload.transfer_id);
            log::info!(
                "[SignalingProxy] file transfer finished for {}: {} {:?}",
                payload.connection_id,
                payload.transfer_id,
                payload.outcome
            );
        }
        WorkerToService::SystemInfoRetrieved(payload) => {
            send_browser_response(
                &router_ctx.upstreams,
                "SystemInfoRetrieved",
                &payload.request_id,
                &payload.connection_id,
                SignalingType::SystemInfoRetrieved,
                Some(&payload.info),
            );
        }
        WorkerToService::FilesListed(payload) => {
            send_browser_response(
                &router_ctx.upstreams,
                "FilesListed",
                &payload.request_id,
                &payload.connection_id,
                SignalingType::FilesListed,
                Some(&payload.response),
            );
        }
        WorkerToService::FileDeleted(payload) => {
            send_browser_response(
                &router_ctx.upstreams,
                "FileDeleted",
                &payload.request_id,
                &payload.connection_id,
                SignalingType::FileDeleted,
                Option::<&()>::None,
            );
        }
        WorkerToService::DirectoryCreated(payload) => {
            send_browser_response(
                &router_ctx.upstreams,
                "DirectoryCreated",
                &payload.request_id,
                &payload.connection_id,
                SignalingType::DirectoryCreated,
                Option::<&()>::None,
            );
        }
        // Confirmation only. The daemon committed the locale before telling
        // the worker, so treating this as a value to write back would let a
        // slow acknowledgement undo a newer change that overtook it.
        WorkerToService::LocaleApplied(payload) => {
            debug!(
                "[SignalingProxy] worker is running in {} (operation {})",
                payload.locale, payload.operation_id
            );
        }
        WorkerToService::SecurityPolicyApplied(payload) => {
            if worker_mgr.note_policy_applied(&payload).await {
                // The worker could not reconcile what it received and fell
                // back to the stricter reading of the two. That is a safe
                // place to sit but not one it can leave: the tightening
                // pushed its own sequence past the daemon's, so every
                // policy it already has looks stale to it. Restating the
                // current one is what it is waiting for, and the mirror
                // takes the first policy after a contradiction whatever the
                // sequences say, so this converges in one round.
                router_ctx.settings_coordinator.republish().await;
            }
        }
        WorkerToService::ComputerUseLocalPolicyApplied(payload) => {
            worker_mgr.note_local_policy_applied(payload);
        }
        // A user answered a worker-side prompt with "remember this". Only
        // the daemon can store it, and it applies the same staleness rule it
        // applies to its own prompts, so both roles converge on one decision.
        WorkerToService::RememberSecurityDecision(payload) => {
            router_ctx
                .settings_coordinator
                .remember(
                    payload.capability,
                    payload.approved,
                    payload.expected_generation,
                )
                .await
                .report(payload.capability);
        }
        // Started and command listings preserve their request IDs. Output and
        // close notifications use their own IDs on the terminal's browser route.
        WorkerToService::TerminalStarted(payload) => {
            router_ctx
                .host_control_hub
                .host_activity()
                .terminal_started(&payload.connection_id);
            // Terminal session traffic always carries a
            // `from_connection_id` (open_terminal_session mints
            // one per terminal WS); wrap it in `Some` so the
            // shared helper signature stays unified with
            // manager-plane responses where it's `Option`.
            let to = Some(payload.connection_id);
            send_browser_response(
                &router_ctx.upstreams,
                "TerminalStarted",
                &payload.request_id,
                &to,
                SignalingType::TerminalStarted,
                Option::<&()>::None,
            );
        }
        WorkerToService::TerminalClosed(payload) => {
            router_ctx
                .host_control_hub
                .host_activity()
                .terminal_closed(&payload.connection_id);
            send_terminal_notification(
                &router_ctx.upstreams,
                "TerminalClosed",
                &payload.connection_id,
                SignalingType::TerminalClosed,
                Option::<&()>::None,
            );
        }
        WorkerToService::TerminalOutputProduced(payload) => {
            send_terminal_notification(
                &router_ctx.upstreams,
                "TerminalOutputProduced",
                &payload.connection_id,
                SignalingType::TerminalOutputProduced,
                Some(&payload.data),
            );
        }
        WorkerToService::TerminalCommandsListed(payload) => {
            let kind = SignalingType::TerminalCommandsListed;
            requester_replies::relay_reply(
                router_ctx,
                &payload.request_id,
                requester_route,
                payload.connection_id.as_deref(),
                |original| {
                    let frame = SignalingModel::success_response(
                        original,
                        kind,
                        None,
                        payload.connection_id.clone(),
                        Some(&payload.terminals),
                    )
                    .ok()?;
                    serde_json::to_string(&frame).ok()
                },
            );
        }
        // Virtual display attach result: drive the supervisor's
        // state machine via the worker's confirmation that it
        // resolved (or failed to resolve) the PnP instance id we
        // forwarded. Not a browser-facing message — the supervisor
        // is the only consumer; the browser learns about success /
        // failure indirectly through is_active() gating on the
        // next ChangeDisplaySettings request.
        WorkerToService::VirtualDisplayAttachResult(payload) => {
            dispatch_attach_result(payload, virtual_display.as_ref()).await;
            if let Some(virtual_supervisor) = virtual_display.as_ref()
                && virtual_supervisor.is_active().await
                && !router_ctx
                    .physical_display
                    .recorded_displays()
                    .await
                    .is_empty()
            {
                let virtual_supervisor = Arc::clone(virtual_supervisor);
                let physical = Arc::clone(&router_ctx.physical_display);
                let registry = pc_registry.clone();
                let workers = worker_mgr.clone();
                tokio::spawn(async move {
                    if crate::daemon::physical_display::restore_before_exclusive(
                        &physical, &registry, &workers, None,
                    )
                    .await
                    {
                        virtual_supervisor.recompute_desired().await;
                    } else {
                        warn!(
                            "[virtual-display] exclusive entry deferred after attach: physical restore failed"
                        );
                    }
                });
            }
        }
        // Virtual display response: rebuild the matching outbound
        // ChangeDisplaySettings model and write it onto the
        // browser's signaling WS. Applied -> success response with
        // the mode the driver actually applied (may have been
        // snapped). Failed -> SignalingModel::error with
        // INVALID_STATE + the controller's error message.
        WorkerToService::VirtualDisplayMode(payload) => {
            let connection_id_debug = payload.connection_id.clone();
            let request_id_debug = payload.request_id.clone();
            match build_virtual_display_response(payload, virtual_display.as_ref()) {
                Ok(model) => send_browser_frame(&router_ctx.upstreams, &model),
                Err(e) => warn!(
                    "[SignalingProxy] Failed to build VirtualDisplayMode response model \
                     for {connection_id_debug} (request_id={request_id_debug}): {e}"
                ),
            }
        }
        WorkerToService::PhysicalDisplayMode(payload) => {
            if let Some(was_restore) = router_ctx
                .physical_display
                .complete_and_identify(&payload)
                .await
            {
                let has_snapshots = !router_ctx
                    .physical_display
                    .recorded_displays()
                    .await
                    .is_empty();
                let retry_exclusive = if was_restore {
                    !has_snapshots
                        && matches!(
                            &payload.outcome,
                            PhysicalDisplayModeOutcome::Applied(data)
                                | PhysicalDisplayModeOutcome::AppliedWithoutVideo { data, .. }
                                if data.restored
                        )
                } else {
                    true
                };
                if retry_exclusive && let Some(supervisor) = virtual_display.as_ref() {
                    let supervisor = Arc::clone(supervisor);
                    let physical = Arc::clone(&router_ctx.physical_display);
                    let registry = pc_registry.clone();
                    let workers = worker_mgr.clone();
                    let settings = router_ctx.settings.clone();
                    tokio::spawn(async move {
                        let active = supervisor.is_active().await;
                        let (desired, _) = signaling_router::compute_desired_with_active(
                            &settings, &registry, active,
                        )
                        .await;
                        if desired {
                            if crate::daemon::physical_display::restore_before_exclusive(
                                &physical, &registry, &workers, None,
                            )
                            .await
                            {
                                supervisor.recompute_desired().await;
                            } else {
                                warn!(
                                    "[virtual-display] exclusive entry remains deferred after physical mode completion"
                                );
                            }
                        } else {
                            supervisor.recompute_desired().await;
                        }
                    });
                }
                match build_physical_display_response(payload) {
                    // A restore after the last connection left: nobody to tell.
                    None => {}
                    Some(Ok(model)) => send_browser_frame(&router_ctx.upstreams, &model),
                    Some(Err(error)) => {
                        warn!("[SignalingProxy] failed to build physical display response: {error}")
                    }
                }
            }
        }
        // Route to the supervisor; the driver loop and op_id gate
        // live there. Routing is a no-op when this is a non-
        // service-daemon mode that does not own a supervisor
        // (Default/DeskServer pass `virtual_display = None`).
        WorkerToService::ExclusiveResult(payload) => {
            if let Some(supervisor) = virtual_display.as_ref() {
                supervisor.on_exclusive_result(payload).await;
            } else {
                log::debug!(
                    "[SignalingProxy] ExclusiveResult arrived but no supervisor in this mode; \
                     op_id={} direction={:?}",
                    payload.op_id,
                    payload.direction,
                );
            }
        }
        // AI agent reply: rebuild the outbound
        // `SignalingType::AgentCapabilityCompleted` model carrying the
        // `AgentOutcome` verbatim as signaling_data and write it onto
        // the control end's signaling WS. Capability-level errors live
        // inside the `AgentOutcome::Err` (the response state stays a
        // transport-level success), so the control-end UI receives the
        // full structured `AgentError`. Mirrors the
        // manager-plane response rebuild.
        WorkerToService::AgentCapabilityCompleted(payload) => {
            send_browser_response(
                &router_ctx.upstreams,
                "AgentCapabilityCompleted",
                &payload.request_id,
                &payload.connection_id,
                SignalingType::AgentCapabilityCompleted,
                Some(&payload.outcome),
            );
        }
        // A session worker's central read (ServiceDaemon): the result is
        // already redacted and encoded, so only chunking remains.
        WorkerToService::RemoteReadCompleted(payload) => {
            requester_replies::relay_remote_read_completed(requester_route, payload);
        }
        // AI exec result: rebuild the outbound `SignalingType::ExecutionCompleted`
        // as a notification-style frame (`response_state = None`) carrying
        // the `ExecResultPayload` verbatim, correlated to the suggested
        // command by `exec_request_id`. Execution failures live inside the
        // payload's `AgentOutcome::Err`, not the transport.
        // The spawn's own outcome, reported before the command finishes. It
        // moves the ledger entry off `reserved`, which is what makes a later
        // crash distinguishable: still `reserved` means the host died mid-spawn
        // and genuinely cannot say what happened, whereas `running` means it
        // started and only the result was lost.
        WorkerToService::ExecSpawnReport(payload) => {
            use desk_ipc_protocol::message::ExecSpawnReport;
            let recorded = match &payload.report {
                ExecSpawnReport::Started {
                    containment_identity,
                } => {
                    router_ctx
                        .exec_ledger
                        .mark_running(&payload.request_id, containment_identity.as_deref())
                        .await
                }
                ExecSpawnReport::Failed { reason } => {
                    router_ctx
                        .exec_ledger
                        .mark_terminal(
                            &payload.request_id,
                            crate::daemon::exec_ledger::Terminal::SpawnFailed(reason.clone()),
                        )
                        .await
                }
            };
            if let Err(e) = recorded {
                log::error!(
                    "[exec-ledger] could not record the spawn of {}: {e}",
                    payload.request_id
                );
            }
            // A failed spawn keeps its slot until the result that always
            // follows it, which releases the slot and must still find the
            // binding that admits it from a resident worker.
            // Tell whoever asked that the command is up. A failed spawn is not
            // reported here: it is terminal, and it travels on the result path
            // like every other ending.
            if let ExecSpawnReport::Started {
                containment_identity,
            } = &payload.report
            {
                send_exec_lifecycle(
                    router_ctx,
                    &payload.request_id,
                    payload.connection_id.clone(),
                    ExecLifecycleEvent::Accepted {
                        containment_identity: containment_identity.clone(),
                    },
                );
            }
        }
        WorkerToService::ExecHeartbeat(payload) => {
            send_exec_lifecycle(
                router_ctx,
                &payload.request_id,
                payload.connection_id.clone(),
                ExecLifecycleEvent::Heartbeat {
                    running_ms: payload.running_ms,
                },
            );
        }
        WorkerToService::ExecPtyOpened(opened) => {
            let generation = opened.execution_generation.clone();
            let stream_id = opened.stream_id.clone();
            if let Err(error) = exec_pty_carriers.route_worker_opened(
                resident_worker_key.as_ref(),
                worker_incarnation,
                opened,
            ) {
                warn!(
                    "[exec-pty] refusing opened frame generation={} stream={} error={}",
                    generation, stream_id, error
                );
                if let Some(cancel) =
                    exec_pty_carriers.remove_stream(&stream_id, error.close_reason())
                {
                    cancel_pty_worker(worker_mgr, cancel).await;
                }
            }
        }
        WorkerToService::ExecPtyOutput(output) => {
            let generation = output.execution_generation.clone();
            let stream_id = output.stream_id.clone();
            let output_bytes = output.data.len();
            if let Err(error) = exec_pty_carriers.route_worker_output(
                resident_worker_key.as_ref(),
                worker_incarnation,
                output,
            ) {
                warn!(
                    "[exec-pty] refusing output frame generation={} stream={} output_bytes={} error={}",
                    generation, stream_id, output_bytes, error
                );
                if let Some(cancel) =
                    exec_pty_carriers.remove_stream(&stream_id, error.close_reason())
                {
                    cancel_pty_worker(worker_mgr, cancel).await;
                }
            }
        }
        WorkerToService::ExecPtyClosed(closed) => {
            let generation = closed.execution_generation.clone();
            let stream_id = closed.stream_id.clone();
            if let Err(error) = exec_pty_carriers.route_worker_closed(
                resident_worker_key.as_ref(),
                worker_incarnation,
                closed,
            ) {
                warn!(
                    "[exec-pty] refusing closed frame generation={} stream={} error={}",
                    generation, stream_id, error
                );
            }
        }
        WorkerToService::ExecutionCompleted(payload) => {
            exec_completion::relay_execution_completed(router_ctx, payload).await;
        }
        WorkerToService::FileRecoveryQuotaRequested(request) => {
            worker_mgr
                .handle_file_recovery_quota(
                    resident_worker_key.as_ref(),
                    worker_incarnation,
                    request,
                )
                .await;
        }
        WorkerToService::StartApplicationHost(request) => {
            worker_mgr
                .handle_application_host_start(
                    resident_worker_key.as_ref(),
                    worker_incarnation,
                    request,
                )
                .await;
        }
        WorkerToService::ExecOutputRead(reply) => {
            router_ctx.exec_output_reads.complete(reply);
        }
        WorkerToService::DesktopActionsInterrupted {
            request_id,
            applied,
        } => {
            worker_mgr.complete_desktop_interrupt(worker_incarnation, &request_id, applied);
        }
        WorkerToService::ExecSandboxLabelsRevoked(reply) => {
            // Only a resident session worker is ever asked to revoke.
            #[cfg(windows)]
            if let Some(key) = resident_worker_key.as_ref() {
                worker_mgr
                    .complete_exec_sandbox_revoke(key, worker_incarnation, reply)
                    .await;
            }
            #[cfg(not(windows))]
            let _ = reply;
        }
        WorkerToService::LocalFileRecoveryManaged(reply) => {
            #[cfg(windows)]
            worker_mgr
                .complete_local_file_recovery(
                    resident_worker_key.as_ref(),
                    worker_incarnation,
                    reply,
                )
                .await;
            #[cfg(not(windows))]
            let _ = reply;
        }
        WorkerToService::FileRecoveryManaged(payload) => {
            requester_replies::relay_file_recovery_managed(requester_route, payload);
        }
        WorkerToService::ComputerActionStarted(payload) => {
            requester_replies::relay_computer(
                router_ctx,
                requester_route,
                &payload.request_id,
                SignalingType::ComputerActionStarted,
                payload.connection_id,
                &payload.started,
            );
        }
        WorkerToService::ComputerActionCompleted(payload) => {
            requester_replies::relay_computer(
                router_ctx,
                requester_route,
                &payload.request_id,
                SignalingType::ComputerActionCompleted,
                payload.connection_id,
                &payload.completed,
            );
        }
        WorkerToService::ComputerActionStateReported(payload) => {
            requester_replies::relay_computer(
                router_ctx,
                requester_route,
                &payload.request_id,
                SignalingType::ComputerActionStateReported,
                payload.connection_id,
                &payload.state,
            );
        }
        WorkerToService::ComputerActionPayloadStaged(payload) => {
            requester_replies::relay_computer_action_payload_staged(requester_route, payload);
        }
        WorkerToService::ComputerUseReadinessUpdated(payload) => {
            let mut readiness = payload.readiness;
            {
                let settings = router_ctx.settings.read().await;
                readiness.unattended_command_execution = settings.ai_policy.exec_enabled;
                readiness.unattended_desktop_actions =
                    settings.computer_use.desktop_unattended_allowed();
                readiness.unattended_output_input =
                    settings.computer_use.output_input_unattended_allowed();
            }
            let request_id = format!(
                "computer-use-readiness:{}:{}:{}",
                readiness.interactive_session_incarnation,
                readiness.revision,
                readiness.observed_at,
            );
            if let Some(text) = typed_signaling_text(
                &request_id,
                SignalingType::ComputerUseReadinessUpdated,
                None,
                &readiness,
            ) {
                router_ctx.upstreams.to_all(text);
            }
        }
        WorkerToService::RemoteAccessStateApplied(payload) => {
            worker_mgr.complete_remote_access_ack(payload.clone());
            info!(
                "[SignalingProxy] Worker applied remote-access state: operation_id={}, version={}, cancelled_terminals={}, cancelled_transfers={}, cancelled_execs={}",
                payload.operation_id,
                payload.state_version,
                payload.cancelled_terminals,
                payload.cancelled_transfers,
                payload.cancelled_execs,
            );
        }
    }
}
