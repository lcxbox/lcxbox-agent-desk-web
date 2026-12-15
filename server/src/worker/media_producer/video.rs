use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CursorDeliveryKey {
    shape_id: u64,
    visible: bool,
    screen_width: u32,
    screen_height: u32,
    embedded: bool,
    hotspot_x: i32,
    hotspot_y: i32,
}

fn should_emit_cursor(
    show_mouse: bool,
    cursor: Option<&desk_capture_engine::model::image_capture::CursorSyncData>,
    last: &mut Option<CursorDeliveryKey>,
) -> bool {
    if !show_mouse {
        // Re-enabling the setting must replay the shared capture's cached
        // cursor even if its shape did not change while disabled.
        *last = None;
        return false;
    }
    let Some(cursor) = cursor else {
        return false;
    };
    let key = CursorDeliveryKey {
        shape_id: cursor.shape_id,
        visible: cursor.visible,
        screen_width: cursor.screen_width,
        screen_height: cursor.screen_height,
        embedded: cursor.embedded,
        hotspot_x: cursor.hotspot_x,
        hotspot_y: cursor.hotspot_y,
    };
    if *last == Some(key) {
        return false;
    }
    *last = Some(key);
    true
}

/// Inner async loop for video. Subscribes to the worker-wide
/// `SharedCaptureRegistry` for its `(backend, output_index)` and
/// pumps frames from the broadcast channel into a per-connection
/// encoder. fps is honoured by per-connection throttling — the
/// shared capture loop runs at the OS refresh rate; this loop drops
/// frames when its own quality knob asks for a lower rate. Heartbeat-
/// frame behaviour: on a static desktop emit one cached frame per
/// second so the receiver does not stall.
#[allow(
    clippy::too_many_arguments,
    reason = "explicit per-call inputs shared by platform backends; grouping them is a separate refactor"
)]
pub(super) async fn video_pipeline_loop(
    base_settings: Arc<PipelineSettings>,
    payload: StartMediaPayload,
    media_sender: Arc<dyn MediaSender>,
    error_tx: mpsc::UnboundedSender<WorkerToService>,
    stop_flag: Arc<AtomicBool>,
    mut stop_rx: watch::Receiver<bool>,
    keyframe_requested: Arc<AtomicBool>,
    mut settings_rx: mpsc::UnboundedReceiver<UpdateMediaSettingsPayload>,
    capture_registry: Arc<SharedCaptureRegistry>,
    capture_keys: Arc<StdMutex<HashMap<String, CaptureKeyRecord>>>,
    generation: u64,
    geometry_update_handler: Option<Arc<GeometryUpdateHandler>>,
    video_state: Arc<AtomicU8>,
    input_echo: Arc<EchoSlot>,
) -> Result<(), String> {
    let connection_id = payload.connection_id.clone();
    let codec = payload.video_codec;
    let mut merged_settings = payload_overrides(&base_settings.desk, &payload);
    let build_encoder = |settings: &DeskSettings, display: &DisplayInfo| {
        let input = base_settings
            .encoders
            .video(settings, payload.video_encoder, display);
        create_video_encoder(&input, display)
    };

    info!(
        "[MediaProducer:{connection_id}] Starting pipeline: codec={codec:?}, fps={}, \
         enable_dirty_rect={}",
        merged_settings.video_fps, merged_settings.enable_dirty_rect
    );

    // Guard against a stale capability snapshot: an IDD virtual display can be
    // advertised in REMOTE_ACCESS_INITIALIZED (and chosen by the client) yet be gone by capture
    // time. Substitute a live, capturable display instead of hard-erroring,
    // mirroring the input dispatcher's geometry fallback.
    if !merged_settings.video_device_name.is_empty()
        && let Ok(live) = list_effective_image_output(&merged_settings)
        && let Some(name) = capturable_device_name(&live, &merged_settings.video_device_name)
        && name != merged_settings.video_device_name
    {
        warn!(
            "[MediaProducer:{connection_id}] requested display {:?} not live; \
             falling back to {:?}",
            merged_settings.video_device_name, name
        );
        merged_settings.video_device_name = name;
    }

    // Subscribe to the shared capture loop for this `(backend,
    // output)`. If no loop exists the registry spawns one;
    // otherwise the existing loop's broadcast sender hands us a
    // fresh receiver. `display_info` is published by the registry
    // (the capture instance owns it) so we don't need our own
    // capture handle to re-derive resolution.
    let capture_handle = capture_registry
        .subscribe(&merged_settings)
        .map_err(|e| format!("{e}"))?;

    // Publish the effective `CaptureKey` so `SetVirtualDisplayMode`
    // can decide whether this connection's backend is WGC (needs a
    // forced rebuild after IddCx remount) or one that self-adapts
    // (DXGI / GDI). The RAII guard below ensures we clean up on every
    // exit path: normal return, `?`-propagated encoder error, or panic
    // unwind — without it a subscribe-time success followed by a later
    // failure would leak the entry past the connection's lifetime.
    //
    // The generation tag is what makes the cleanup safe in the face
    // of a Stop+Start race. `stop_media` does not block-join the
    // outgoing thread, so the *next* `start_media` for the same
    // connection_id may spawn a new pipeline that finishes subscribe
    // and overwrites this entry before the old thread's stack
    // unwinds. Tagging the record with the generation we just bumped
    // — and re-checking it in `CaptureKeyGuard::drop` — lets the old
    // guard recognise "the slot no longer belongs to me, leave it
    // alone." Without this token the old guard would erase the new
    // pipeline's freshly recorded key, and the next
    // `SetVirtualDisplayMode` would silently skip the WGC restart.
    capture_keys
        .lock()
        .expect("media producer capture_keys lock poisoned")
        .insert(
            connection_id.clone(),
            CaptureKeyRecord {
                key: capture_handle.key().clone(),
                generation,
            },
        );
    let _capture_key_guard = CaptureKeyGuard {
        map: Arc::clone(&capture_keys),
        connection_id: connection_id.clone(),
        generation,
    };

    let mut frame_rx = capture_handle.subscribe();
    let (mut source_generation, mut display_info) = capture_handle.geometry_snapshot();

    // `encoder_init_size` is the *only* authoritative source of the
    // encoder's current width/height. Every `create_video_encoder`
    // call below feeds through `display_info_for_size(&display_info,
    // encoder_init_size)` so settings_changed / keyframe_requested
    // rebuilds never accidentally drop back to the (stale) subscribe-
    // time resolution after a mid-session display mode change.
    //
    // It is never allowed to be zero: `initial_encoder_size` filters
    // degenerate snapshots out, and when nothing usable is known yet we
    // wait for the first frame that actually carries dimensions instead
    // of handing a 0x0 to the encoder (libvpx answers that with a bare
    // "error code 8", which the browser then renders as "source 0x0").
    let mut encoder_init_size: (u32, u32) = match initial_encoder_size(&display_info) {
        Some(size) => size,
        None => {
            info!(
                "[MediaProducer:{connection_id}] capture geometry not published yet; \
                 waiting up to {:?} for the first sized frame",
                FIRST_SIZED_FRAME_TIMEOUT
            );
            match wait_for_first_sized_frame(&connection_id, &mut frame_rx, &mut stop_rx).await {
                FirstSizedFrame::Frame(frame) => {
                    source_generation = frame.source_generation;
                    display_info = frame.display_info.clone();
                    (frame.width, frame.height)
                }
                FirstSizedFrame::Stopped => return Ok(()),
                FirstSizedFrame::TimedOut => {
                    video_state.store(VIDEO_STATE_BLOCKED, Ordering::Release);
                    report_dimension_blocked(
                        &error_tx,
                        &connection_id,
                        &payload.connection_epoch,
                        payload.video_generation,
                        Some(payload.video_encoder),
                        (0, 0),
                        EncoderCompatibilityError::EmptyDimensions,
                    );
                    return Ok(());
                }
            }
        }
    };
    let coordinates = display_info.desktop_coordinates;
    if coordinates.width() > 0
        && coordinates.height() > 0
        && let Some(handler) = geometry_update_handler.as_ref()
    {
        handler(
            &connection_id,
            generation,
            (
                coordinates.left,
                coordinates.top,
                coordinates.width(),
                coordinates.height(),
            ),
        );
    }
    let encoder_id = Some(payload.video_encoder);
    if let Err(reason) = preflight_encoder_dimensions(encoder_id, encoder_init_size) {
        video_state.store(VIDEO_STATE_BLOCKED, Ordering::Release);
        report_dimension_blocked(
            &error_tx,
            &connection_id,
            &payload.connection_epoch,
            payload.video_generation,
            encoder_id,
            encoder_init_size,
            reason,
        );
        return Ok(());
    }
    let mut encoder: Box<dyn VideoEncoder> = match build_encoder(
        &merged_settings,
        &display_info_for_size(&display_info, encoder_init_size),
    ) {
        Ok(encoder) => encoder,
        Err(e) => {
            report_prepare_failed(
                &video_state,
                &error_tx,
                &connection_id,
                &payload.connection_epoch,
                payload.video_generation,
                encoder_id,
                encoder_init_size,
                format!("{e}"),
            );
            return Ok(());
        }
    };
    video_state.store(VIDEO_STATE_STREAMING, Ordering::Release);
    report_streaming(
        &error_tx,
        &connection_id,
        &payload.connection_epoch,
        payload.video_generation,
        encoder_id,
        encoder_init_size,
    );
    let mut next_pass_is_idr = true; // first frame is always I (encoder emits SPS/PPS+IDR)
    let mut seq: u64 = 0;
    let mut frame_interval = merged_settings.get_duration_by_video_fps();
    let mut frame_duration_ns = frame_interval.as_nanos().min(u64::MAX as u128) as u64;
    let mut last_send_time = std::time::Instant::now();
    // Wall-clock instant of the most recent emit — drives the
    // dynamic `Sample.duration` calculation. `None` until we've
    // emitted at least once; the first emit uses `frame_duration_ns`
    // (1/fps) as a sensible default since there's no previous tick
    // to subtract.
    let mut last_emit_wall: Option<std::time::Instant> = None;
    // Force the first emitted frame to bypass the throttle gate so
    // the browser sees an IDR immediately on connect (initial
    // `last_emit_for_throttle = now - frame_interval` lets the very
    // first non-heartbeat tick pass).
    let mut last_emit_for_throttle = std::time::Instant::now()
        .checked_sub(frame_interval)
        .unwrap_or_else(std::time::Instant::now);
    // Diagnostic flag: set whenever the encoder is freshly built (initial
    // construction, settings_changed rebuild, or keyframe_requested
    // rebuild). The first emission pass after the rebuild logs a single
    // INFO line describing the resulting NAL layout — used to triage
    // bugs like the "screen turns green after a while" failure.
    let mut rebuild_pending = true;
    // Connection-transient bitrate cap (kbps) driven by the daemon's
    // REMB controller via `UpdateMediaSettings.bitrate_kbps`. Not part
    // of `merged_settings` — it is runtime state, never persisted, and
    // must be replayed onto every freshly rebuilt encoder. `None` =
    // encoder runs at its initial ceiling.
    let mut current_cap_kbps: Option<u32> = None;
    let mut consecutive_encode_failures = 0_u8;
    let mut last_cursor_delivery = None;

    while !stop_flag.load(Ordering::Relaxed) {
        // Wait for the next shared frame. The capture loop runs as
        // fast as the backend yields; this loop's fps throttle gates
        // whether the frame is encoded or skipped.
        if *stop_rx.borrow() {
            break;
        }
        let next_frame = tokio::select! {
            biased;
            _ = stop_rx.changed() => break,
            frame = frame_rx.recv() => frame,
        };
        let shared_frame = match next_frame {
            Ok(f) => f,
            Err(broadcast::error::RecvError::Closed) => {
                warn!(
                    "[MediaProducer:{connection_id}] shared-capture broadcast closed; pipeline \
                     exiting"
                );
                return Ok(());
            }
            Err(broadcast::error::RecvError::Lagged(n)) => {
                // The shared-capture loop runs at the OS refresh
                // rate; per-connection encoders run at a (typically
                // lower) configured fps, so the bounded broadcast
                // ring will routinely drop the oldest queued *input*
                // frames before our next recv. This is benign:
                //
                //  - We missed *input* frames, not *output* RTP.
                //  - The encoder's internal reference chain is still
                //    valid (we never fed it a frame after our last
                //    successful encode).
                //  - The next P frame off the latest available input
                //    describes the gap correctly to the browser
                //    without an IDR.
                //
                // Earlier versions requested a keyframe on every lag,
                // which recreated the encoder — an order of magnitude
                // more expensive than emitting one P frame — and fed
                // a self-amplifying keyframe-storm loop where each
                // rebuild widened the lag, triggering more rebuilds.
                handle_broadcast_lag(&connection_id, n);
                continue;
            }
        };
        if stop_flag.load(Ordering::Relaxed) {
            break;
        }

        if shared_frame.source_generation != source_generation {
            source_generation = shared_frame.source_generation;
            display_info = shared_frame.display_info.clone();
            let coordinates = display_info.desktop_coordinates;
            if coordinates.width() > 0
                && coordinates.height() > 0
                && let Some(handler) = geometry_update_handler.as_ref()
            {
                handler(
                    &connection_id,
                    generation,
                    (
                        coordinates.left,
                        coordinates.top,
                        coordinates.width(),
                        coordinates.height(),
                    ),
                );
            }
        }

        // Apply any pending live-update settings before honouring
        // the keyframe flag. Coalesce a burst into a single
        // rebuild. NB: backend / output_index changes are out of
        // scope here — they would require resubscribing to a
        // different `CaptureKey`, and the live-settings stream
        // currently does not include them.
        let drain_outcome = drain_settings_updates(
            &connection_id,
            &mut settings_rx,
            &mut merged_settings,
            &mut frame_interval,
            &mut frame_duration_ns,
        );
        if drain_outcome.needs_rebuild {
            info!(
                "[MediaProducer:{connection_id}] Live settings changed; recreating encoder \
                 (fps={}, video_quality={}, enable_dirty_rect={})",
                merged_settings.video_fps,
                merged_settings.video_quality,
                merged_settings.enable_dirty_rect
            );
            encoder = match build_encoder(
                &merged_settings,
                &display_info_for_size(&display_info, encoder_init_size),
            ) {
                Ok(encoder) => encoder,
                Err(error) => {
                    report_prepare_failed(
                        &video_state,
                        &error_tx,
                        &connection_id,
                        &payload.connection_epoch,
                        payload.video_generation,
                        encoder_id,
                        encoder_init_size,
                        format!("{error}"),
                    );
                    return Ok(());
                }
            };
            next_pass_is_idr = true;
            rebuild_pending = true;
            // Reset throttle so the new encoder's first IDR is
            // emitted on the very next non-heartbeat frame, not
            // delayed by `frame_interval`.
            last_emit_for_throttle = std::time::Instant::now()
                .checked_sub(frame_interval)
                .unwrap_or_else(std::time::Instant::now);
        }
        if drain_outcome.live_settings_applied {
            // A correlated live-settings request is complete once the
            // worker has consumed its directives. Some directives
            // rebuild the encoder; cursor and dirty-rect updates do not,
            // but both paths must emit the same terminal confirmation so
            // the daemon does not time out and roll back a successful
            // update.
            report_streaming(
                &error_tx,
                &connection_id,
                &payload.connection_epoch,
                payload.video_generation,
                encoder_id,
                encoder_init_size,
            );
        }
        // Bitrate-cap directives apply *after* a potential rebuild so
        // a batch carrying both a quality change and a cap lands on
        // the new encoder. Without a fresh directive, a rebuild
        // replays the connection's current cap (the new encoder
        // starts at its initial ceiling).
        match drain_outcome.cap_directive {
            Some(directive) => {
                if !encoder.set_bitrate_cap(directive) {
                    debug!(
                        "[MediaProducer:{connection_id}] bitrate cap directive {directive:?} not \
                         applied (encoder unsupported or reconfig failed)"
                    );
                }
                current_cap_kbps = directive;
            }
            None if drain_outcome.needs_rebuild => {
                replay_bitrate_cap(&mut encoder, current_cap_kbps, &connection_id);
            }
            None => {}
        }

        if keyframe_requested.swap(false, Ordering::Relaxed) {
            info!(
                "[MediaProducer:{connection_id}] Keyframe requested; recreating encoder so the \
                 next encode pass emits an IDR"
            );
            encoder = match build_encoder(
                &merged_settings,
                &display_info_for_size(&display_info, encoder_init_size),
            ) {
                Ok(encoder) => encoder,
                Err(error) => {
                    report_prepare_failed(
                        &video_state,
                        &error_tx,
                        &connection_id,
                        &payload.connection_epoch,
                        payload.video_generation,
                        encoder_id,
                        encoder_init_size,
                        format!("{error}"),
                    );
                    return Ok(());
                }
            };
            replay_bitrate_cap(&mut encoder, current_cap_kbps, &connection_id);
            next_pass_is_idr = true;
            rebuild_pending = true;
            last_emit_for_throttle = std::time::Instant::now()
                .checked_sub(frame_interval)
                .unwrap_or_else(std::time::Instant::now);
        }

        // Cursor sync: the shared capture loop is hard-pinned to
        // SyncNative, so cursor metadata is always present (when the
        // backend has an update). Per-connection `show_mouse`
        // decides whether to forward it on this connection's
        // dedicated `cursor_sync_event` DC. This is how two browsers
        // sharing a capture can independently choose to display or
        // suppress the cursor.
        if should_emit_cursor(
            merged_settings.show_mouse,
            shared_frame.cursor_update.as_ref(),
            &mut last_cursor_delivery,
        ) && let Some(cursor) = &shared_frame.cursor_update
        {
            match serde_json::to_vec(cursor) {
                Ok(bytes) => {
                    let payload = desk_ipc_protocol::message::CursorDataPayload {
                        connection_id: connection_id.clone(),
                        data: bytes,
                    };
                    if error_tx.send(WorkerToService::CursorData(payload)).is_err() {
                        debug!(
                            "[MediaProducer:{connection_id}] event pipe closed; \
                             cursor IPC will not flow"
                        );
                    }
                }
                Err(e) => {
                    warn!("[MediaProducer:{connection_id}] failed to serialise cursor update: {e}");
                }
            }
        }

        let now = std::time::Instant::now();

        if !shared_frame.content_changed {
            // Static desktop. Two jobs share these placeholder ticks:
            //
            // - A freshly built encoder holds no picture, so the keyframe
            //   it owes (first start, PLI, settings change) is produced by
            //   encoding the capture's latest content frame again. Without
            //   this a PLI on a static screen is never answered: every PLI
            //   rebuilds the encoder and `encode_cached` stays empty.
            // - Otherwise emit one cached frame per second so the
            //   daemon-side track keeps producing RTP and the browser
            //   decoder does not declare the stream dead.
            let latest = capture_handle
                .latest_content_frame()
                .filter(|frame| latest_frame_fits(frame, encoder_init_size));
            let action = static_tick_action(
                next_pass_is_idr,
                latest.is_some(),
                last_send_time.elapsed(),
                now.duration_since(last_emit_for_throttle),
                frame_interval,
            );
            let (encoded, call) = match (action, latest) {
                (StaticTickAction::Skip, _) => continue,
                (StaticTickAction::ReencodeLatest, Some(frame)) => (
                    // A fresh encoder converts the whole frame on its first
                    // update; dirty rects are irrelevant here.
                    encoder.encode(frame.as_ref() as &dyn ImageInfo, false),
                    "encode(latest content frame)",
                ),
                _ => (encoder.encode_cached(), "encode_cached"),
            };
            let nal_info_vec = match encoded {
                Ok(v) => {
                    consecutive_encode_failures = 0;
                    v
                }
                Err(e) => {
                    if record_encode_failure(&mut consecutive_encode_failures) {
                        report_runtime_failed(
                            &video_state,
                            &error_tx,
                            &connection_id,
                            &payload.connection_epoch,
                            payload.video_generation,
                            encoder_id,
                            encoder_init_size,
                            format!("{call} failed three consecutive times: {e}"),
                        );
                        return Ok(());
                    }
                    warn!(
                        "[MediaProducer:{connection_id}] transient {call} error \
                         ({consecutive_encode_failures}/3): {e}"
                    );
                    continue;
                }
            };
            if rebuild_pending && nal_info_vec.is_empty() {
                warn!(
                    "[MediaProducer:{connection_id}] post-rebuild static tick produced 0 NALs \
                     via {call}; the keyframe stays owed (no content frame of the encoder's \
                     size yet, or the encoder is still buffering)"
                );
            }
            // Heartbeat duration must reflect wall-clock elapsed
            // (~1s under the static-desktop branch above) so the
            // receiver's RTP timestamps stay in sync with wall
            // clock. Subsequent NALs from the same encode pass
            // share the timestamp (duration=0) — they describe
            // the same access unit.
            let actual_duration_ns =
                compute_emit_duration_ns(last_emit_wall, now, frame_duration_ns);
            // Honour the encoder's native frame-type signal: an
            // internal-GOP IDR mid-heartbeat must surface as VideoI so
            // the daemon's paused-write_sample latch (after a worker
            // swap) can clear on a natural IDR, and so host-side I-frame
            // counts match what the browser decoder reports.
            let kind_for_pass = classify_video_frame_kind(&nal_info_vec, next_pass_is_idr);
            let was_idr_flag = next_pass_is_idr;
            settle_keyframe_owed(&mut next_pass_is_idr, nal_info_vec.len());
            let emit_path = if action == StaticTickAction::ReencodeLatest {
                "static-reencode"
            } else {
                "heartbeat"
            };
            for (i, nal) in nal_info_vec.into_iter().enumerate() {
                if rebuild_pending {
                    log_post_rebuild_emit(
                        &connection_id,
                        emit_path,
                        codec,
                        kind_for_pass,
                        was_idr_flag,
                        nal.nal_bytes.as_ref(),
                    );
                    rebuild_pending = false;
                }
                let frame = build_media_frame(
                    &connection_id,
                    &payload.connection_epoch,
                    payload.video_generation,
                    seq,
                    if i == 0 { actual_duration_ns } else { 0 },
                    kind_for_pass,
                    codec,
                    nal.nal_bytes.to_vec(),
                );
                seq += 1;
                if !send_frame_or_stop(
                    &media_sender,
                    &error_tx,
                    &connection_id,
                    frame,
                    &mut stop_rx,
                )
                .await
                {
                    return Ok(());
                }
            }
            last_send_time = now;
            last_emit_wall = Some(now);
            if action == StaticTickAction::ReencodeLatest {
                // Paces repeated re-encodes while an encoder that buffers
                // input has not produced its keyframe yet.
                last_emit_for_throttle = now;
            }
            continue;
        }

        // Resolution change detection: only consult on real content
        // frames (we already passed the heartbeat / no-content guard
        // above). `should_recreate_for_resolution` additionally
        // short-circuits (0,0) defensively in case any backend leaks
        // an EmptyImageInfo placeholder past the content_changed flag.
        if let Some((new_w, new_h)) = should_recreate_for_resolution(
            encoder_init_size,
            (shared_frame.width, shared_frame.height),
        ) {
            info!(
                "[MediaProducer:{connection_id}] Frame resolution changed {:?} -> {:?}; \
                 recreating encoder",
                encoder_init_size,
                (new_w, new_h)
            );
            // Update encoder_init_size FIRST so the synthetic
            // DisplayInfo built below carries the new dimensions.
            encoder_init_size = (new_w, new_h);
            if let Err(reason) = preflight_encoder_dimensions(encoder_id, encoder_init_size) {
                video_state.store(VIDEO_STATE_BLOCKED, Ordering::Release);
                report_dimension_blocked(
                    &error_tx,
                    &connection_id,
                    &payload.connection_epoch,
                    payload.video_generation,
                    encoder_id,
                    encoder_init_size,
                    reason,
                );
                return Ok(());
            }
            encoder = match build_encoder(
                &merged_settings,
                &display_info_for_size(&display_info, encoder_init_size),
            ) {
                Ok(encoder) => encoder,
                Err(error) => {
                    report_prepare_failed(
                        &video_state,
                        &error_tx,
                        &connection_id,
                        &payload.connection_epoch,
                        payload.video_generation,
                        encoder_id,
                        encoder_init_size,
                        format!("{error}"),
                    );
                    return Ok(());
                }
            };
            video_state.store(VIDEO_STATE_STREAMING, Ordering::Release);
            replay_bitrate_cap(&mut encoder, current_cap_kbps, &connection_id);
            report_streaming(
                &error_tx,
                &connection_id,
                &payload.connection_epoch,
                payload.video_generation,
                encoder_id,
                encoder_init_size,
            );
            next_pass_is_idr = true;
            rebuild_pending = true;
            last_emit_for_throttle = std::time::Instant::now()
                .checked_sub(frame_interval)
                .unwrap_or_else(std::time::Instant::now);
        }

        // fps throttle: skip the frame entirely if our last emit was
        // less than `frame_interval` ago. The shared capture loop
        // produces frames at the OS refresh rate; a 30 fps
        // connection effectively takes every other frame at 60 Hz.
        if now.duration_since(last_emit_for_throttle) < frame_interval {
            continue;
        }

        let nal_info_vec = match encoder.encode(
            shared_frame.as_ref() as &dyn ImageInfo,
            merged_settings.enable_dirty_rect,
        ) {
            Ok(v) => {
                consecutive_encode_failures = 0;
                v
            }
            Err(e) => {
                if record_encode_failure(&mut consecutive_encode_failures) {
                    report_runtime_failed(
                        &video_state,
                        &error_tx,
                        &connection_id,
                        &payload.connection_epoch,
                        payload.video_generation,
                        encoder_id,
                        encoder_init_size,
                        format!("encode failed three consecutive times: {e}"),
                    );
                    return Ok(());
                }
                warn!(
                    "[MediaProducer:{connection_id}] transient encode error \
                     ({consecutive_encode_failures}/3): {e}"
                );
                continue;
            }
        };
        // Honour the encoder's native frame-type signal alongside our
        // own `next_pass_is_idr` rebuild marker. With a wider GOP
        // (default 120) the encoder still emits periodic IDRs without
        // any worker-side rebuild — those need to be labelled VideoI
        // so the daemon's paused-write_sample latch can clear on them
        // and host-side keyframe counts align with the browser.
        let kind_for_pass = classify_video_frame_kind(&nal_info_vec, next_pass_is_idr);
        let was_idr_flag = next_pass_is_idr;
        settle_keyframe_owed(&mut next_pass_is_idr, nal_info_vec.len());
        // Same dynamic-duration treatment as the heartbeat path:
        // when broadcast lag (or a paused capture) makes the real
        // gap between emits longer than 1/fps, the receiver's RTP
        // timestamp must reflect that or its jitter buffer drifts
        // ahead of wall clock.
        let actual_duration_ns = compute_emit_duration_ns(last_emit_wall, now, frame_duration_ns);
        let mut frame_echo = if output_is_attributable(encoder.as_ref(), &nal_info_vec) {
            input_echo.take(
                generation,
                shared_frame.capture_started,
                std::time::Instant::now(),
            )
        } else {
            None
        };
        for (i, nal) in nal_info_vec.into_iter().enumerate() {
            if rebuild_pending {
                log_post_rebuild_emit(
                    &connection_id,
                    "encode",
                    codec,
                    kind_for_pass,
                    was_idr_flag,
                    nal.nal_bytes.as_ref(),
                );
                rebuild_pending = false;
            }
            let frame = build_media_frame(
                &connection_id,
                &payload.connection_epoch,
                payload.video_generation,
                seq,
                if i == 0 { actual_duration_ns } else { 0 },
                kind_for_pass,
                codec,
                nal.nal_bytes.to_vec(),
            );
            let frame = MediaFrame {
                input_echo: frame_echo.take(),
                ..frame
            };
            seq += 1;
            if !send_frame_or_stop(
                &media_sender,
                &error_tx,
                &connection_id,
                frame,
                &mut stop_rx,
            )
            .await
            {
                return Ok(());
            }
        }
        last_send_time = now;
        last_emit_wall = Some(now);
        last_emit_for_throttle = now;
    }

    info!("[MediaProducer:{connection_id}] Pipeline exiting (stop_flag observed)");
    Ok(())
}

/// Upper bound on the startup wait for a frame carrying real
/// dimensions. Ten times the 500ms frame-wait budget both Windows
/// backends use, so it spans several placeholder ticks on a fully
/// static desktop without leaving a genuinely dead capture hanging.
const FIRST_SIZED_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

/// Outcome of [`wait_for_first_sized_frame`]. `Stopped` and `TimedOut`
/// are kept apart on purpose: a stop is an orderly teardown and must
/// stay silent, while a timeout is a real "we cannot start video"
/// condition the browser has to be told about.
enum FirstSizedFrame {
    Frame(Arc<SharedFrame>),
    Stopped,
    TimedOut,
}

/// Bounded wait for the first frame that carries real dimensions.
///
/// Only reached when the capture backend has published no usable
/// geometry at subscribe time. Placeholder frames (the static-desktop
/// heartbeat ticks) are skipped rather than treated as a size, which is
/// the whole point of the wait.
async fn wait_for_first_sized_frame(
    connection_id: &str,
    frame_rx: &mut broadcast::Receiver<Arc<SharedFrame>>,
    stop_rx: &mut watch::Receiver<bool>,
) -> FirstSizedFrame {
    let deadline = tokio::time::sleep(FIRST_SIZED_FRAME_TIMEOUT);
    tokio::pin!(deadline);
    loop {
        if *stop_rx.borrow() {
            return FirstSizedFrame::Stopped;
        }
        let next_frame = tokio::select! {
            biased;
            _ = stop_rx.changed() => return FirstSizedFrame::Stopped,
            _ = &mut deadline => {
                warn!(
                    "[MediaProducer:{connection_id}] no sized frame within \
                     {FIRST_SIZED_FRAME_TIMEOUT:?}; cannot determine encoder input size"
                );
                return FirstSizedFrame::TimedOut;
            }
            frame = frame_rx.recv() => frame,
        };
        match next_frame {
            Ok(frame) if frame.width > 0 && frame.height > 0 => {
                return FirstSizedFrame::Frame(frame);
            }
            // Placeholder tick — carries no size, keep waiting.
            Ok(_) => continue,
            // Falling behind while waiting for *any* sized frame is
            // harmless: the next recv still yields the newest ones.
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => {
                warn!(
                    "[MediaProducer:{connection_id}] shared-capture broadcast closed while \
                     waiting for the first sized frame"
                );
                return FirstSizedFrame::Stopped;
            }
        }
    }
}

fn preflight_encoder_dimensions(
    encoder_id: Option<VideoEncoderId>,
    size: (u32, u32),
) -> Result<EncoderCompatibility, EncoderCompatibilityError> {
    let Some(encoder_id) = encoder_id else {
        return Ok(EncoderCompatibility::RuntimeProbeRequired);
    };
    let capability = VideoEncoderCapability::for_id(encoder_id);
    check_encoder_input(Resolution::new(size.0, size.1), &capability.input_support)
}

pub(super) fn record_encode_failure(consecutive_failures: &mut u8) -> bool {
    *consecutive_failures = consecutive_failures.saturating_add(1);
    *consecutive_failures >= 3
}

pub(super) fn report_dimension_blocked(
    error_tx: &mpsc::UnboundedSender<WorkerToService>,
    connection_id: &str,
    connection_epoch: &str,
    video_generation: u32,
    encoder_id: Option<VideoEncoderId>,
    size: (u32, u32),
    reason: EncoderCompatibilityError,
) {
    let source_resolution = Resolution::new(size.0, size.1);
    let capabilities = capabilities_for_encoder_names(list_video_encoder());
    let message = format!(
        "video encoder preflight blocked: encoder={encoder_id:?}, source={}x{}, reason={reason:?}",
        size.0, size.1
    );
    warn!("[MediaProducer:{connection_id}] {message}");
    let _ = error_tx.send(WorkerToService::MediaPipelineState(
        MediaPipelineStatePayload {
            connection_id: connection_id.to_string(),
            connection_epoch: connection_epoch.to_string(),
            video_generation,
            data: MediaPipelineStateData::blocked_dimensions(
                encoder_id,
                source_resolution,
                compatible_encoders(source_resolution, &capabilities),
                message,
            ),
        },
    ));
}

#[allow(
    clippy::too_many_arguments,
    reason = "explicit per-call inputs shared by platform backends; grouping them is a separate refactor"
)]
pub(super) fn report_prepare_failed(
    video_state: &AtomicU8,
    error_tx: &mpsc::UnboundedSender<WorkerToService>,
    connection_id: &str,
    connection_epoch: &str,
    video_generation: u32,
    encoder_id: Option<VideoEncoderId>,
    size: (u32, u32),
    message: String,
) {
    video_state.store(VIDEO_STATE_FAILED, Ordering::Release);
    let message = format!(
        "video encoder prepare failed: encoder={encoder_id:?}, source={}x{}: {message}",
        size.0, size.1
    );
    error!("[MediaProducer:{connection_id}] {message}");
    let _ = error_tx.send(WorkerToService::MediaPipelineState(
        MediaPipelineStatePayload {
            connection_id: connection_id.to_string(),
            connection_epoch: connection_epoch.to_string(),
            video_generation,
            data: MediaPipelineStateData {
                phase: MediaPipelinePhase::Failed,
                encoder: encoder_id,
                source_resolution: Some(Resolution::new(size.0, size.1)),
                compatible_encoders: Vec::new(),
                reason_code: Some(DeskErrorCode::VIDEO_ENCODER_PREPARE_FAILED),
                message: Some(message),
            },
        },
    ));
}

#[allow(
    clippy::too_many_arguments,
    reason = "explicit per-call inputs shared by platform backends; grouping them is a separate refactor"
)]
pub(super) fn report_runtime_failed(
    video_state: &AtomicU8,
    error_tx: &mpsc::UnboundedSender<WorkerToService>,
    connection_id: &str,
    connection_epoch: &str,
    video_generation: u32,
    encoder_id: Option<VideoEncoderId>,
    size: (u32, u32),
    message: String,
) {
    video_state.store(VIDEO_STATE_FAILED, Ordering::Release);
    error!("[MediaProducer:{connection_id}] {message}");
    let _ = error_tx.send(WorkerToService::MediaPipelineState(
        MediaPipelineStatePayload {
            connection_id: connection_id.to_string(),
            connection_epoch: connection_epoch.to_string(),
            video_generation,
            data: MediaPipelineStateData {
                phase: MediaPipelinePhase::Failed,
                encoder: encoder_id,
                source_resolution: Some(Resolution::new(size.0, size.1)),
                compatible_encoders: Vec::new(),
                reason_code: Some(DeskErrorCode::VIDEO_PIPELINE_RUNTIME_FAILED),
                message: Some(message),
            },
        },
    ));
}

fn report_streaming(
    error_tx: &mpsc::UnboundedSender<WorkerToService>,
    connection_id: &str,
    connection_epoch: &str,
    video_generation: u32,
    encoder_id: Option<VideoEncoderId>,
    size: (u32, u32),
) {
    let _ = error_tx.send(WorkerToService::MediaPipelineState(
        MediaPipelineStatePayload {
            connection_id: connection_id.to_string(),
            connection_epoch: connection_epoch.to_string(),
            video_generation,
            data: MediaPipelineStateData {
                phase: MediaPipelinePhase::Streaming,
                encoder: encoder_id,
                source_resolution: Some(Resolution::new(size.0, size.1)),
                compatible_encoders: Vec::new(),
                reason_code: None,
                message: None,
            },
        },
    ));
}

#[cfg(test)]
mod cursor_tests {
    use super::*;
    use desk_capture_engine::model::image_capture::CursorSyncData;

    fn cursor(shape_id: u64) -> CursorSyncData {
        CursorSyncData {
            base64_png: "png".to_string(),
            hotspot_x: 1,
            hotspot_y: 2,
            visible: true,
            shape_id,
            screen_width: 1920,
            screen_height: 1080,
            embedded: false,
        }
    }

    #[test]
    fn cached_cursor_is_sent_once_per_connection_and_replayed_after_reenable() {
        let current = cursor(7);
        let mut last = None;
        assert!(should_emit_cursor(true, Some(&current), &mut last));
        assert!(!should_emit_cursor(true, Some(&current), &mut last));
        assert!(!should_emit_cursor(false, Some(&current), &mut last));
        assert!(should_emit_cursor(true, Some(&current), &mut last));
    }

    #[test]
    fn cursor_shape_change_is_forwarded() {
        let first = cursor(7);
        let second = cursor(8);
        let mut last = None;
        assert!(should_emit_cursor(true, Some(&first), &mut last));
        assert!(should_emit_cursor(true, Some(&second), &mut last));
    }
}
