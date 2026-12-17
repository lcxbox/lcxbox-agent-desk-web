use super::settings::{applicable, has_host};
use crate::{
    error::{DeskError, DeskErrorCode},
    model::{
        settings::{Settings, SharedSettings},
        settings_coordinator::SettingsCoordinator,
    },
};
use actix_web::{HttpResponse, get, patch, web};
use desk_capture_engine::{
    audio_encoder::audio_encoder_factory::list_audio_encoder,
    model::{audio_capture::AudioCaptureType, image_capture::ImageCaptureType},
    video_encoder::video_encoder_factory::list_video_encoder,
};
use desk_signal_facade::model::{
    audio_capture::SelectedAudioDevice, desk_settings::LinuxInputControlMode,
};
use desk_utils::rest::RestResponse;
use serde::{Deserialize, Serialize};
use strum::IntoEnumIterator;
use utoipa::ToSchema;

// Use the compiled enum variants, not live device enumeration. A service
// daemon may have no interactive session or capture permissions of its own.
fn image_captures() -> Vec<String> {
    ImageCaptureType::iter()
        .map(|v| Into::<&'static str>::into(v).to_owned())
        .collect()
}

fn audio_captures() -> Vec<String> {
    AudioCaptureType::iter()
        .map(|v| Into::<&'static str>::into(v).to_owned())
        .collect()
}

#[derive(Serialize, ToSchema)]
pub struct DesktopPreferences {
    pub image_captures: Vec<String>,
    pub audio_captures: Vec<String>,
    pub video_encoders: Vec<String>,
    pub audio_encoders: Vec<String>,
    pub image_capture: Option<String>,
    pub video_device_name: String,
    pub show_mouse: bool,
    pub video_encoder: Option<String>,
    pub video_quality: u32,
    pub video_fps: u32,
    pub enable_dirty_rect: bool,
    pub adaptive_bitrate: bool,
    pub audio_capture: Option<String>,
    pub audio_device: Option<SelectedAudioDevice>,
    pub audio_encoder: Option<String>,
    pub wayland_supported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wayland_control_mode: Option<String>,
}
impl DesktopPreferences {
    fn read(s: &Settings) -> Self {
        let d = &s.desk;
        Self {
            image_captures: image_captures(),
            audio_captures: audio_captures(),
            video_encoders: list_video_encoder(),
            audio_encoders: list_audio_encoder(),
            image_capture: d.image_capture.clone(),
            video_device_name: d.video_device_name.clone(),
            show_mouse: d.show_mouse,
            video_encoder: d.video_encoder.clone(),
            video_quality: d.video_quality,
            video_fps: d.video_fps,
            enable_dirty_rect: d.enable_dirty_rect,
            adaptive_bitrate: d.adaptive_bitrate,
            audio_capture: d.audio_capture.clone(),
            audio_device: d.audio_device.clone(),
            audio_encoder: d.audio_encoder.clone(),
            wayland_supported: cfg!(target_os = "linux"),
            wayland_control_mode: if cfg!(target_os = "linux") {
                d.wayland_control_mode.clone()
            } else {
                None
            },
        }
    }
}
#[derive(Default, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DesktopPatch {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::nullable"
    )]
    #[schema(value_type=Option<String>, required=false)]
    pub image_capture: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=String, required=false)]
    pub video_device_name: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=bool, required=false)]
    pub show_mouse: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::nullable"
    )]
    #[schema(value_type=Option<String>, required=false)]
    pub video_encoder: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=u32, required=false)]
    pub video_quality: Option<u32>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=u32, required=false)]
    pub video_fps: Option<u32>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=bool, required=false)]
    pub enable_dirty_rect: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=bool, required=false)]
    pub adaptive_bitrate: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::nullable"
    )]
    #[schema(value_type=Option<String>, required=false)]
    pub audio_capture: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::nullable"
    )]
    #[schema(value_type=Option<SelectedAudioDevice>, required=false)]
    pub audio_device: Option<Option<SelectedAudioDevice>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::nullable"
    )]
    #[schema(value_type=Option<String>, required=false)]
    pub audio_encoder: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::nullable"
    )]
    #[schema(value_type=Option<String>, required=false)]
    pub wayland_control_mode: Option<Option<String>>,
}

impl DesktopPatch {
    fn apply(self, s: &mut Settings) -> Result<(), DeskError> {
        applicable(has_host(&s.args.startup_mode))?;
        // Build capabilities are stable here. Actual monitor and device IDs
        // must be resolved against the selected worker at session admission.
        if matches!(&self.image_capture, Some(Some(v)) if !image_captures().contains(v))
            || matches!(&self.audio_capture, Some(Some(v)) if !audio_captures().contains(v))
            || matches!(&self.video_encoder, Some(Some(v)) if !list_video_encoder().contains(v))
            || matches!(&self.audio_encoder, Some(Some(v)) if !list_audio_encoder().contains(v))
        {
            return DeskError::custom_error(
                DeskErrorCode::INVALID_PARAMS,
                "Unsupported capture backend or encoder",
            );
        }
        if let Some(mode) = &self.wayland_control_mode {
            applicable(cfg!(target_os = "linux"))?;
            if mode
                .as_deref()
                .is_some_and(|v| LinuxInputControlMode::parse(v).is_none())
            {
                return DeskError::custom_error(
                    DeskErrorCode::INVALID_PARAMS,
                    "Invalid Wayland mode",
                );
            }
        }
        if self.video_quality.is_some_and(|q| q > 63) || self.video_fps == Some(0) {
            return DeskError::custom_error(
                DeskErrorCode::INVALID_PARAMS,
                "Invalid video settings",
            );
        }

        let d = &mut s.desk;
        if let Some(v) = self.image_capture {
            d.image_capture = v;
        }
        if let Some(v) = self.video_device_name {
            d.video_device_name = v;
        }
        if let Some(v) = self.show_mouse {
            d.show_mouse = v;
        }
        if let Some(v) = self.video_encoder {
            d.video_encoder = v;
        }
        if let Some(v) = self.video_quality {
            d.video_quality = v;
        }
        if let Some(v) = self.video_fps {
            d.video_fps = v;
        }
        if let Some(v) = self.enable_dirty_rect {
            d.enable_dirty_rect = v;
        }
        if let Some(v) = self.adaptive_bitrate {
            d.adaptive_bitrate = v;
        }
        if let Some(v) = self.audio_capture {
            d.audio_capture = v;
        }
        if let Some(v) = self.audio_device {
            d.audio_device = v;
        }
        if let Some(v) = self.audio_encoder {
            d.audio_encoder = v;
        }
        if let Some(v) = self.wayland_control_mode {
            d.wayland_control_mode = v;
        }
        Ok(())
    }
}

#[utoipa::path(tag="Settings",responses((status=200,body=RestResponse<DesktopPreferences>)))]
#[get("/settings/desktop")]
pub async fn query_desktop_preferences(
    settings: web::Data<SharedSettings>,
) -> Result<HttpResponse, DeskError> {
    let s = settings.read().await;
    applicable(has_host(&s.args.startup_mode))?;
    Ok(
        HttpResponse::Ok().json(RestResponse::succeed_with_data(DesktopPreferences::read(
            &s,
        ))),
    )
}
#[utoipa::path(tag="Settings",request_body=DesktopPatch,responses((status=200,body=RestResponse<DesktopPreferences>)))]
#[patch("/settings/desktop")]
pub async fn update_desktop_preferences(
    p: web::Json<DesktopPatch>,
    coordinator: web::Data<SettingsCoordinator>,
) -> Result<HttpResponse, DeskError> {
    let p = p.into_inner();
    let (_, view) = coordinator
        .commit_and_read(move |s| p.apply(s), DesktopPreferences::read)
        .await?;
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(view)))
}
#[derive(Serialize, ToSchema)]
pub struct TerminalPreferences {
    pub commands: Vec<Vec<String>>,
    pub current_terminal: Option<Vec<String>>,
}
#[derive(Default, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TerminalPatch {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::nullable"
    )]
    #[schema(value_type=Option<Vec<String>>, required=false)]
    pub current_terminal: Option<Option<Vec<String>>>,
}

async fn available(settings: web::Data<SharedSettings>) -> Result<Vec<Vec<String>>, DeskError> {
    applicable(has_host(&settings.read().await.args.startup_mode))?;
    Ok(crate::service::terminal::fetch_terminal_list(settings)
        .await?
        .commands)
}
#[utoipa::path(tag="Settings",responses((status=200,body=RestResponse<TerminalPreferences>)))]
#[get("/settings/terminal")]
pub async fn query_terminal_preferences(
    settings: web::Data<SharedSettings>,
) -> Result<HttpResponse, DeskError> {
    let commands = available(settings.clone()).await?;
    let current_terminal = settings.read().await.terminal.current_terminal.clone();
    Ok(
        HttpResponse::Ok().json(RestResponse::succeed_with_data(TerminalPreferences {
            commands,
            current_terminal,
        })),
    )
}
#[utoipa::path(tag="Settings",request_body=TerminalPatch,responses((status=200,body=RestResponse<TerminalPreferences>)))]
#[patch("/settings/terminal")]
pub async fn update_terminal_preferences(
    p: web::Json<TerminalPatch>,
    settings: web::Data<SharedSettings>,
    coordinator: web::Data<SettingsCoordinator>,
) -> Result<HttpResponse, DeskError> {
    let commands = available(settings).await?;
    let p = p.into_inner();
    if let Some(Some(current)) = &p.current_terminal
        && !commands.contains(current)
    {
        return DeskError::custom_error(DeskErrorCode::INVALID_PARAMS, "Unavailable terminal");
    }
    let (_, current_terminal) = coordinator
        .commit_and_read(
            move |s| {
                if let Some(v) = p.current_terminal {
                    s.terminal.current_terminal = v;
                }
                Ok(())
            },
            |s| s.terminal.current_terminal.clone(),
        )
        .await?;
    Ok(
        HttpResponse::Ok().json(RestResponse::succeed_with_data(TerminalPreferences {
            commands,
            current_terminal,
        })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::settings::StartupMode;
    use actix_web::{App, test};
    use desk_signal_facade::model::{
        media_capability::VideoEncoderId,
        remote_session::{SuggestedSessionSettings, SuggestedVideoEncoder},
    };
    use serde_json::{Value, json};
    use std::sync::Arc;

    #[actix_web::test]
    async fn preferences_require_a_host_and_patch_only_supplied_fields() {
        for mode in [
            StartupMode::Default,
            StartupMode::DeskServer,
            StartupMode::ServiceDaemon,
            StartupMode::Signaling,
        ] {
            let directory = tempfile::tempdir().unwrap();
            let mut settings = Settings::for_test_config(&directory.path().join("config.toml"));
            settings.args.startup_mode = mode.clone();
            settings.encoder_overrides.h264_encoder.gop = Some(97);
            let security = settings.security.clone();
            let args = settings.args.clone();
            let shared = Arc::new(SharedSettings::from(settings));
            let coordinator = SettingsCoordinator::new(shared.clone(), security);
            let app = test::init_service(
                App::new()
                    .app_data(web::Data::from(shared.clone()))
                    .app_data(web::Data::new(coordinator))
                    .service(query_desktop_preferences)
                    .service(update_desktop_preferences)
                    .service(query_terminal_preferences)
                    .service(update_terminal_preferences),
            )
            .await;
            let desktop = "/settings/desktop";
            let get = |path: &str| test::TestRequest::get().uri(path).to_request();
            let patch = |path: &str, body: Value| {
                test::TestRequest::patch()
                    .uri(path)
                    .set_json(body)
                    .to_request()
            };
            if mode == StartupMode::Signaling {
                for request in [
                    get(desktop),
                    patch(desktop, json!({"video_fps": 31})),
                    get("/settings/terminal"),
                    patch("/settings/terminal", json!({"current_terminal": null})),
                ] {
                    let response: Value = test::call_and_read_body_json(&app, request).await;
                    assert_eq!(response["code"], json!(DeskErrorCode::PRECONDITION_FAILED));
                    assert!(response["data"].is_null());
                }
                continue;
            }
            let view: Value = test::call_and_read_body_json(&app, get(desktop)).await;
            let options = &view["data"];
            assert_eq!(options["video_encoders"], json!(list_video_encoder()));
            assert_eq!(options["audio_encoders"], json!(["Opus"]));
            assert_eq!(options["wayland_supported"], cfg!(target_os = "linux"));
            let proposal = json!({
                "image_capture": options["image_captures"][0],
                "video_device_name": "selected-display",
                "show_mouse": false,
                "video_encoder": "H264",
                "video_quality": 0,
                "video_fps": 31,
                "enable_dirty_rect": false,
                "adaptive_bitrate": false,
                "audio_capture": options["audio_captures"][0],
                "audio_device": {"audio_data_flow": "Render", "audio_device_id": "selected-device"},
                "audio_encoder": "Opus"
            });
            let response: Value =
                test::call_and_read_body_json(&app, patch(desktop, proposal.clone())).await;
            for (key, value) in proposal.as_object().unwrap() {
                assert_eq!(&response["data"][key], value, "{key}");
            }
            let refreshed: Value = test::call_and_read_body_json(&app, get(desktop)).await;
            assert_eq!(response["data"], refreshed["data"]);
            let host = Settings::load_readonly(&args).unwrap();
            let suggested = SuggestedSessionSettings::from_host_settings(&host.desk, true);
            assert_eq!(
                suggested.video_encoder,
                Some(SuggestedVideoEncoder::Known(VideoEncoderId::OpenH264))
            );
            assert_eq!(suggested.video_quality, 0);
            assert_eq!(suggested.video_fps, 31);
            assert!(suggested.audio_device.is_some());
            let cleared: Value = test::call_and_read_body_json(
                &app,
                patch(
                    desktop,
                    json!({"video_encoder": null, "audio_device": null}),
                ),
            )
            .await;
            assert!(cleared["data"]["video_encoder"].is_null());
            assert!(cleared["data"]["audio_device"].is_null());
            let reloaded = Settings::load_readonly(&args).unwrap();
            assert_eq!(reloaded.desk.video_encoder, None);
            assert_eq!(reloaded.desk.audio_device, None);
            assert_eq!(reloaded.desk.video_fps, 31);
            assert_eq!(reloaded.encoder_overrides.h264_encoder.gop, Some(97));
        }
    }

    #[actix_web::test]
    async fn only_supported_backends_and_encoders_are_writable() {
        let mut settings = Settings::default();
        let choices = DesktopPreferences::read(&settings);
        let apply = |value: Value, s: &mut Settings| {
            serde_json::from_value::<DesktopPatch>(value)
                .unwrap()
                .apply(s)
        };
        for (key, choices) in [
            ("image_capture", choices.image_captures),
            ("audio_capture", choices.audio_captures),
            ("video_encoder", choices.video_encoders),
            ("audio_encoder", choices.audio_encoders),
        ] {
            assert!(!choices.is_empty());
            for name in choices {
                apply(json!({(key): name}), &mut settings).unwrap();
            }
            let before = settings.desk.clone();
            assert!(apply(json!({(key): "unknown", "video_fps": 1}), &mut settings).is_err());
            assert_eq!(settings.desk, before);
            apply(json!({(key): null}), &mut settings).unwrap();
        }
        assert_eq!(
            apply(json!({"video_encoder": "AV1"}), &mut settings).is_ok(),
            list_video_encoder().iter().any(|v| v == "AV1")
        );
        for mode in [
            json!("none"),
            json!("auto"),
            json!("uinput"),
            json!("portal"),
            Value::Null,
        ] {
            assert_eq!(
                apply(json!({"wayland_control_mode":mode}), &mut settings).is_ok(),
                cfg!(target_os = "linux")
            );
        }
        for value in [
            json!({"video_quality": 64}),
            json!({"video_fps": 0}),
            json!({"wayland_control_mode": "invalid"}),
        ] {
            assert!(apply(value, &mut settings).is_err());
        }
        for value in [
            json!({"video_quality": null}),
            json!({"image_captures": []}),
            json!({"encoder_overrides": {}}),
        ] {
            assert!(serde_json::from_value::<DesktopPatch>(value).is_err());
        }
    }
}
