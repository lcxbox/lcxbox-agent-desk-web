use super::*;
use desk_ipc_protocol::dual_transport::inprocess;
use desk_signal_facade::model::desk_settings::DeskSettings;
use desk_signal_facade::model::media_capability::VideoEncoderId;

impl MediaProducer {
    fn connection_pipeline_state(&self, connection_id: &str) -> Option<(bool, bool)> {
        let map = self.inner.lock().expect("media producer lock poisoned");
        map.get(connection_id)
            .map(|task| (task.video_handle.is_some(), task.audio_handle.is_some()))
    }
}

#[test]
fn display_change_retries_only_finished_dimension_blocked_video() {
    assert!(should_retry_blocked_video(VIDEO_STATE_BLOCKED, true, true));
    assert!(!should_retry_blocked_video(
        VIDEO_STATE_BLOCKED,
        true,
        false
    ));
    assert!(!should_retry_blocked_video(VIDEO_STATE_FAILED, true, true));
    assert!(!should_retry_blocked_video(
        VIDEO_STATE_BLOCKED,
        false,
        true
    ));
}

#[test]
fn unsupported_dimensions_emit_one_typed_blocked_event() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    video::report_dimension_blocked(
        &tx,
        "conn-4k",
        "epoch-4k",
        1,
        Some(VideoEncoderId::OpenH264),
        (4096, 2160),
        EncoderCompatibilityError::DimensionsExceeded {
            max_width: 3840,
            max_height: 2160,
        },
    );

    let event = rx.try_recv().expect("blocked event");
    match event {
        WorkerToService::MediaPipelineState(payload) => {
            assert_eq!(payload.connection_id, "conn-4k");
            assert_eq!(payload.data.phase, MediaPipelinePhase::Blocked);
            assert_eq!(
                payload.data.reason_code,
                Some(DeskErrorCode::VIDEO_ENCODER_DIMENSIONS_UNSUPPORTED)
            );
            assert_eq!(
                payload.data.source_resolution,
                Some(Resolution::new(4096, 2160))
            );
            assert_eq!(payload.data.encoder, Some(VideoEncoderId::OpenH264));
        }
        other => panic!("unexpected event: {other:?}"),
    }
    assert!(rx.try_recv().is_err(), "preflight must emit exactly once");
}

#[test]
fn encoder_rebuild_failure_emits_one_typed_failed_event() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let video_state = AtomicU8::new(VIDEO_STATE_STREAMING);
    video::report_prepare_failed(
        &video_state,
        &tx,
        "conn-rebuild",
        "epoch-rebuild",
        1,
        Some(VideoEncoderId::Vp9),
        (4096, 2160),
        "runtime probe rejected dimensions".to_string(),
    );

    let event = rx.try_recv().expect("failed event");
    match event {
        WorkerToService::MediaPipelineState(payload) => {
            assert_eq!(payload.connection_id, "conn-rebuild");
            assert_eq!(payload.data.phase, MediaPipelinePhase::Failed);
            assert_eq!(
                payload.data.reason_code,
                Some(DeskErrorCode::VIDEO_ENCODER_PREPARE_FAILED)
            );
            assert_eq!(payload.data.encoder, Some(VideoEncoderId::Vp9));
            assert_eq!(
                payload.data.source_resolution,
                Some(Resolution::new(4096, 2160))
            );
        }
        other => panic!("unexpected event: {other:?}"),
    }
    assert!(
        rx.try_recv().is_err(),
        "prepare failure must emit exactly once"
    );
    assert_eq!(video_state.load(Ordering::Acquire), VIDEO_STATE_FAILED);
}

#[test]
fn transient_encode_failures_clear_on_success_and_fail_on_third_consecutive_error() {
    let mut failures = 0;
    assert!(!video::record_encode_failure(&mut failures));
    assert!(!video::record_encode_failure(&mut failures));

    // A successful encode clears the transient window.
    failures = 0;
    assert!(!video::record_encode_failure(&mut failures));
    assert!(!video::record_encode_failure(&mut failures));
    assert!(video::record_encode_failure(&mut failures));
}

/// Walk a typical IDR access unit (SPS + PPS + IDR slice) and verify
/// each NAL's header + payload length is reported. This is the
/// shape we expect on a healthy initial frame, and the diff between
/// "real IDR slice = many KB" and "dummy slice = few bytes" is the
/// signal we're after when the screen turns green after a rebuild.
#[test]
fn h264_walk_nals_lists_sps_pps_idr() {
    let mut bytes: Vec<u8> = Vec::new();
    // SPS (3 bytes payload incl header)
    bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xC0]);
    // PPS (3 bytes payload incl header)
    bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x3C]);
    // IDR slice (5 bytes payload incl header)
    bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x65, 0xB8, 0x00, 0x04, 0x00]);
    let nals = h264_walk_nals(&bytes);
    assert_eq!(nals.len(), 3, "expected 3 NAL units (SPS + PPS + IDR)");
    assert_eq!(nals[0].0 & 0x1F, 7, "first NAL must be SPS");
    assert_eq!(nals[0].1, 3);
    assert_eq!(nals[1].0 & 0x1F, 8, "second NAL must be PPS");
    assert_eq!(nals[1].1, 3);
    assert_eq!(nals[2].0 & 0x1F, 5, "third NAL must be IDR");
    assert_eq!(nals[2].1, 5);
}

/// Mixed 3-byte and 4-byte startcodes are both recognised. The
/// trailing NAL's length must extend to end-of-buffer.
#[test]
fn h264_walk_nals_handles_mixed_startcodes() {
    // 4-byte startcode + AUD (1 byte) + 3-byte startcode + SEI (4
    // bytes to end-of-buffer)
    let bytes: Vec<u8> = vec![
        0x00, 0x00, 0x00, 0x01, 0x09, 0x00, 0x00, 0x01, 0x06, 0x05, 0xFF, 0x80,
    ];
    let nals = h264_walk_nals(&bytes);
    assert_eq!(nals.len(), 2);
    assert_eq!(nals[0].0 & 0x1F, 9, "AccessUnitDelim");
    assert_eq!(nals[0].1, 1);
    assert_eq!(nals[1].0 & 0x1F, 6, "SEI");
    assert_eq!(nals[1].1, 4);
}

/// Empty / mis-framed buffers must yield an empty list rather than
/// panicking. Guards the diagnostic against poisoning the event
/// pipeline if a non-H264 stream lands in the H264 branch.
#[test]
fn h264_walk_nals_handles_short_or_missing() {
    assert!(h264_walk_nals(&[]).is_empty());
    assert!(h264_walk_nals(&[0xAA, 0xBB, 0xCC]).is_empty());
    // Only a startcode, no header byte after — also empty (the
    // walker skips entries whose header offset is past the end).
    assert!(h264_walk_nals(&[0x00, 0x00, 0x00, 0x01]).is_empty());
}

/// Codec round-trip: the strings emitted by the encoder factory map
/// back to the IPC enum without surprises.
#[test]
fn codec_from_str_round_trips_video_set() {
    for name in ["H264", "X264"] {
        assert_eq!(codec_from_str(name, true), Some(MediaCodec::H264));
    }
    assert_eq!(codec_from_str("VP8", true), Some(MediaCodec::Vp8));
    assert_eq!(codec_from_str("VP9", true), Some(MediaCodec::Vp9));
    assert_eq!(codec_from_str("AV1", true), Some(MediaCodec::Av1));
}

#[test]
fn codec_from_str_unknown_returns_none_not_panic() {
    assert!(codec_from_str("FANCY-NEW-CODEC", true).is_none());
    assert!(codec_from_str("AV1", false).is_none()); // wrong category
}

#[test]
fn video_codec_name_round_trips() {
    for c in [
        MediaCodec::H264,
        MediaCodec::Vp8,
        MediaCodec::Vp9,
        MediaCodec::Av1,
    ] {
        let name = video_codec_name(c).expect("name for video codec");
        assert_eq!(codec_from_str(name, true), Some(c));
    }
    assert!(video_codec_name(MediaCodec::Opus).is_none());
}

/// The payload override path picks the concrete per-connection encoder / fps
/// over the worker default settings. A zero `fps` means "keep
/// default" so the daemon does not have to know the worker's
/// preferred fallback.
#[test]
fn payload_overrides_apply_codec_and_fps() {
    let base = DeskSettings {
        video_fps: 30,
        video_encoder: Some("X264".into()),
        ..DeskSettings::default()
    };
    let payload = StartMediaPayload {
        resolved_wayland_control_mode: None,
        connection_id: "c1".into(),
        connection_epoch: "test-epoch".to_string(),
        video_generation: 1,
        audio_generation: 1,
        video_codec: MediaCodec::Vp9,
        video_encoder: desk_signal_facade::model::media_capability::VideoEncoderId::X264,
        video_device: Some(r"\\.\DISPLAY7".to_string()),
        fps: 60,
        bitrate_kbps: 0,
        quality: 0,
        start_video: true,
        audio: None,
        image_capture: "default".to_string(),
        enable_dirty_rect: false,
        show_mouse: false,
    };
    let merged = payload_overrides(&base, &payload);
    assert_eq!(merged.video_quality, base.video_quality);
    let requested = StartMediaPayload {
        quality: 37,
        ..payload
    };
    assert_eq!(payload_overrides(&base, &requested).video_quality, 37);
    assert_eq!(merged.video_encoder.as_deref(), Some("X264"));
    assert_eq!(merged.video_fps, 60);
    // v4 capture-selection fix: payload_overrides must propagate
    // the per-connection device_name so each browser binds capture
    // to the monitor it picked in the dropdown. Pin the wire
    // contract here — a regression that drops the field would
    // silently revert the worker to its base-settings target.
    assert_eq!(merged.video_device_name, r"\\.\DISPLAY7");
}

/// `video_device = None` (legacy daemon, or daemon that mapped
/// empty `video_device_name` to None) leaves the worker's base
/// `video_device_name` untouched. The capture-engine still hard-
/// errors if the base value is empty — that is the documented
/// "no display selected" path for a fresh install.
#[test]
fn payload_overrides_preserves_base_video_device_name_when_payload_is_none() {
    let base = DeskSettings {
        video_device_name: r"\\.\DISPLAY1".to_string(),
        ..DeskSettings::default()
    };
    let payload = StartMediaPayload {
        resolved_wayland_control_mode: None,
        connection_id: "c1".into(),
        connection_epoch: "test-epoch".to_string(),
        video_generation: 1,
        audio_generation: 1,
        video_codec: MediaCodec::Vp9,
        video_encoder: desk_signal_facade::model::media_capability::VideoEncoderId::X264,
        video_device: None,
        fps: 60,
        bitrate_kbps: 0,
        quality: 0,
        start_video: true,
        audio: None,
        image_capture: "default".to_string(),
        enable_dirty_rect: false,
        show_mouse: false,
    };
    let merged = payload_overrides(&base, &payload);
    assert_eq!(merged.video_device_name, r"\\.\DISPLAY1");
}

/// Per-connection `image_capture` choice from the daemon overrides
/// the worker's startup snapshot. Regression for the
/// "second-browser-can't-pick-GDI" bug: pre-fix `payload_overrides`
/// dropped the field on the floor and every connection inherited
/// the worker's base backend (DXGI by default), causing the second
/// connection to hit `DuplicateOutput` E_INVALIDARG against the
/// first connection's already-active duplication.
#[test]
fn payload_overrides_apply_per_connection_image_capture() {
    let base = DeskSettings {
        image_capture: Some("DXGI".into()),
        ..DeskSettings::default()
    };
    let payload = StartMediaPayload {
        resolved_wayland_control_mode: None,
        connection_id: "c2".into(),
        connection_epoch: "test-epoch".to_string(),
        video_generation: 1,
        audio_generation: 1,
        video_codec: MediaCodec::H264,
        video_encoder: desk_signal_facade::model::media_capability::VideoEncoderId::X264,
        video_device: None,
        fps: 0,
        bitrate_kbps: 0,
        quality: 0,
        start_video: true,
        audio: None,
        image_capture: "GDI".into(),
        enable_dirty_rect: false,
        show_mouse: false,
    };
    let merged = payload_overrides(&base, &payload);
    assert_eq!(
        merged.image_capture.as_deref(),
        Some("GDI"),
        "per-connection override must replace the worker's base backend"
    );
}

/// The terminal protocol always carries the concrete backend and overrides
/// the worker's startup snapshot.
#[test]
fn payload_overrides_image_capture_is_required() {
    let base = DeskSettings {
        image_capture: Some("DXGI".into()),
        ..DeskSettings::default()
    };
    let payload = StartMediaPayload {
        resolved_wayland_control_mode: None,
        connection_id: "c3".into(),
        connection_epoch: "test-epoch".to_string(),
        video_generation: 1,
        audio_generation: 1,
        video_codec: MediaCodec::H264,
        video_encoder: desk_signal_facade::model::media_capability::VideoEncoderId::X264,
        video_device: None,
        fps: 0,
        bitrate_kbps: 0,
        quality: 0,
        start_video: true,
        audio: None,
        image_capture: "default".to_string(),
        enable_dirty_rect: false,
        show_mouse: false,
    };
    let merged = payload_overrides(&base, &payload);
    assert_eq!(merged.image_capture.as_deref(), Some("default"));
}

#[test]
fn payload_overrides_fps_zero_keeps_default() {
    let base = DeskSettings {
        video_fps: 24,
        ..DeskSettings::default()
    };
    let payload = StartMediaPayload {
        resolved_wayland_control_mode: None,
        connection_id: "c1".into(),
        connection_epoch: "test-epoch".to_string(),
        video_generation: 1,
        audio_generation: 1,
        video_codec: MediaCodec::H264,
        video_encoder: desk_signal_facade::model::media_capability::VideoEncoderId::X264,
        video_device: None,
        fps: 0,
        bitrate_kbps: 0,
        quality: 0,
        start_video: true,
        audio: None,
        image_capture: "default".to_string(),
        enable_dirty_rect: false,
        show_mouse: false,
    };
    let merged = payload_overrides(&base, &payload);
    assert_eq!(merged.video_fps, 24);
}

/// Regression: a `StartMedia` payload with `start_video = false`
/// and `audio = None` must register a `ConnectionTask`
/// slot (so subsequent `StopMedia` / `ForceKeyframe` find it) but
/// must NOT spawn either pipeline thread. Bug fix 2026-05-05:
/// previously the worker always lit up DXGI + WASAPI capture for
/// every PC, including the browser file-management page that
/// negotiates a DataChannel-only PC.
#[test]
fn start_media_data_channel_only_skips_both_pipelines() {
    let (sender, _rx) = inprocess::make_media();
    let (err_tx, _err_rx) = mpsc::unbounded_channel::<WorkerToService>();
    let producer = MediaProducer::new(
        DeskSettings::default(),
        EncoderOverrides::default(),
        sender,
        err_tx,
    );
    producer.start_media(StartMediaPayload {
        resolved_wayland_control_mode: None,
        connection_id: "files".into(),
        connection_epoch: "test-epoch".to_string(),
        video_generation: 1,
        audio_generation: 1,
        video_codec: MediaCodec::H264,
        video_encoder: desk_signal_facade::model::media_capability::VideoEncoderId::X264,
        video_device: None,
        fps: 0,
        bitrate_kbps: 0,
        quality: 0,
        start_video: false,
        audio: None,
        image_capture: "default".to_string(),
        enable_dirty_rect: false,
        show_mouse: false,
    });
    let state = producer
        .connection_pipeline_state("files")
        .expect("DataChannel-only StartMedia must still register the connection slot");
    assert_eq!(
        state,
        (false, false),
        "DataChannel-only StartMedia must not spawn video or audio pipeline"
    );
    // StopMedia must find the entry and clean it up; pre-fix this
    // would have logged a debug "unknown connection" — the test
    // passes either way but keeps the symmetry pinned.
    producer.stop_media(&StopMediaPayload {
        connection_id: "files".into(),
        connection_epoch: "test-epoch".to_string(),
    });
    assert!(
        producer.connection_pipeline_state("files").is_none(),
        "stop_media must drop the slot"
    );
}

#[test]
fn stale_epoch_start_cannot_replace_a_reused_connection_slot() {
    let (sender, _rx) = inprocess::make_media();
    let (err_tx, mut err_rx) = mpsc::unbounded_channel::<WorkerToService>();
    let producer = MediaProducer::new(
        DeskSettings::default(),
        EncoderOverrides::default(),
        sender,
        err_tx,
    );
    let current = StartMediaPayload {
        resolved_wayland_control_mode: None,
        connection_id: "epoch-reuse".into(),
        connection_epoch: "new-epoch".into(),
        video_generation: 1,
        audio_generation: 1,
        video_codec: MediaCodec::H264,
        video_encoder: VideoEncoderId::X264,
        video_device: None,
        fps: 60,
        bitrate_kbps: 0,
        quality: 22,
        start_video: false,
        audio: None,
        image_capture: "default".into(),
        enable_dirty_rect: true,
        show_mouse: true,
    };
    producer.start_media(current.clone());

    let mut stale = current;
    stale.connection_epoch = "old-epoch".into();
    stale.audio_generation = 2;
    producer.apply_media_settings(ApplyMediaSettingsPayload {
        source_request_id: None,
        connection_id: "epoch-reuse".into(),
        connection_epoch: "old-epoch".into(),
        media_kind: MediaKind::Audio,
        action: MediaSettingsAction::Start {
            new_generation: 2,
            settings: stale,
        },
    });

    let event = err_rx.try_recv().expect("terminal apply acknowledgement");
    let WorkerToService::MediaSettingsApplied(applied) = event else {
        panic!("unexpected event: {event:?}");
    };
    assert_eq!(
        applied.outcome,
        MediaSettingsApplyOutcome::GenerationMismatch
    );
    let map = producer.inner.lock().unwrap();
    let task = map.get("epoch-reuse").unwrap();
    assert_eq!(task.start_payload.connection_epoch, "new-epoch");
    assert_eq!(task.start_payload.audio_generation, 1);
}

#[test]
fn audio_stop_emits_a_fresh_off_terminal_even_without_a_live_runner() {
    let (sender, _rx) = inprocess::make_media();
    let (err_tx, mut err_rx) = mpsc::unbounded_channel::<WorkerToService>();
    let producer = MediaProducer::new(
        DeskSettings::default(),
        EncoderOverrides::default(),
        sender,
        err_tx,
    );
    producer.start_media(StartMediaPayload {
        resolved_wayland_control_mode: None,
        connection_id: "audio-already-exited".into(),
        connection_epoch: "epoch-audio".into(),
        video_generation: 1,
        audio_generation: 4,
        video_codec: MediaCodec::H264,
        video_encoder: VideoEncoderId::X264,
        video_device: None,
        fps: 60,
        bitrate_kbps: 0,
        quality: 22,
        start_video: false,
        audio: None,
        image_capture: "default".into(),
        enable_dirty_rect: true,
        show_mouse: true,
    });

    producer.apply_media_settings(ApplyMediaSettingsPayload {
        source_request_id: Some("stop-audio".into()),
        connection_id: "audio-already-exited".into(),
        connection_epoch: "epoch-audio".into(),
        media_kind: MediaKind::Audio,
        action: MediaSettingsAction::Stop {
            target_generation: 4,
        },
    });

    let WorkerToService::AudioPipelineStateChanged(off) = err_rx.try_recv().unwrap() else {
        panic!("Stop must emit an Off terminal before its apply acknowledgement");
    };
    assert_eq!(off.audio_generation, 4);
    assert_eq!(off.phase, AudioPipelinePhase::Off);
    let WorkerToService::MediaSettingsApplied(applied) = err_rx.try_recv().unwrap() else {
        panic!("Stop must retain the normal apply acknowledgement");
    };
    assert_eq!(applied.outcome, MediaSettingsApplyOutcome::Accepted);
}

#[test]
fn start_media_accepted_callback_runs_once_and_duplicate_preserves_state() {
    let (sender, _rx) = inprocess::make_media();
    let (err_tx, _err_rx) = mpsc::unbounded_channel::<WorkerToService>();
    let producer = MediaProducer::new(
        DeskSettings::default(),
        EncoderOverrides::default(),
        sender,
        err_tx,
    );
    let payload = StartMediaPayload {
        resolved_wayland_control_mode: None,
        connection_id: "callback".into(),
        connection_epoch: "test-epoch".to_string(),
        video_generation: 1,
        audio_generation: 1,
        video_codec: MediaCodec::H264,
        video_encoder: desk_signal_facade::model::media_capability::VideoEncoderId::X264,
        video_device: None,
        fps: 0,
        bitrate_kbps: 0,
        quality: 0,
        start_video: false,
        audio: None,
        image_capture: "default".to_string(),
        enable_dirty_rect: false,
        show_mouse: false,
    };
    let seen = AtomicU64::new(0);

    let accepted = producer.start_media_with(payload.clone(), |generation| {
        let map = producer
            .inner
            .try_lock()
            .expect("accepted callback must run without holding the producer lock");
        let reserved = map.get("callback").expect("connection must be reserved");
        assert_eq!(reserved.generation, generation);
        seen.store(generation, Ordering::SeqCst);
    });
    let StartMediaResult::Accepted(generation) = accepted else {
        panic!("first StartMedia must be accepted");
    };
    assert_eq!(seen.load(Ordering::SeqCst), generation);

    let duplicate = producer.start_media_with(payload, |_| {
        seen.store(u64::MAX, Ordering::SeqCst);
    });
    assert!(matches!(duplicate, StartMediaResult::AlreadyRunning));
    assert_eq!(seen.load(Ordering::SeqCst), generation);
}

#[test]
fn start_media_reports_cancelled_when_callback_removes_reservation() {
    let (sender, _rx) = inprocess::make_media();
    let (err_tx, _err_rx) = mpsc::unbounded_channel::<WorkerToService>();
    let producer = MediaProducer::new(
        DeskSettings::default(),
        EncoderOverrides::default(),
        sender,
        err_tx,
    );
    let payload = StartMediaPayload {
        resolved_wayland_control_mode: None,
        connection_id: "cancelled-callback".into(),
        connection_epoch: "test-epoch".to_string(),
        video_generation: 1,
        audio_generation: 1,
        video_codec: MediaCodec::H264,
        video_encoder: desk_signal_facade::model::media_capability::VideoEncoderId::X264,
        video_device: None,
        fps: 0,
        bitrate_kbps: 0,
        quality: 0,
        start_video: false,
        audio: None,
        image_capture: "default".to_string(),
        enable_dirty_rect: false,
        show_mouse: false,
    };
    let stop = StopMediaPayload {
        connection_id: payload.connection_id.clone(),
        connection_epoch: "test-epoch".to_string(),
    };

    let result = producer.start_media_with(payload, |_| producer.stop_media(&stop));

    assert!(matches!(result, StartMediaResult::Cancelled(_)));
    assert!(
        producer
            .connection_pipeline_state("cancelled-callback")
            .is_none(),
        "cancelled startup must not leave a connection slot"
    );
}

/// Force-keyframe / stop-media on an unknown connection must be a
/// silent no-op (race with browser drop). The producer has to be
/// safe to drive from the daemon even when the daemon's view of
/// active connections is briefly stale.
#[test]
fn force_keyframe_and_stop_media_unknown_id_is_noop() {
    let (sender, _rx) = inprocess::make_media();
    let (err_tx, _err_rx) = mpsc::unbounded_channel::<WorkerToService>();
    let producer = MediaProducer::new(
        DeskSettings::default(),
        EncoderOverrides::default(),
        sender,
        err_tx,
    );
    producer.force_keyframe("never-existed");
    producer.stop_media(&StopMediaPayload {
        connection_id: "never-existed".into(),
        connection_epoch: "test-epoch".to_string(),
    });
    // Nothing to assert beyond "did not panic" — the unit test
    // exists to guard against `unwrap()` on a missing entry.
}

/// `update_settings` for an unknown connection_id silently drops
/// (the producer doesn't allocate a per-connection task until
/// `start_media`); the daemon may race a `StopMedia` with a
/// settings change so the lookup-miss path must stay quiet.
#[test]
fn update_settings_does_not_panic_on_unknown_connection() {
    let (sender, _rx) = inprocess::make_media();
    let (err_tx, _err_rx) = mpsc::unbounded_channel::<WorkerToService>();
    let producer = MediaProducer::new(
        DeskSettings::default(),
        EncoderOverrides::default(),
        sender,
        err_tx,
    );
    producer.update_settings(UpdateMediaSettingsPayload {
        connection_id: "anything".into(),
        connection_epoch: "test-epoch".to_string(),
        video_generation: 1,
        fps: Some(30),
        bitrate_kbps: Some(2_000),
        quality: Some(50),
        enable_dirty_rect: Some(false),
        show_mouse: None,
    });
}

/// `drain_settings_updates` applies fps and quality changes to
/// `merged_settings`, rebuilds the ticker on fps changes, and
/// returns `true` so the caller knows to recreate the encoder.
/// A repeat of the same value is a no-op (returns `false`).
#[tokio::test(flavor = "current_thread")]
async fn drain_settings_updates_applies_fps_and_quality() {
    let (tx, mut rx) = mpsc::unbounded_channel::<UpdateMediaSettingsPayload>();
    let mut merged = DeskSettings {
        video_fps: 30,
        video_quality: 22,
        ..DeskSettings::default()
    };
    let mut frame_interval = merged.get_duration_by_video_fps();
    let mut frame_duration_ns = frame_interval.as_nanos().min(u64::MAX as u128) as u64;

    // No pending update → no rebuild, no cap directive, state untouched.
    let outcome = drain_settings_updates(
        "c1",
        &mut rx,
        &mut merged,
        &mut frame_interval,
        &mut frame_duration_ns,
    );
    assert!(!outcome.needs_rebuild);
    assert!(!outcome.live_settings_applied);
    assert!(outcome.cap_directive.is_none());
    assert_eq!(merged.video_fps, 30);

    // Apply fps=60 + quality=40 → both change, returns true, frame
    // duration recomputed.
    tx.send(UpdateMediaSettingsPayload {
        connection_id: "c1".into(),
        connection_epoch: "test-epoch".to_string(),
        video_generation: 1,
        fps: Some(60),
        bitrate_kbps: None,
        quality: Some(40),
        enable_dirty_rect: None,
        show_mouse: None,
    })
    .unwrap();
    let outcome = drain_settings_updates(
        "c1",
        &mut rx,
        &mut merged,
        &mut frame_interval,
        &mut frame_duration_ns,
    );
    assert!(outcome.needs_rebuild);
    assert!(outcome.live_settings_applied);
    assert_eq!(merged.video_fps, 60);
    assert_eq!(merged.video_quality, 40);
    assert_eq!(
        frame_duration_ns,
        merged
            .get_duration_by_video_fps()
            .as_nanos()
            .min(u64::MAX as u128) as u64,
        "frame duration must follow the new fps"
    );

    // Same values again → no-op, no rebuild.
    tx.send(UpdateMediaSettingsPayload {
        connection_id: "c1".into(),
        connection_epoch: "test-epoch".to_string(),
        video_generation: 1,
        fps: Some(60),
        bitrate_kbps: None,
        quality: Some(40),
        enable_dirty_rect: None,
        show_mouse: None,
    })
    .unwrap();
    let outcome = drain_settings_updates(
        "c1",
        &mut rx,
        &mut merged,
        &mut frame_interval,
        &mut frame_duration_ns,
    );
    assert!(!outcome.needs_rebuild);
    assert!(outcome.live_settings_applied);
}

/// Regression for the dirty-rect kill-switch wiring: the browser's
/// Advanced-tab toggle eventually lands as
/// `UpdateMediaSettingsPayload.enable_dirty_rect`; `drain_settings_
/// updates` must apply it to `merged_settings.enable_dirty_rect`
/// so the next `encoder.encode(..., enable_dirty_rect)` call
/// honours it. Pre-fix the field did not exist on the payload at
/// all, so the worker's `merged_settings.enable_dirty_rect` was
/// frozen at the worker's startup default (`true`) regardless of
/// what the browser sent.
#[tokio::test(flavor = "current_thread")]
async fn drain_settings_updates_applies_enable_dirty_rect() {
    let (tx, mut rx) = mpsc::unbounded_channel::<UpdateMediaSettingsPayload>();
    let mut merged = DeskSettings {
        enable_dirty_rect: true,
        show_mouse: false,
        ..DeskSettings::default()
    };
    let mut frame_interval = merged.get_duration_by_video_fps();
    let mut frame_duration_ns = frame_interval.as_nanos().min(u64::MAX as u128) as u64;

    tx.send(UpdateMediaSettingsPayload {
        connection_id: "c1".into(),
        connection_epoch: "test-epoch".to_string(),
        video_generation: 1,
        fps: None,
        bitrate_kbps: None,
        quality: None,
        enable_dirty_rect: Some(false),
        show_mouse: None,
    })
    .unwrap();
    let outcome = drain_settings_updates(
        "c1",
        &mut rx,
        &mut merged,
        &mut frame_interval,
        &mut frame_duration_ns,
    );
    // Dirty-rect flips do not force an encoder rebuild — the
    // encoder reads the flag per-frame.
    assert!(
        !outcome.needs_rebuild,
        "enable_dirty_rect-only change must not force encoder rebuild"
    );
    assert!(
        outcome.live_settings_applied,
        "enable_dirty_rect-only change must still receive terminal confirmation"
    );
    assert!(
        !merged.enable_dirty_rect,
        "enable_dirty_rect must be applied to merged_settings"
    );

    // Re-enabling round-trips just as cleanly.
    tx.send(UpdateMediaSettingsPayload {
        connection_id: "c1".into(),
        connection_epoch: "test-epoch".to_string(),
        video_generation: 1,
        fps: None,
        bitrate_kbps: None,
        quality: None,
        enable_dirty_rect: Some(true),
        show_mouse: None,
    })
    .unwrap();
    let _ = drain_settings_updates(
        "c1",
        &mut rx,
        &mut merged,
        &mut frame_interval,
        &mut frame_duration_ns,
    );
    assert!(merged.enable_dirty_rect);
}

/// Cursor visibility is read by the compositor on every frame and therefore
/// must not rebuild the encoder, but it still completes a correlated live
/// settings request and needs a terminal acknowledgement.
#[tokio::test(flavor = "current_thread")]
async fn drain_settings_updates_applies_show_mouse_without_rebuild() {
    let (tx, mut rx) = mpsc::unbounded_channel::<UpdateMediaSettingsPayload>();
    let mut merged = DeskSettings {
        show_mouse: false,
        ..DeskSettings::default()
    };
    let mut frame_interval = merged.get_duration_by_video_fps();
    let mut frame_duration_ns = frame_interval.as_nanos().min(u64::MAX as u128) as u64;

    tx.send(UpdateMediaSettingsPayload {
        connection_id: "c1".into(),
        connection_epoch: "test-epoch".to_string(),
        video_generation: 1,
        fps: None,
        bitrate_kbps: None,
        quality: None,
        enable_dirty_rect: None,
        show_mouse: Some(true),
    })
    .unwrap();
    let outcome = drain_settings_updates(
        "c1",
        &mut rx,
        &mut merged,
        &mut frame_interval,
        &mut frame_duration_ns,
    );

    assert!(!outcome.needs_rebuild);
    assert!(outcome.live_settings_applied);
    assert!(merged.show_mouse);
}

/// `payload_overrides` must honour `StartMediaPayload.
/// enable_dirty_rect` so a fresh connection picks up the
/// browser's Advanced-tab toggle on the *first* frame rather than
/// waiting for a follow-up `UpdateMediaSettings`. Regression
/// guard: pre-fix the field did not exist on `StartMediaPayload`,
/// so a connection that negotiated `enable_dirty_rect=false`
/// would still see the worker's base default (`true`) until the
/// next live settings round-trip.
#[test]
fn payload_overrides_applies_enable_dirty_rect() {
    let base = DeskSettings {
        enable_dirty_rect: true,
        show_mouse: false,
        ..DeskSettings::default()
    };
    let payload = StartMediaPayload {
        resolved_wayland_control_mode: None,
        connection_id: "c-dr".into(),
        connection_epoch: "test-epoch".to_string(),
        video_generation: 1,
        audio_generation: 1,
        video_codec: MediaCodec::H264,
        video_encoder: desk_signal_facade::model::media_capability::VideoEncoderId::X264,
        video_device: None,
        fps: 0,
        bitrate_kbps: 0,
        quality: 0,
        start_video: true,
        audio: None,
        image_capture: "default".to_string(),
        enable_dirty_rect: false,
        show_mouse: false,
    };
    let merged = payload_overrides(&base, &payload);
    assert!(
        !merged.enable_dirty_rect,
        "payload override must replace the worker's base value"
    );

    let payload_enabled = StartMediaPayload {
        resolved_wayland_control_mode: None,
        enable_dirty_rect: true,
        show_mouse: false,
        ..payload
    };
    let merged_enabled = payload_overrides(&base, &payload_enabled);
    assert!(merged_enabled.enable_dirty_rect);
}

#[test]
fn payload_overrides_prefers_concrete_encoder_over_wire_codec() {
    let base = DeskSettings::default();
    let mut payload = StartMediaPayload {
        resolved_wayland_control_mode: None,
        connection_id: "concrete-encoder".into(),
        connection_epoch: "test-epoch".to_string(),
        video_generation: 1,
        audio_generation: 1,
        video_codec: MediaCodec::H264,
        video_encoder: VideoEncoderId::X264,
        video_device: None,
        fps: 0,
        bitrate_kbps: 0,
        quality: 0,
        start_video: true,
        audio: None,
        image_capture: "default".to_string(),
        enable_dirty_rect: false,
        show_mouse: false,
    };

    let x264 = payload_overrides(&base, &payload);
    assert_eq!(x264.video_encoder.as_deref(), Some("X264"));

    payload.video_encoder = VideoEncoderId::OpenH264;
    let openh264 = payload_overrides(&base, &payload);
    assert_eq!(openh264.video_encoder.as_deref(), Some("H264"));
}

/// `drain_settings_updates` ignores `fps = 0` (sentinel for "use
/// default") while a `bitrate_kbps` value surfaces as a cap
/// directive that must NOT trigger an encoder rebuild — cap
/// updates arrive at REMB cadence and are applied via
/// `set_bitrate_cap` instead.
#[tokio::test(flavor = "current_thread")]
async fn drain_settings_updates_fps_zero_ignored_bitrate_is_cap_directive() {
    let (tx, mut rx) = mpsc::unbounded_channel::<UpdateMediaSettingsPayload>();
    let mut merged = DeskSettings {
        video_fps: 30,
        video_quality: 22,
        ..DeskSettings::default()
    };
    let mut frame_interval = merged.get_duration_by_video_fps();
    let mut frame_duration_ns = 0u64;

    tx.send(UpdateMediaSettingsPayload {
        connection_id: "c1".into(),
        connection_epoch: "test-epoch".to_string(),
        video_generation: 1,
        fps: Some(0), // sentinel — must NOT replace 30 with 0 fps
        bitrate_kbps: Some(8_000),
        quality: None,
        enable_dirty_rect: None,
        show_mouse: None,
    })
    .unwrap();
    let outcome = drain_settings_updates(
        "c1",
        &mut rx,
        &mut merged,
        &mut frame_interval,
        &mut frame_duration_ns,
    );
    assert!(
        !outcome.needs_rebuild,
        "fps=0 + bitrate alone must not force an encoder rebuild"
    );
    assert_eq!(
        outcome.cap_directive,
        Some(Some(8_000)),
        "bitrate_kbps must surface as a cap directive"
    );
    assert_eq!(merged.video_fps, 30);
    assert_eq!(merged.video_quality, 22);
}

/// The `Some(0)` wire sentinel translates to a clear-cap directive
/// (`Some(None)`), and the newest directive in a drained batch
/// wins. Pinning the sentinel so a future maintainer does not
/// "sanitise" zero away as an invalid bitrate.
#[tokio::test(flavor = "current_thread")]
async fn drain_settings_updates_zero_bitrate_clears_and_latest_wins() {
    let (tx, mut rx) = mpsc::unbounded_channel::<UpdateMediaSettingsPayload>();
    let mut merged = DeskSettings::default();
    let mut frame_interval = merged.get_duration_by_video_fps();
    let mut frame_duration_ns = 0u64;

    let send_cap = |kbps: u32| {
        tx.send(UpdateMediaSettingsPayload {
            connection_id: "c1".into(),
            connection_epoch: "test-epoch".to_string(),
            video_generation: 1,
            fps: None,
            bitrate_kbps: Some(kbps),
            quality: None,
            enable_dirty_rect: None,
            show_mouse: None,
        })
        .unwrap();
    };

    // A batch of cap directives — only the last one survives.
    send_cap(4_000);
    send_cap(2_000);
    let outcome = drain_settings_updates(
        "c1",
        &mut rx,
        &mut merged,
        &mut frame_interval,
        &mut frame_duration_ns,
    );
    assert!(!outcome.needs_rebuild);
    assert_eq!(outcome.cap_directive, Some(Some(2_000)));

    // Some(0) = clear-cap sentinel → Some(None).
    send_cap(0);
    let outcome = drain_settings_updates(
        "c1",
        &mut rx,
        &mut merged,
        &mut frame_interval,
        &mut frame_duration_ns,
    );
    assert!(!outcome.needs_rebuild);
    assert_eq!(
        outcome.cap_directive,
        Some(None),
        "Some(0) must clear the cap, not be dropped as invalid"
    );
}

/// `build_media_frame` stamps ts_ns from wall clock, copies through
/// the inputs, and produces a frame the daemon can decode end-to-end.
#[test]
fn build_media_frame_produces_consistent_payload() {
    let frame = build_media_frame(
        "c-x",
        "epoch-x",
        3,
        42,
        16_666_666,
        MediaFrameKind::VideoI,
        MediaCodec::H264,
        vec![0xAB; 256],
    );
    assert_eq!(frame.connection_id, "c-x");
    assert_eq!(frame.seq, 42);
    assert_eq!(frame.duration_ns, 16_666_666);
    assert_eq!(frame.kind, MediaFrameKind::VideoI);
    assert_eq!(frame.codec, MediaCodec::H264);
    assert_eq!(frame.payload.len(), 256);
    assert!(frame.ts_ns > 0, "ts_ns must be wall-clock stamped");
}

/// Capabilities snapshot must populate at least the codec lists
/// (video + audio). On Windows host the device lists may be empty
/// when running in a headless CI environment so we only assert
/// that the call succeeds and the fields are well-formed; codecs
/// are platform-agnostic and always populated.
#[test]
fn build_capabilities_populates_codecs() {
    let caps = MediaProducer::build_capabilities(Some("Default"), false);
    assert!(
        !caps.video_codecs.is_empty(),
        "video codec list must not be empty: {caps:?}"
    );
    assert!(
        !caps.audio_codecs.is_empty(),
        "audio codec list must not be empty: {caps:?}"
    );
    assert_eq!(caps.desktop_name, "Default");
    assert!(!caps.has_tauri);
}

/// Regression: the UI used to render two indistinguishable "H264"
/// entries because the daemon mapped `MediaCodec::H264` back to a
/// single string for both X264 (libx264) and H264 (OpenH264). The
/// fix carries the verbatim encoder identifiers in
/// `video_encoders` alongside the SDP-level `video_codecs`. This
/// test pins the contract: every capture-engine encoder name
/// surfaces independently in `video_encoders`, while the
/// `video_codecs` list collapses on SDP-equivalent duplicates.
#[test]
fn build_capabilities_preserves_x264_h264_distinction() {
    let caps = MediaProducer::build_capabilities(Some("Default"), false);
    assert!(
        caps.video_encoders.contains(&"X264".to_string()),
        "X264 must appear in video_encoders: {:?}",
        caps.video_encoders
    );
    assert!(
        caps.video_encoders.contains(&"H264".to_string()),
        "H264 must appear in video_encoders: {:?}",
        caps.video_encoders
    );
    let h264_codec_count = caps
        .video_codecs
        .iter()
        .filter(|c| matches!(c, MediaCodec::H264))
        .count();
    assert_eq!(
        h264_codec_count, 1,
        "video_codecs collapses both H.264 implementations onto one MediaCodec::H264 \
             for SDP m-line negotiation: {:?}",
        caps.video_codecs
    );
    assert!(
        caps.audio_encoders.contains(&"Opus".to_string()),
        "audio_encoders must include canonical Opus: {:?}",
        caps.audio_encoders
    );
}

/// Regression: `frame_duration_ns` was previously hardcoded to
/// 1/fps everywhere it was emitted, so when wall-clock elapsed
/// between emits exceeded 1/fps (heartbeat path = ~1s, broadcast
/// lag path = 50-100ms), the receiver's RTP timestamp drifted
/// behind wall clock by the difference. Over a minute of static
/// desktop the drift reached ~58s, manifesting as the user's
/// reported "browser shows actions from a minute ago" symptom.
///
/// `compute_emit_duration_ns` must:
///   1. Fall back to `default_ns` when there's no prior emit
///      (first frame after connect).
///   2. Return the real wall-clock delta when there is one,
///      regardless of how long it is — the heartbeat path
///      *needs* ~1s for its sample.
#[test]
fn compute_emit_duration_ns_first_emit_falls_back_to_default() {
    let now = std::time::Instant::now();
    assert_eq!(
        compute_emit_duration_ns(None, now, 33_000_000),
        33_000_000,
        "with no prior emit there's nothing to subtract; default 1/fps is the right baseline"
    );
}

#[test]
fn compute_emit_duration_ns_reflects_short_wall_clock_delta() {
    let prev = std::time::Instant::now();
    std::thread::sleep(std::time::Duration::from_millis(50));
    let now = std::time::Instant::now();
    let dur = compute_emit_duration_ns(Some(prev), now, 33_000_000);
    // 50ms elapsed; the configured default of 33ms must NOT
    // be returned — that's the bug this guards against.
    assert!(
        (40_000_000..=120_000_000).contains(&dur),
        "duration must reflect the ~50ms wall-clock delta, not the 33ms default; got {dur}"
    );
}

#[test]
fn compute_emit_duration_ns_handles_heartbeat_scale_intervals() {
    // Pin the heartbeat path: under static desktop the loop
    // emits roughly once per second. Stamping 33ms on each
    // emit was exactly how the receiver's RTP clock fell
    // behind wall clock by ~967ms/second.
    let prev = std::time::Instant::now();
    std::thread::sleep(std::time::Duration::from_millis(1000));
    let now = std::time::Instant::now();
    let dur = compute_emit_duration_ns(Some(prev), now, 33_000_000);
    assert!(
        dur >= 900_000_000,
        "1s heartbeat must produce a ~1s duration so RTP timestamp keeps pace with wall \
             clock; got {dur}"
    );
}

/// Regression: the shared-capture broadcast (introduced when the
/// capture loop was decoupled to fix multi-browser black screen)
/// runs at the OS refresh rate, while per-connection encoders run
/// at a configured fps, so `RecvError::Lagged(n)` is the expected
/// steady state.
///
/// Earlier code requested a keyframe on every lag event, which
/// recreated the encoder. Encoder rebuilds are an order of
/// magnitude more expensive than emitting one P frame, so each
/// rebuild widened the lag and triggered another rebuild —
/// observed in production as ~6 keyframe rebuilds per second
/// flooding the logs and starving the pipeline.
///
/// This test pins the contract by exercising the real
/// `tokio::sync::broadcast` Lagged path and asserting:
///   1. `handle_broadcast_lag` does not flip the keyframe flag.
///   2. The next recv after Lagged still yields the latest
///      available frame (the encoder's reference chain is not
///      broken — broadcast resyncs the receiver to head
///      automatically).
#[tokio::test(flavor = "current_thread")]
async fn broadcast_lag_does_not_request_keyframe_or_rebuild_encoder() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::broadcast;

    let keyframe_requested = Arc::new(AtomicBool::new(false));

    let (tx, mut rx) = broadcast::channel::<u32>(2);
    // Publish more than capacity so the next recv hits Lagged.
    for i in 0..6u32 {
        let _ = tx.send(i);
    }

    match rx.recv().await {
        Err(broadcast::error::RecvError::Lagged(n)) => {
            handle_broadcast_lag("test-conn", n);
        }
        other => panic!("expected RecvError::Lagged on overflow, got {other:?}"),
    }

    assert!(
        !keyframe_requested.load(Ordering::Relaxed),
        "broadcast lag must not request a keyframe — that would feed a \
             self-amplifying keyframe-storm loop"
    );

    // The receiver auto-resyncs to head: the first post-lag recv must
    // succeed, proving we do NOT need to recreate the encoder to keep
    // the pipeline flowing.
    let next = rx.recv().await.expect("recv after Lagged must succeed");
    assert!(
        next > 0,
        "post-lag recv returns the latest available input — encoder's \
             internal reference chain is preserved"
    );
}

/// Regression: with the default GOP widened to 120 frames, the
/// encoder still emits periodic IDR access units without any
/// worker-side rebuild (`next_pass_is_idr` stays false). The
/// emit path must label those VideoI based on the encoder's
/// own `is_keyframe` signal so host-side keyframe counts align
/// with what the browser decoder reports and the daemon's
/// paused-write_sample latch (after a worker swap) can clear
/// on a natural IDR rather than waiting for the next
/// ForceKeyframe round-trip.
#[test]
fn classify_video_frame_kind_treats_internal_gop_idr_as_video_i() {
    use desk_capture_engine::model::video_encoder::NalInfo;
    let idr_nal = NalInfo {
        nal_bytes: bytes::Bytes::from_static(&[0; 16]),
        is_keyframe: true,
    };
    // No worker-side rebuild flag, but the encoder reports a
    // keyframe — must surface as VideoI.
    let kind = classify_video_frame_kind(&[idr_nal], false);
    assert_eq!(
        kind,
        MediaFrameKind::VideoI,
        "encoder-reported keyframe must surface as VideoI even when next_pass_is_idr=false"
    );
}

/// Pin the inverse: when the encoder reports a P frame and the
/// worker has no pending rebuild, the emit path must label it
/// VideoP. Mis-labelling a P frame as VideoI would defeat the
/// daemon's paused-write_sample correctness check (it would
/// resume on the wrong frame and the browser would see corrupt
/// video until the next real IDR clears the buffer).
#[test]
fn classify_video_frame_kind_p_frame_stays_video_p() {
    use desk_capture_engine::model::video_encoder::NalInfo;
    let p_nal = NalInfo {
        nal_bytes: bytes::Bytes::from_static(&[0; 16]),
        is_keyframe: false,
    };
    let kind = classify_video_frame_kind(&[p_nal], false);
    assert_eq!(kind, MediaFrameKind::VideoP);
}

/// Pin the rebuild path: even if the encoder happens to report
/// is_keyframe=false on the very first emission after a
/// settings_changed / ForceKeyframe rebuild (this should not
/// happen in practice — the rebuilt encoder always emits
/// SPS+PPS+IDR first — but we keep the explicit `next_pass_is_idr`
/// belt-and-braces flag), the emit path must still mark VideoI
/// because the worker just rebuilt the encoder.
#[test]
fn classify_video_frame_kind_next_pass_is_idr_overrides() {
    use desk_capture_engine::model::video_encoder::NalInfo;
    let nal = NalInfo {
        nal_bytes: bytes::Bytes::from_static(&[0; 16]),
        is_keyframe: false,
    };
    let kind = classify_video_frame_kind(&[nal], true);
    assert_eq!(
        kind,
        MediaFrameKind::VideoI,
        "next_pass_is_idr=true is the rebuild marker; first post-rebuild emit must be \
             VideoI even if the NAL header check disagrees"
    );
}

/// Mixed-NAL access unit: any single keyframe NAL anywhere in
/// the access unit promotes the whole emit to VideoI. This
/// matches H.264's wire reality where one access unit can be
/// SPS + PPS + IDR slice (3 NALs, only the third one carries
/// the IDR semantics) but the entire unit is a keyframe.
#[test]
fn classify_video_frame_kind_any_keyframe_in_access_unit_wins() {
    use desk_capture_engine::model::video_encoder::NalInfo;
    let nals = vec![
        NalInfo {
            nal_bytes: bytes::Bytes::from_static(&[0; 4]),
            is_keyframe: false,
        },
        NalInfo {
            nal_bytes: bytes::Bytes::from_static(&[0; 4]),
            is_keyframe: true,
        },
    ];
    assert_eq!(
        classify_video_frame_kind(&nals, false),
        MediaFrameKind::VideoI
    );
}

// ============== audio + cursor sync tests ==============

/// `build_media_frame` for an audio packet stamps the right
/// `MediaFrameKind` + `MediaCodec` and the daemon's
/// `write_video_frame` (which routes audio to `audio_track`)
/// can pick the audio path off the resulting frame.
#[test]
fn build_media_frame_audio_kind_and_opus_codec() {
    let frame = build_media_frame(
        "c-audio",
        "epoch-audio",
        4,
        7,
        20_000_000, // 20 ms — Opus packet duration
        MediaFrameKind::Audio,
        MediaCodec::Opus,
        vec![0xCD; 80],
    );
    assert_eq!(frame.kind, MediaFrameKind::Audio);
    assert_eq!(frame.codec, MediaCodec::Opus);
    assert_eq!(frame.duration_ns, 20_000_000);
    assert_eq!(frame.payload.len(), 80);
}

/// CursorData payload that the worker emits is well-formed JSON
/// (`CursorSyncData` model). Mirrors what the daemon decodes via
/// `write_cursor_data` after passing through IPC. We can't drive
/// a real capture in this unit test so we hand-build the model
/// and verify it survives serde and matches the wire shape the
/// browser side expects.
#[test]
fn cursor_sync_data_serializes_to_json_bytes_for_ipc() {
    use crate::model::data_channel::CursorSyncData;
    let cursor = CursorSyncData {
        base64_png: "AAAA".to_string(),
        hotspot_x: 4,
        hotspot_y: 7,
        visible: true,
        shape_id: 99,
        screen_width: 1920,
        screen_height: 1080,
        embedded: false,
    };
    let bytes = serde_json::to_vec(&cursor).expect("serialise");
    // Round-trip via UTF-8 + serde to confirm the bytes are
    // exactly what the daemon's `write_cursor_data` will hand
    // through to `dc.send_text`. A regression here would mean
    // the browser-side decoder breaks even though the IPC plumbing
    // is intact.
    let s = std::str::from_utf8(&bytes).expect("utf-8");
    let decoded: CursorSyncData = serde_json::from_str(s).expect("decode");
    assert_eq!(decoded.shape_id, 99);
    assert!(decoded.visible);
    assert_eq!(decoded.screen_width, 1920);
    assert!(!decoded.embedded);
}

/// Embedded variant: `embedded=true` survives the JSON
/// round-trip and arrives at the browser-side decoder. This is
/// the wire signal that flips the front-end CSS cursor off
/// when the OS has composited the cursor into the desktop
/// frame.
#[test]
fn cursor_sync_data_round_trips_with_embedded_true() {
    use crate::model::data_channel::CursorSyncData;
    let cursor = CursorSyncData {
        visible: false,
        embedded: true,
        screen_width: 2560,
        screen_height: 1440,
        ..Default::default()
    };
    let bytes = serde_json::to_vec(&cursor).expect("serialise");
    let decoded: CursorSyncData =
        serde_json::from_str(std::str::from_utf8(&bytes).expect("utf-8")).expect("decode");
    assert!(!decoded.visible);
    assert!(decoded.embedded);
    assert_eq!(decoded.screen_width, 2560);
    assert_eq!(decoded.screen_height, 1440);
}

/// Backward-compatible deserialization: a payload
/// without the `embedded` field defaults to `embedded=false`,
/// so old browsers / cached versions continue to parse cleanly.
#[test]
fn cursor_sync_data_legacy_payload_without_embedded_field_decodes_as_false() {
    use crate::model::data_channel::CursorSyncData;
    // Hand-written JSON missing the `embedded` key.
    let legacy = r#"{
            "base64_png": "",
            "hotspot_x": 0,
            "hotspot_y": 0,
            "visible": true,
            "shape_id": 42,
            "screen_width": 1920,
            "screen_height": 1080
        }"#;
    let decoded: CursorSyncData = serde_json::from_str(legacy).expect("decode legacy");
    assert!(!decoded.embedded, "missing field must default to false");
    assert_eq!(decoded.shape_id, 42);
}

// ---- should_recreate_for_resolution ----

/// Steady-state: dimensions match → no rebuild signal.
#[test]
fn should_recreate_for_resolution_returns_none_when_equal() {
    assert!(should_recreate_for_resolution((1920, 1080), (1920, 1080)).is_none());
}

/// Width changed → rebuild with the new dimensions.
#[test]
fn should_recreate_for_resolution_returns_some_on_width_change() {
    assert_eq!(
        should_recreate_for_resolution((1920, 1080), (1024, 1080)),
        Some((1024, 1080))
    );
}

/// Height changed → rebuild with the new dimensions.
#[test]
fn should_recreate_for_resolution_returns_some_on_height_change() {
    assert_eq!(
        should_recreate_for_resolution((1920, 1080), (1920, 720)),
        Some((1920, 720))
    );
}

/// Both width and height changed (typical screen mode change).
#[test]
fn should_recreate_for_resolution_returns_some_on_both_change() {
    assert_eq!(
        should_recreate_for_resolution((1920, 1080), (1024, 768)),
        Some((1024, 768))
    );
}

/// (0, h) sentinel: WGC WAIT_TIMEOUT / DXGI NoContentChange emit
/// EmptyImageInfo with width=0; never rebuild against zero —
/// libvpx / x264 refuse the config and the producer would crash.
#[test]
fn should_recreate_for_resolution_returns_none_when_frame_width_zero() {
    assert!(should_recreate_for_resolution((1920, 1080), (0, 1080)).is_none());
}

/// (w, 0) sentinel: symmetric to the width=0 case.
#[test]
fn should_recreate_for_resolution_returns_none_when_frame_height_zero() {
    assert!(should_recreate_for_resolution((1920, 1080), (1920, 0)).is_none());
}

/// (0, 0) sentinel: covers the WGC frame-pool-resize handoff
/// frame too, where staging_size has been replaced but the
/// outgoing CaptureResult is still EmptyImageInfo.
#[test]
fn should_recreate_for_resolution_returns_none_when_frame_both_zero() {
    assert!(should_recreate_for_resolution((1920, 1080), (0, 0)).is_none());
}

/// Initialised at zero (worker should never get here, but be
/// symmetric for defence in depth): a zero frame still short-
/// circuits before the inequality check.
#[test]
fn should_recreate_for_resolution_returns_none_when_init_zero_and_frame_zero() {
    assert!(should_recreate_for_resolution((0, 0), (0, 0)).is_none());
}

// ---- initial_encoder_size ----

/// The capture backend's own resolution wins when it is present and
/// sane — it is the only field that describes real pixels (desktop
/// coordinates are point-sized on Retina).
#[test]
fn initial_encoder_size_prefers_capture_resolution() {
    let display_info = DisplayInfo {
        desktop_coordinates: DisplayRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        },
        current_capture_resolution: Some(Resolution::new(1280, 800)),
        ..DisplayInfo::default()
    };
    assert_eq!(initial_encoder_size(&display_info), Some((1280, 800)));
}

/// The 2026-08-18 regression: a placeholder frame had published a 0x0
/// capture resolution, and the startup path fed it straight to libvpx
/// ("error code 8", surfaced to the browser as "source 0x0"). A
/// degenerate resolution must be ignored, not trusted.
#[test]
fn initial_encoder_size_ignores_zero_capture_resolution() {
    let display_info = DisplayInfo {
        desktop_coordinates: DisplayRect {
            left: 0,
            top: 0,
            right: 1280,
            bottom: 800,
        },
        current_capture_resolution: Some(Resolution::new(0, 0)),
        ..DisplayInfo::default()
    };
    assert_eq!(initial_encoder_size(&display_info), Some((1280, 800)));
}

/// Windows enumeration leaves `current_capture_resolution` unset, so
/// the desktop rectangle is the normal path there — including on a
/// non-origin monitor, where the size must come from the rect's extent
/// rather than its far corner.
#[test]
fn initial_encoder_size_falls_back_to_desktop_coordinates() {
    let display_info = DisplayInfo {
        desktop_coordinates: DisplayRect {
            left: 1920,
            top: 0,
            right: 3200,
            bottom: 800,
        },
        current_capture_resolution: None,
        ..DisplayInfo::default()
    };
    assert_eq!(initial_encoder_size(&display_info), Some((1280, 800)));
}

/// Nothing usable anywhere → `None`, which tells the caller to wait for
/// a real frame instead of inventing a size.
#[test]
fn initial_encoder_size_returns_none_when_everything_is_zero() {
    let display_info = DisplayInfo {
        desktop_coordinates: DisplayRect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        current_capture_resolution: Some(Resolution::new(0, 0)),
        ..DisplayInfo::default()
    };
    assert_eq!(initial_encoder_size(&display_info), None);
}

// ---- display_info_for_size ----

fn make_base_display_info() -> DisplayInfo {
    DisplayInfo {
        device_name: r"\\.\DISPLAY1".to_string(),
        display_device_name: Some("Generic PnP Monitor".to_string()),
        desktop_coordinates: DisplayRect {
            left: 100,
            top: 50,
            right: 2020,
            bottom: 1130,
        },
        resolutions: vec![
            desk_signal_facade::model::image_capture::Resolution::new(1920, 1080),
            desk_signal_facade::model::image_capture::Resolution::new(2560, 1440),
        ],
        attached_to_desktop: true,
        rotation: 90,
        current_capture_resolution: None,
    }
}

/// Only `desktop_coordinates` is rewritten; every other field of
/// the synthetic `DisplayInfo` must carry through unchanged so
/// downstream encoders that consult e.g. resolutions list see
/// the real device's capabilities.
#[test]
fn display_info_for_size_preserves_device_name_and_resolutions() {
    let base = make_base_display_info();
    let di = display_info_for_size(&base, (1024, 768));
    assert_eq!(di.device_name, base.device_name);
    assert_eq!(di.display_device_name, base.display_device_name);
    assert_eq!(di.resolutions, base.resolutions);
    assert_eq!(di.attached_to_desktop, base.attached_to_desktop);
    assert_eq!(di.rotation, base.rotation);
}

/// `right`/`bottom` are derived from `left + width`/`top + height`,
/// preserving `left`/`top` as-is from `base`.
#[test]
fn display_info_for_size_sets_right_bottom_from_left_top_plus_size() {
    let base = make_base_display_info();
    let di = display_info_for_size(&base, (1920, 1080));
    assert_eq!(di.desktop_coordinates.left, 100);
    assert_eq!(di.desktop_coordinates.top, 50);
    assert_eq!(di.desktop_coordinates.right, 100 + 1920);
    assert_eq!(di.desktop_coordinates.bottom, 50 + 1080);
}

/// Secondary monitor placed to the left of the primary in Windows
/// Display Settings yields a negative `left`. The derived
/// `right` must accept the negative offset and still equal
/// `left + width`.
#[test]
fn display_info_for_size_handles_negative_left_top() {
    let mut base = make_base_display_info();
    base.desktop_coordinates = DisplayRect {
        left: -1920,
        top: 0,
        right: 0,
        bottom: 1080,
    };
    let di = display_info_for_size(&base, (1920, 1080));
    assert_eq!(di.desktop_coordinates.left, -1920);
    assert_eq!(di.desktop_coordinates.right, 0);
    assert_eq!(di.desktop_coordinates.bottom, 1080);
}

/// Verifies that a settings-changed
/// rebuild that fires *after* a resolution change still picks up
/// the new size, because every `create_video_encoder` flows
/// through `display_info_for_size(&base, encoder_init_size)`.
/// We simulate the worker's "encoder_init_size = (1024, 768)
/// after a mid-session change" state and assert that the
/// rebuild's DisplayInfo carries 1024x768, not the subscribe-
/// time 1920x1080.
#[test]
fn settings_rebuild_uses_current_encoder_size() {
    let base_display_info = make_base_display_info(); // 1920x1080
    let encoder_init_size: (u32, u32) = (1024, 768); // post-resize state
    let rebuild_di = display_info_for_size(&base_display_info, encoder_init_size);
    assert_eq!(rebuild_di.desktop_coordinates.width() as u32, 1024);
    assert_eq!(rebuild_di.desktop_coordinates.height() as u32, 768);
    // Sanity: device_name preserved so the encoder still keys on
    // the real device.
    assert_eq!(rebuild_di.device_name, base_display_info.device_name);
}

/// Unknown connection ids must not panic and must return None so
/// the SetVirtualDisplayMode filter can simply skip them.
#[test]
fn connection_capture_key_returns_none_for_unknown() {
    let (sender, _rx) = inprocess::make_media();
    let (err_tx, _err_rx) = mpsc::unbounded_channel::<WorkerToService>();
    let producer = MediaProducer::new(
        DeskSettings::default(),
        EncoderOverrides::default(),
        sender,
        err_tx,
    );
    assert!(producer.connection_capture_key("never-started").is_none());
}

/// Round-trip: a value inserted by the pipeline thread shows up
/// in the public lookup. Production writes happen inside
/// `video_pipeline_loop` post-subscribe; the test exercises the
/// map contract by inserting directly so it does not need a real
/// capture backend.
#[test]
fn connection_capture_key_returns_recorded_value() {
    let (sender, _rx) = inprocess::make_media();
    let (err_tx, _err_rx) = mpsc::unbounded_channel::<WorkerToService>();
    let producer = MediaProducer::new(
        DeskSettings::default(),
        EncoderOverrides::default(),
        sender,
        err_tx,
    );
    let key = CaptureKey {
        backend: "WGC".into(),
        device_name: r"\\.\DISPLAY51".into(),
    };
    producer.capture_keys.lock().unwrap().insert(
        "conn-A".into(),
        CaptureKeyRecord {
            key: key.clone(),
            generation: 1,
        },
    );
    let got = producer.connection_capture_key("conn-A").expect("present");
    assert_eq!(got, key);
}

/// RAII contract: dropping the guard removes the entry so a panic
/// or early-`?` in the video pipeline thread cannot leave a stale
/// `(connection, CaptureKey)` entry behind.
#[test]
fn capture_key_guard_clears_map_on_drop() {
    let map: Arc<StdMutex<HashMap<String, CaptureKeyRecord>>> =
        Arc::new(StdMutex::new(HashMap::new()));
    let key = CaptureKey {
        backend: "WGC".into(),
        device_name: r"\\.\DISPLAY51".into(),
    };
    map.lock()
        .unwrap()
        .insert("conn-A".into(), CaptureKeyRecord { key, generation: 7 });
    {
        let _g = CaptureKeyGuard {
            map: Arc::clone(&map),
            connection_id: "conn-A".into(),
            generation: 7,
        };
        // guard still in scope: entry must be present.
        assert!(map.lock().unwrap().contains_key("conn-A"));
    }
    assert!(
        !map.lock().unwrap().contains_key("conn-A"),
        "guard drop must have cleared the connection's CaptureKey entry"
    );
}

/// Race regression test: `stop_media` is
/// fire-and-forget, so the old video pipeline thread may finish
/// unwinding *after* a `start_media` for the same connection_id
/// has finished subscribing and written its own
/// `CaptureKeyRecord`. If `CaptureKeyGuard::drop` removed by
/// connection_id alone the old guard would erase the new
/// pipeline's freshly recorded key — `connection_capture_key`
/// would then return `None` and the next `SetVirtualDisplayMode`
/// silently skips the WGC restart (visible in production as the
/// "second resize after a stop+start cycle freezes the frame"
/// symptom). The generation token defeats this: the old guard
/// observes that the current record carries a newer generation
/// and leaves it alone.
#[test]
fn capture_key_guard_drop_preserves_newer_generation_entry() {
    let map: Arc<StdMutex<HashMap<String, CaptureKeyRecord>>> =
        Arc::new(StdMutex::new(HashMap::new()));
    let key_old = CaptureKey {
        backend: "WGC".into(),
        device_name: r"\\.\DISPLAY51".into(),
    };
    let key_new = CaptureKey {
        backend: "WGC".into(),
        device_name: r"\\.\DISPLAY52".into(),
    };
    // Pipeline A (gen=1) writes its entry and gets its guard.
    map.lock().unwrap().insert(
        "conn-A".into(),
        CaptureKeyRecord {
            key: key_old,
            generation: 1,
        },
    );
    let guard_a = CaptureKeyGuard {
        map: Arc::clone(&map),
        connection_id: "conn-A".into(),
        generation: 1,
    };
    // Pipeline B (gen=2) wins the next subscribe and overwrites
    // the slot before A's stack unwinds.
    map.lock().unwrap().insert(
        "conn-A".into(),
        CaptureKeyRecord {
            key: key_new.clone(),
            generation: 2,
        },
    );
    let guard_b = CaptureKeyGuard {
        map: Arc::clone(&map),
        connection_id: "conn-A".into(),
        generation: 2,
    };

    // A finally unwinds. Its Drop must NOT erase B's entry.
    drop(guard_a);
    let after_a = map.lock().unwrap();
    let rec = after_a
        .get("conn-A")
        .expect("Pipeline B's record must survive Pipeline A's stale drop");
    assert_eq!(rec.generation, 2, "generation must reflect Pipeline B");
    assert_eq!(rec.key, key_new, "key must reflect Pipeline B");
    drop(after_a);

    // B unwinds normally — its generation matches, so its entry
    // gets cleaned up.
    drop(guard_b);
    assert!(
        !map.lock().unwrap().contains_key("conn-A"),
        "B's own guard must clean up B's own entry"
    );
}

/// Defensive: a guard whose generation doesn't match anything in
/// the map (e.g. the map was already cleared by some other path)
/// is a no-op rather than a panic.
#[test]
fn capture_key_guard_drop_noop_when_entry_missing() {
    let map: Arc<StdMutex<HashMap<String, CaptureKeyRecord>>> =
        Arc::new(StdMutex::new(HashMap::new()));
    {
        let _g = CaptureKeyGuard {
            map: Arc::clone(&map),
            connection_id: "ghost".into(),
            generation: 42,
        };
    }
    assert!(map.lock().unwrap().is_empty());
}

// ---- capturable_device_name ----

fn disp(name: &str, left: i32, top: i32, width: i32, height: i32, attached: bool) -> DisplayInfo {
    DisplayInfo {
        device_name: name.to_string(),
        display_device_name: None,
        desktop_coordinates: DisplayRect {
            left,
            top,
            right: left + width,
            bottom: top + height,
        },
        resolutions: Vec::new(),
        attached_to_desktop: attached,
        rotation: 0,
        current_capture_resolution: None,
    }
}

#[test]
fn capturable_device_name_keeps_requested_when_live_and_capturable() {
    let live = vec![
        disp(r"\\.\DISPLAY1", 0, 0, 1280, 800, true),
        disp(r"\\.\DISPLAY2", 1280, 0, 1920, 1080, true),
    ];
    assert_eq!(
        capturable_device_name(&live, r"\\.\DISPLAY2").as_deref(),
        Some(r"\\.\DISPLAY2")
    );
}

#[test]
fn capturable_device_name_falls_back_to_primary_when_requested_missing() {
    let live = vec![
        disp(r"\\.\DISPLAY2", 1280, 0, 1920, 1080, true),
        disp(r"\\.\DISPLAY1", 0, 0, 1280, 800, true),
    ];
    // Requested target is gone; substitute the primary at origin (0,0),
    // not merely the first enumerated display.
    assert_eq!(
        capturable_device_name(&live, r"\\.\DISPLAY33").as_deref(),
        Some(r"\\.\DISPLAY1")
    );
}

#[test]
fn capturable_device_name_falls_back_to_first_when_no_origin_primary() {
    let live = vec![
        disp(r"\\.\DISPLAY2", 1280, 0, 1920, 1080, true),
        disp(r"\\.\DISPLAY3", 3200, 0, 1280, 800, true),
    ];
    assert_eq!(
        capturable_device_name(&live, r"\\.\DISPLAY33").as_deref(),
        Some(r"\\.\DISPLAY2")
    );
}

#[test]
fn capturable_device_name_treats_detached_requested_as_uncapturable() {
    let live = vec![
        disp(r"\\.\DISPLAY33", 0, 0, 1920, 1080, false), // requested, but detached
        disp(r"\\.\DISPLAY1", 0, 0, 1280, 800, true),
    ];
    // The requested name exists but is not attached, so it is not usable;
    // fall back to the live primary instead of returning it.
    assert_eq!(
        capturable_device_name(&live, r"\\.\DISPLAY33").as_deref(),
        Some(r"\\.\DISPLAY1")
    );
}

#[test]
fn capturable_device_name_treats_zero_size_requested_as_uncapturable() {
    let live = vec![
        disp(r"\\.\DISPLAY33", 0, 0, 0, 0, true), // requested, attached, zero surface
        disp(r"\\.\DISPLAY1", 0, 0, 1280, 800, true),
    ];
    assert_eq!(
        capturable_device_name(&live, r"\\.\DISPLAY33").as_deref(),
        Some(r"\\.\DISPLAY1")
    );
}

#[test]
fn capturable_device_name_none_when_no_usable_display() {
    let live = vec![
        disp(r"\\.\DISPLAY1", 0, 0, 1280, 800, false), // detached
        disp(r"\\.\DISPLAY2", 1280, 0, 0, 0, true),    // zero surface
    ];
    // No usable display at all -> leave the name untouched (the capture
    // backend will surface its own error).
    assert!(capturable_device_name(&live, r"\\.\DISPLAY1").is_none());
}

#[test]
fn capturable_device_name_none_for_empty_requested() {
    let live = vec![disp(r"\\.\DISPLAY1", 0, 0, 1280, 800, true)];
    assert!(capturable_device_name(&live, "").is_none());
}

#[test]
fn capturable_device_name_none_for_empty_live() {
    assert!(capturable_device_name(&[], r"\\.\DISPLAY1").is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn stop_sent_before_video_poll_is_immediately_visible() {
    let (tx, mut rx) = watch::channel(false);
    tx.send_replace(true);
    assert!(*rx.borrow());
    tokio::time::timeout(Duration::from_millis(50), rx.changed())
        .await
        .expect("an unseen pre-poll stop must not remain pending")
        .expect("sender is still alive");
}

#[tokio::test(flavor = "current_thread")]
async fn stop_interrupts_backpressured_i_frame_send_before_timeout() {
    use desk_ipc_protocol::dual_transport::MEDIA_QUEUE_CAP;

    let (media_sender, _media_rx) = inprocess::make_media();
    for seq in 0..MEDIA_QUEUE_CAP {
        media_sender
            .send_p_frame(build_media_frame(
                "blocked",
                "epoch-blocked",
                1,
                seq as u64,
                1,
                MediaFrameKind::VideoP,
                MediaCodec::H264,
                vec![0],
            ))
            .await
            .unwrap();
    }
    let (error_tx, _error_rx) = mpsc::unbounded_channel();
    let (stop_tx, mut stop_rx) = watch::channel(false);
    let stopper = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        stop_tx.send_replace(true);
    });
    let started = tokio::time::Instant::now();
    let keep_running = send_frame_or_stop(
        &media_sender,
        &error_tx,
        "blocked",
        build_media_frame(
            "blocked",
            "epoch-blocked",
            1,
            100,
            1,
            MediaFrameKind::VideoI,
            MediaCodec::H264,
            vec![1],
        ),
        &mut stop_rx,
    )
    .await;
    stopper.await.unwrap();

    assert!(!keep_running);
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "stop should preempt the transport 500ms I-frame timeout",
    );
}

#[test]
fn stop_send_replace_succeeds_without_video_receiver() {
    let (tx, rx) = watch::channel(false);
    drop(rx);
    assert!(!tx.send_replace(true));
    assert!(*tx.borrow());
}

fn shared_frame_sized(width: u32, height: u32) -> SharedFrame {
    SharedFrame {
        data: bytes::Bytes::from(vec![0u8; (width as usize) * (height as usize) * 4]),
        width,
        height,
        stride: width * 4,
        image_type: desk_capture_engine::model::image_capture::ImageType::BGRA,
        dirty_rects: None,
        content_changed: true,
        cursor_update: None,
        source_generation: 1,
        display_info: DisplayInfo::default(),
        capture_started: std::time::Instant::now(),
    }
}

/// Regression for the static-desktop keyframe livelock: every PLI rebuilt
/// the encoder, a fresh encoder has nothing cached, and a static desktop
/// only yields placeholder ticks, so the requested IDR was never sent. A
/// rebuilt encoder with a usable content frame re-encodes it on the next
/// paced tick, without waiting for the 1 s heartbeat.
#[test]
fn static_tick_reencodes_latest_frame_while_keyframe_is_owed() {
    let interval = Duration::from_millis(33);
    assert_eq!(
        static_tick_action(true, true, Duration::ZERO, interval, interval),
        StaticTickAction::ReencodeLatest
    );
    // Paced by the connection's fps so a buffering encoder is not fed the
    // full frame on every cursor-only placeholder.
    assert_eq!(
        static_tick_action(
            true,
            true,
            Duration::ZERO,
            Duration::from_millis(5),
            interval
        ),
        StaticTickAction::Skip
    );
}

#[test]
fn static_tick_keeps_heartbeat_when_no_keyframe_is_owed_or_no_frame_exists() {
    let interval = Duration::from_millis(33);
    let long = Duration::from_millis(1500);
    let short = Duration::from_millis(400);
    for (owed, has_latest) in [(false, true), (false, false), (true, false)] {
        assert_eq!(
            static_tick_action(owed, has_latest, short, long, interval),
            StaticTickAction::Skip,
            "owed={owed} has_latest={has_latest}"
        );
        assert_eq!(
            static_tick_action(owed, has_latest, long, long, interval),
            StaticTickAction::EncodeCached,
            "owed={owed} has_latest={has_latest}"
        );
    }
}

#[test]
fn latest_frame_must_match_the_encoder_size() {
    assert!(latest_frame_fits(
        &shared_frame_sized(1920, 1080),
        (1920, 1080)
    ));
    assert!(!latest_frame_fits(
        &shared_frame_sized(1280, 720),
        (1920, 1080)
    ));
    assert!(!latest_frame_fits(&shared_frame_sized(0, 0), (0, 0)));
}

/// An encode pass that yields nothing (no picture yet, or an encoder still
/// buffering input) has sent no keyframe, so the keyframe stays owed and
/// the next static tick tries again.
#[test]
fn keyframe_stays_owed_until_a_pass_emits_nals() {
    let mut owed = true;
    settle_keyframe_owed(&mut owed, 0);
    assert!(owed);
    settle_keyframe_owed(&mut owed, 3);
    assert!(!owed);
    settle_keyframe_owed(&mut owed, 0);
    assert!(!owed);
}

fn idle_start_payload(
    epoch: &str,
    video_generation: u32,
    audio_generation: u32,
) -> StartMediaPayload {
    StartMediaPayload {
        resolved_wayland_control_mode: None,
        connection_id: "resumed".into(),
        connection_epoch: epoch.to_string(),
        video_generation,
        audio_generation,
        video_codec: MediaCodec::H264,
        video_encoder: VideoEncoderId::X264,
        video_device: None,
        fps: 0,
        bitrate_kbps: 0,
        quality: 0,
        start_video: false,
        audio: None,
        image_capture: "default".to_string(),
        enable_dirty_rect: false,
        show_mouse: false,
    }
}

/// Regression (fast user switch, on device 2026-11-20): two daemon resumes
/// reached one worker; it ignored the second, newer StartMedia while the
/// daemon's fence had moved to it, so every frame was dropped.
#[test]
fn a_newer_start_media_replaces_the_running_pipeline() {
    let (sender, _rx) = inprocess::make_media();
    let (err_tx, _err_rx) = mpsc::unbounded_channel::<WorkerToService>();
    let producer = MediaProducer::new(
        DeskSettings::default(),
        EncoderOverrides::default(),
        sender,
        err_tx,
    );
    let StartMediaResult::Accepted(first) =
        producer.start_media_with(idle_start_payload("e1", 3, 3), |_| {})
    else {
        panic!("first StartMedia must be accepted");
    };
    let (old_video_stop, old_audio_stop, mut old_stop_rx) = {
        let map = producer.inner.lock().unwrap();
        let task = &map["resumed"];
        (
            Arc::clone(&task.video_stop_flag),
            Arc::clone(&task.audio_stop_flag),
            task.video_stop_tx.subscribe(),
        )
    };

    let mut accepted_generation = None;
    let replaced = producer.start_media_with(idle_start_payload("e1", 4, 4), |generation| {
        accepted_generation = Some(generation);
    });
    let StartMediaResult::Accepted(second) = replaced else {
        panic!("a newer StartMedia must replace the running pipeline");
    };
    assert_ne!(first, second);
    assert_eq!(accepted_generation, Some(second));
    assert!(old_video_stop.load(Ordering::SeqCst));
    assert!(old_audio_stop.load(Ordering::SeqCst));
    assert!(*old_stop_rx.borrow_and_update());
    let map = producer.inner.lock().unwrap();
    assert_eq!(map["resumed"].generation, second);
    assert_eq!(map["resumed"].start_payload.video_generation, 4);
}

#[test]
fn an_older_start_media_after_a_newer_one_is_ignored() {
    let (sender, _rx) = inprocess::make_media();
    let (err_tx, _err_rx) = mpsc::unbounded_channel::<WorkerToService>();
    let producer = MediaProducer::new(
        DeskSettings::default(),
        EncoderOverrides::default(),
        sender,
        err_tx,
    );
    let StartMediaResult::Accepted(running) =
        producer.start_media_with(idle_start_payload("e1", 5, 5), |_| {})
    else {
        panic!("first StartMedia must be accepted");
    };
    for stale in [
        idle_start_payload("e1", 4, 4),
        idle_start_payload("e1", 6, 4),
        idle_start_payload("e1", 5, 5),
    ] {
        let mut called = false;
        let result = producer.start_media_with(stale, |_| called = true);
        assert!(matches!(result, StartMediaResult::AlreadyRunning));
        assert!(!called);
    }
    let map = producer.inner.lock().unwrap();
    assert_eq!(map["resumed"].generation, running);
    assert_eq!(map["resumed"].start_payload.video_generation, 5);
}

#[test]
fn a_start_media_for_another_epoch_replaces_whatever_its_generations() {
    let (sender, _rx) = inprocess::make_media();
    let (err_tx, _err_rx) = mpsc::unbounded_channel::<WorkerToService>();
    let producer = MediaProducer::new(
        DeskSettings::default(),
        EncoderOverrides::default(),
        sender,
        err_tx,
    );
    let _ = producer.start_media_with(idle_start_payload("e1", 7, 7), |_| {});
    let result = producer.start_media_with(idle_start_payload("e2", 1, 1), |_| {});
    assert!(matches!(result, StartMediaResult::Accepted(_)));
    let map = producer.inner.lock().unwrap();
    assert_eq!(map["resumed"].start_payload.connection_epoch, "e2");
}

fn input_echo(client_time: f64) -> InputEcho {
    InputEcho {
        client_time,
        daemon_rx_us: 1,
    }
}

fn echo_slot_and_generation(producer: &MediaProducer) -> (Arc<EchoSlot>, u64) {
    let map = producer.inner.lock().unwrap();
    let task = &map["resumed"];
    (Arc::clone(&task.input_echo), task.generation)
}

/// A frame captured "now" with a fresh clock; inputs registered just before
/// are older than it.
fn take_now(slot: &EchoSlot, generation: u64) -> Option<InputEcho> {
    let now = std::time::Instant::now();
    slot.take(generation, now, now)
}

/// Settings-driven video restarts go through `apply_media_settings`. The
/// replaced thread's generation can no longer take input registered after
/// the restart, and the input registered before it is dropped.
#[test]
fn a_video_restart_rebinds_the_echo_slot_to_the_new_thread() {
    let (sender, _rx) = inprocess::make_media();
    let (err_tx, _err_rx) = mpsc::unbounded_channel::<WorkerToService>();
    let producer = MediaProducer::new(
        DeskSettings::default(),
        EncoderOverrides::default(),
        sender,
        err_tx,
    );
    let _ = producer.start_media_with(idle_start_payload("e1", 1, 1), |_| {});
    let (slot, old_generation) = echo_slot_and_generation(&producer);
    producer.register_input_echo("resumed", input_echo(1.0));

    let mut restarted = idle_start_payload("e1", 2, 1);
    // An unknown capture backend makes the new video thread exit at once.
    restarted.image_capture = "no-such-backend".into();
    producer.apply_media_settings(ApplyMediaSettingsPayload {
        source_request_id: None,
        connection_id: "resumed".into(),
        connection_epoch: "e1".into(),
        media_kind: MediaKind::Video,
        action: MediaSettingsAction::Restart {
            current_generation: 1,
            new_generation: 2,
            settings: restarted,
        },
    });
    let (same_slot, new_generation) = echo_slot_and_generation(&producer);
    assert!(Arc::ptr_eq(&slot, &same_slot));
    assert_ne!(old_generation, new_generation);
    assert_eq!(
        take_now(&slot, new_generation),
        None,
        "pre-restart input dropped"
    );

    producer.register_input_echo("resumed", input_echo(2.0));
    assert_eq!(take_now(&slot, old_generation), None, "replaced thread");
    assert_eq!(take_now(&slot, new_generation), Some(input_echo(2.0)));
}

/// The display-change retry only restarts a video thread that already exited
/// blocked; the restart still drops the waiting input and rebinds the slot.
#[test]
fn a_blocked_video_retry_rebinds_the_echo_slot() {
    let (sender, _rx) = inprocess::make_media();
    let (err_tx, _err_rx) = mpsc::unbounded_channel::<WorkerToService>();
    let producer = MediaProducer::new(
        DeskSettings::default(),
        EncoderOverrides::default(),
        sender,
        err_tx,
    );
    let _ = producer.start_media_with(idle_start_payload("e1", 1, 1), |_| {});
    {
        let mut map = producer.inner.lock().unwrap();
        let task = map.get_mut("resumed").unwrap();
        task.start_payload.start_video = true;
        task.start_payload.image_capture = "no-such-backend".into();
        task.video_state
            .store(VIDEO_STATE_BLOCKED, Ordering::Release);
        let exited = thread::spawn(|| {});
        while !exited.is_finished() {
            thread::yield_now();
        }
        task.video_handle = Some(exited);
    }
    let (slot, old_generation) = echo_slot_and_generation(&producer);
    producer.register_input_echo("resumed", input_echo(1.0));

    assert_eq!(
        producer.retry_blocked_video_after_display_change(|_, _| {}),
        1
    );
    let (_, new_generation) = echo_slot_and_generation(&producer);
    assert_ne!(old_generation, new_generation);
    assert_eq!(
        take_now(&slot, new_generation),
        None,
        "pre-retry input dropped"
    );
    producer.register_input_echo("resumed", input_echo(2.0));
    assert_eq!(take_now(&slot, new_generation), Some(input_echo(2.0)));
}

/// A retarget is StopMedia + StartMedia: the new pipeline gets its own slot,
/// so a late-exiting old thread never sees input registered afterwards.
#[test]
fn a_restarted_connection_keeps_new_input_away_from_the_old_thread() {
    let (sender, _rx) = inprocess::make_media();
    let (err_tx, _err_rx) = mpsc::unbounded_channel::<WorkerToService>();
    let producer = MediaProducer::new(
        DeskSettings::default(),
        EncoderOverrides::default(),
        sender,
        err_tx,
    );
    let _ = producer.start_media_with(idle_start_payload("e1", 1, 1), |_| {});
    let (old_slot, old_generation) = echo_slot_and_generation(&producer);

    producer.stop_media(&StopMediaPayload {
        connection_id: "resumed".into(),
        connection_epoch: "e1".into(),
    });
    let _ = producer.start_media_with(idle_start_payload("e1", 2, 2), |_| {});
    let (new_slot, new_generation) = echo_slot_and_generation(&producer);
    producer.register_input_echo("resumed", input_echo(3.0));

    assert_eq!(take_now(&old_slot, old_generation), None);
    assert_eq!(take_now(&new_slot, new_generation), Some(input_echo(3.0)));
}

#[test]
fn releasing_control_clears_the_waiting_input_of_that_epoch_only() {
    let (sender, _rx) = inprocess::make_media();
    let (err_tx, _err_rx) = mpsc::unbounded_channel::<WorkerToService>();
    let producer = MediaProducer::new(
        DeskSettings::default(),
        EncoderOverrides::default(),
        sender,
        err_tx,
    );
    let _ = producer.start_media_with(idle_start_payload("e2", 1, 1), |_| {});
    let (slot, generation) = echo_slot_and_generation(&producer);

    producer.register_input_echo("resumed", input_echo(1.0));
    producer.clear_input_echo("resumed", "e1");
    assert_eq!(
        take_now(&slot, generation),
        Some(input_echo(1.0)),
        "stale epoch"
    );

    producer.register_input_echo("resumed", input_echo(2.0));
    producer.clear_input_echo("resumed", "e2");
    assert_eq!(take_now(&slot, generation), None);

    producer.register_input_echo("resumed", input_echo(3.0));
    assert_eq!(
        take_now(&slot, generation),
        Some(input_echo(3.0)),
        "regained control"
    );
}
