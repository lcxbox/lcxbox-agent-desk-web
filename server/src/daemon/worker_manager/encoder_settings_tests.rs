use super::{WorkerProfile, worker_account_redacted_json, worker_settings_json};
use crate::model::settings::{Args, Settings, SettingsStore, encoder_overrides::EncoderOverrides};
use desk_capture_engine::audio_encoder::audio_encoder_factory::create_audio_encoder;
use desk_capture_engine::model::audio_capture::WaveFormat;
use desk_capture_engine::video_encoder::video_encoder_factory::create_video_encoder;
use desk_signal_facade::model::{
    desk_settings::DeskSettings,
    image_capture::{DisplayInfo, DisplayRect},
    media_capability::VideoEncoderId,
};

fn display(width: i32, height: i32) -> DisplayInfo {
    DisplayInfo {
        desktop_coordinates: DisplayRect {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        },
        ..Default::default()
    }
}

const DESK: &str = r#"
[desk]
video_encoder = "H264"
audio_encoder = "OPUS"
video_quality = 32
video_fps = 42
display_name = "test display"
show_mouse = false
enable_d3d_debug = true

[desk.x264_encoder]
quality = 9
[desk.h264_encoder]
bps = 9000
gop = 9
[desk.vp8_encoder]
quality = 8
[desk.vp9_encoder]
quality = 7
[desk.av1_encoder]
preset = 2
[desk.opus_encoder]
application = "LowDelay"
"#;

const OVERRIDES: &str = r#"
[encoder_overrides.x264_encoder]
quality = 28
gop = 61
[encoder_overrides.h264_encoder]
gop = 72
[encoder_overrides.vp8_encoder]
quality = 37
bps = 2500000
[encoder_overrides.vp9_encoder]
quality = 27
bps = 1500000
[encoder_overrides.av1_encoder]
preset = 9
crf = 22
rtc = false
[encoder_overrides.opus_encoder]
application = "Voip"
"#;

#[test]
fn only_sparse_overrides_survive_disk_and_both_worker_init_paths() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let args = Args {
        config_file_path: Some(path.clone()),
        ..Default::default()
    };
    let store = SettingsStore::resolve(&args).unwrap();
    let load = || Settings::load_readonly_from_store(&args, store.clone()).unwrap();
    let screen = display(1280, 720);
    for has_overrides in [false, true] {
        let extra = if has_overrides { OVERRIDES } else { "" };
        std::fs::write(&path, format!("enable_d3d_debug = false\n{DESK}{extra}")).unwrap();
        let mut host = load();
        for custom in [has_overrides, false] {
            host.save().unwrap();
            let data = std::fs::read_to_string(&path).unwrap();
            assert_eq!(data.contains("[encoder_overrides"), custom);
            assert!(!data.contains("[desk.h264_encoder]"));
            host = load();
            assert_eq!(host.enable_d3d_debug, Some(false));
            for json in [
                worker_account_redacted_json(&host).unwrap(),
                worker_settings_json(&host, WorkerProfile::RestrictedDesktop).unwrap(),
            ] {
                let document: serde_json::Value = serde_json::from_str(&json).unwrap();
                for field in [
                    "x264_encoder",
                    "h264_encoder",
                    "vp8_encoder",
                    "vp9_encoder",
                    "av1_encoder",
                    "opus_encoder",
                    "enable_d3d_debug",
                ] {
                    assert!(document["desk"].get(field).is_none(), "{field}");
                }
                let worker: Settings = serde_json::from_str(&json).unwrap();
                assert_eq!(worker.encoder_overrides, host.encoder_overrides);
                assert_eq!(
                    worker.desk,
                    DeskSettings {
                        video_encoder: Some("H264".into()),
                        audio_encoder: Some("OPUS".into()),
                        video_quality: 32,
                        video_fps: 42,
                        show_mouse: false,
                        display_name: Some("test display".into()),
                        ..Default::default()
                    }
                );
                let input =
                    worker
                        .encoder_overrides
                        .video(&worker.desk, VideoEncoderId::OpenH264, &screen);
                let h264 = input.get_h264_encoder_settings(&screen);
                assert_eq!(h264.gop, if custom { 72 } else { 120 });
                assert_eq!(h264.bps, worker.desk.get_h264_encoder_settings(&screen).bps);
                assert!(create_video_encoder(&input, &screen).is_ok());
            }
            host.encoder_overrides = EncoderOverrides::default();
        }
    }
}

#[test]
fn rebuilding_resolves_dynamic_bitrate_per_session_and_per_encoder() {
    let settings: Settings = toml::from_str(OVERRIDES).unwrap();
    let mut overrides = settings.encoder_overrides;
    let mut previous_rate = None;
    for (screen, fps, quality) in [(display(1280, 720), 30, 40), (display(1920, 1080), 60, 19)] {
        let source = DeskSettings {
            video_fps: fps,
            video_quality: quality,
            ..Default::default()
        };
        let resolved = |codec| overrides.video(&source, codec, &screen);
        let h264 = resolved(VideoEncoderId::OpenH264).h264_encoder.unwrap();
        assert_eq!(
            (h264.gop, h264.bps),
            (72, source.get_h264_encoder_settings(&screen).bps)
        );
        assert_ne!(previous_rate, Some(h264.bps));
        previous_rate = Some(h264.bps);
        let x264 = resolved(VideoEncoderId::X264).x264_encoder.unwrap();
        assert_eq!((x264.quality, x264.gop), (28, 61));
        let vp8 = resolved(VideoEncoderId::Vp8).vp8_encoder.unwrap();
        let vp9 = resolved(VideoEncoderId::Vp9).vp9_encoder.unwrap();
        assert_eq!((vp8.quality, vp8.bps), (37, 2_500_000));
        assert_eq!((vp9.quality, vp9.bps), (27, 1_500_000));
        let av1 = resolved(VideoEncoderId::Av1).get_av1_encoder_settings(&screen);
        assert_eq!((av1.crf, av1.preset, av1.rtc), (22, 9, false));
        let mut reference = source.clone();
        reference.video_quality = 22;
        assert_eq!(
            av1.target_bps,
            reference.get_av1_encoder_settings(&screen).target_bps
        );
        assert!(source.h264_encoder.is_none());
    }
    let screen = display(1280, 720);
    let source = DeskSettings::default();
    overrides.h264_encoder.bps = Some(2_500_000);
    overrides.av1_encoder.target_bps = Some(1_300_000);
    overrides.av1_encoder.rtc = Some(true);
    let h264 = overrides.video(&source, VideoEncoderId::OpenH264, &screen);
    assert_eq!(h264.get_h264_encoder_settings(&screen).bps, 2_500_000);
    let av1 = overrides
        .video(&source, VideoEncoderId::Av1, &screen)
        .get_av1_encoder_settings(&screen);
    assert!(av1.rtc);
    assert_eq!(av1.target_bps, 1_300_000);
}

#[test]
fn opus_application_keeps_the_negotiated_frame_layout() {
    for application in ["Audio", "Voip", "LowDelay"] {
        let mut settings = DeskSettings::default();
        let mut overrides = EncoderOverrides::default();
        overrides.opus_encoder.application = Some(application.into());
        overrides.apply_audio(&mut settings);
        let opus = settings.opus_encoder.as_ref().unwrap();
        assert_eq!(opus.application, application);
        assert_eq!((opus.channels, opus.sample_rate), (2, 48_000));
        let wave = WaveFormat {
            format_tag: 3,
            channels: 2,
            samples_per_sec: 48_000,
            avg_bytes_per_sec: 384_000,
            block_align: 8,
            bits_per_sample: 32,
        };
        assert!(create_audio_encoder(&settings, wave).is_ok());
    }
}

#[test]
fn worker_init_strips_all_four_gateway_sections_and_keys() {
    use desk_diagnose_core::model_profile::{OutputLimitField, WireProtocol};
    use desk_signal::gateway_profiles::{SavedApprovalGatewayProfile, SavedMainGatewayProfile};

    let mut host = Settings::default();
    host.global_config.ai_gateway.wire_protocol = Some(WireProtocol::OpenAiChatCompletions);
    host.global_config.ai_gateway.model = Some("main-active-model".into());
    host.global_config.ai_gateway.base_url = Some("https://main.example/v1".into());
    host.global_config.ai_gateway.api_key = Some("synthetic-main-active-secret".into());
    host.global_config.ai_gateway.max_context_tokens = Some(131_072);

    host.global_config.approval_gateway.gateway.wire_protocol =
        Some(WireProtocol::AnthropicMessages);
    host.global_config.approval_gateway.gateway.model = Some("approval-active-model".into());
    host.global_config.approval_gateway.gateway.base_url = Some("https://approval.example".into());
    host.global_config.approval_gateway.gateway.api_key =
        Some("synthetic-approval-active-secret".into());
    host.global_config
        .approval_gateway
        .gateway
        .max_context_tokens = Some(131_072);

    host.global_config
        .ai_gateway_profiles
        .profiles
        .push(SavedMainGatewayProfile {
            id: uuid::Uuid::new_v4().to_string(),
            name: "Main Saved".into(),
            wire_protocol: WireProtocol::OpenAiResponses,
            model: "main-saved-model".into(),
            base_url: "https://main-saved.example/v1".into(),
            output_limit_field: OutputLimitField::MaxOutputTokens,
            max_context_tokens: 131_072,
            api_key: Some("synthetic-main-profile-secret".into()),
            supports_image_input: false,
            reasoning_contract: Default::default(),
            anthropic_prefix_binding: false,
            profile_schema_version: 2,
            request_options: serde_json::json!({}),
            runtime_max_output_tokens: 4096,
            response_format: Default::default(),
        });
    host.global_config
        .approval_gateway_profiles
        .profiles
        .push(SavedApprovalGatewayProfile {
            id: uuid::Uuid::new_v4().to_string(),
            name: "Approval Saved".into(),
            wire_protocol: WireProtocol::OpenAiChatCompletions,
            model: "approval-saved-model".into(),
            base_url: "https://approval-saved.example/v1".into(),
            output_limit_field: OutputLimitField::MaxTokens,
            max_context_tokens: 131_072,
            api_key: Some("synthetic-approval-profile-secret".into()),
            reasoning_contract: Default::default(),
            anthropic_prefix_binding: false,
            profile_schema_version: 2,
            request_options: serde_json::json!({}),
            runtime_max_output_tokens: 4096,
        });

    for json in [
        worker_account_redacted_json(&host).unwrap(),
        worker_settings_json(&host, WorkerProfile::SessionUser).unwrap(),
        worker_settings_json(&host, WorkerProfile::RestrictedDesktop).unwrap(),
    ] {
        for secret in [
            "synthetic-main-active-secret",
            "synthetic-approval-active-secret",
            "synthetic-main-profile-secret",
            "synthetic-approval-profile-secret",
        ] {
            assert!(!json.contains(secret), "leaked {secret}");
        }
        let decoded: Settings = serde_json::from_str(&json).unwrap();
        assert!(decoded.global_config.ai_gateway.api_key.is_none());
        assert!(
            decoded
                .global_config
                .approval_gateway
                .gateway
                .api_key
                .is_none()
        );
        assert!(
            decoded
                .global_config
                .ai_gateway_profiles
                .profiles
                .is_empty()
        );
        assert!(
            decoded
                .global_config
                .approval_gateway_profiles
                .profiles
                .is_empty()
        );
    }

    // Host settings remain completely untouched.
    assert_eq!(
        host.global_config.ai_gateway.api_key.as_deref(),
        Some("synthetic-main-active-secret")
    );
    assert_eq!(
        host.global_config
            .approval_gateway
            .gateway
            .api_key
            .as_deref(),
        Some("synthetic-approval-active-secret")
    );
    assert_eq!(host.global_config.ai_gateway_profiles.profiles.len(), 1);
    assert_eq!(
        host.global_config.approval_gateway_profiles.profiles.len(),
        1
    );
}
