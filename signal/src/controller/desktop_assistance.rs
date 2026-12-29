//! REST & authenticated TTS WebSocket endpoints for OSS desktop assistance
//! and speech gateway configuration.

use actix_session::Session;
use actix_web::{HttpRequest, HttpResponse, get, post, put, web};
use base64::Engine as _;
use desk_agent_protocol::desktop_assistance::{
    CancelDesktopAssistanceTtsRequest, CancelDesktopAssistanceTtsResponse,
    DesktopAssistanceCapabilities, DesktopAssistanceSessionView,
    DesktopAssistanceUtteranceResponse, MAX_WAV_BYTES, RenewDesktopAssistanceRequest,
    StartDesktopAssistanceRequest, StopDesktopAssistanceRequest, StopDesktopAssistanceResponse,
    SubmitDesktopAssistanceFrameRequest, SubmitDesktopAssistanceFrameResponse, TtsClientMessage,
    TtsServerMessage,
};
use desk_server_user::{model::CurrentUser, service::UserSessionAccessor};
use desk_signal_facade::model::connection::SharedConnectionMap;
use desk_utils::{error::DeskErrorCode, rest::RestResponse};
use futures_util::StreamExt as _;
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use utoipa::ToSchema;

use crate::config::ConfigConnection;
use crate::desktop_assistance::{DesktopAssistanceError, global_desktop_assistance};
use crate::error::DeskSignalError;
use crate::gateway_profiles::{NormalizedBaseUrl, check_normalized_provider_url};
use crate::model_dial::{configured_enforce_public_tls, configured_ssrf_mode};
use crate::speech_gateway::{SpeechGatewayPublic, SpeechGatewayUpdate};

pub const TAG: &str = "DesktopAssistance";

fn require_owner(session: &Session) -> Result<String, DeskSignalError> {
    let user = session.get_current_user::<CurrentUser>().map_err(|e| {
        DeskSignalError::new_custom_error(DeskErrorCode::SYSTEM_ERROR, &e.to_string())
    })?;
    let user = user.ok_or_else(|| {
        DeskSignalError::new_custom_error(
            DeskErrorCode::PERMISSION_ERROR,
            "authentication required",
        )
    })?;
    Ok(user
        .userid
        .unwrap_or_else(|| crate::control_authorizer::SINGLE_ACCOUNT_USER_ID.to_string()))
}

fn map_err(err: DesktopAssistanceError) -> DeskSignalError {
    match err {
        DesktopAssistanceError::Coded(code, msg) => DeskSignalError::new_custom_error(code, &msg),
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct DesktopAssistanceAsrRequest {
    #[serde(default)]
    pub observation_id: Option<String>,
    pub wav_base64: String,
    #[serde(default)]
    pub filename: Option<String>,
}

#[utoipa::path(
    tag = TAG,
    responses((status = 200, body = RestResponse<DesktopAssistanceCapabilities>)),
)]
#[get("/desktop-assistance/capabilities")]
pub async fn get_desktop_assistance_capabilities(
    session: Session,
) -> Result<HttpResponse, DeskSignalError> {
    let _owner = require_owner(&session)?;
    let db = crate::db::get_db();
    let cfg = db.config_read().await;
    let caps = global_desktop_assistance().capabilities(&cfg.ai_gateway, &cfg.speech_gateway);
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(caps)))
}

#[utoipa::path(
    tag = TAG,
    request_body = StartDesktopAssistanceRequest,
    responses((status = 200, body = RestResponse<DesktopAssistanceSessionView>)),
)]
#[post("/desktop-assistance/start")]
pub async fn start_desktop_assistance(
    session: Session,
    connections: web::Data<SharedConnectionMap>,
    body: web::Json<StartDesktopAssistanceRequest>,
) -> Result<HttpResponse, DeskSignalError> {
    let owner = require_owner(&session)?;
    let model_cfg = crate::db::get_db().config_read().await.ai_gateway.clone();
    let view = global_desktop_assistance()
        .start(&owner, connections.get_ref(), &model_cfg, body.into_inner())
        .await
        .map_err(map_err)?;
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(view)))
}

#[utoipa::path(
    tag = TAG,
    request_body = RenewDesktopAssistanceRequest,
    responses((status = 200, body = RestResponse<DesktopAssistanceSessionView>)),
)]
#[post("/desktop-assistance/renew")]
pub async fn renew_desktop_assistance(
    session: Session,
    body: web::Json<RenewDesktopAssistanceRequest>,
) -> Result<HttpResponse, DeskSignalError> {
    let owner = require_owner(&session)?;
    let view = global_desktop_assistance()
        .renew(&owner, &body)
        .map_err(map_err)?;
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(view)))
}

#[utoipa::path(
    tag = TAG,
    request_body = StopDesktopAssistanceRequest,
    responses((status = 200, body = RestResponse<StopDesktopAssistanceResponse>)),
)]
#[post("/desktop-assistance/stop")]
pub async fn stop_desktop_assistance(
    session: Session,
    body: web::Json<StopDesktopAssistanceRequest>,
) -> Result<HttpResponse, DeskSignalError> {
    let owner = require_owner(&session)?;
    let resp = global_desktop_assistance()
        .stop(&owner, &body)
        .map_err(map_err)?;
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(resp)))
}

#[utoipa::path(
    tag = TAG,
    request_body = SubmitDesktopAssistanceFrameRequest,
    responses((status = 200, body = RestResponse<SubmitDesktopAssistanceFrameResponse>)),
)]
#[post("/desktop-assistance/frame")]
pub async fn submit_desktop_assistance_frame(
    session: Session,
    connections: web::Data<SharedConnectionMap>,
    body: web::Json<SubmitDesktopAssistanceFrameRequest>,
) -> Result<HttpResponse, DeskSignalError> {
    let owner = require_owner(&session)?;
    let cfg = crate::db::get_db().config_read().await;
    let model_cfg = cfg.ai_gateway.clone();
    let speech_cfg = cfg.speech_gateway.clone();
    drop(cfg);
    let resp = global_desktop_assistance()
        .submit_frame(
            &owner,
            connections.get_ref(),
            &model_cfg,
            &speech_cfg,
            body.into_inner(),
        )
        .await
        .map_err(map_err)?;
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(resp)))
}

#[utoipa::path(
    tag = TAG,
    request_body = DesktopAssistanceAsrRequest,
    responses((status = 200, body = RestResponse<DesktopAssistanceUtteranceResponse>)),
)]
#[post("/desktop-assistance/asr")]
pub async fn transcribe_desktop_assistance_audio(
    session: Session,
    body: web::Json<DesktopAssistanceAsrRequest>,
) -> Result<HttpResponse, DeskSignalError> {
    let owner = require_owner(&session)?;
    let wav_bytes = base64::engine::general_purpose::STANDARD
        .decode(body.wav_base64.trim())
        .map_err(|_| {
            DeskSignalError::new_custom_error(DeskErrorCode::INVALID_PARAMS, "invalid wav_base64")
        })?;
    if wav_bytes.is_empty() || wav_bytes.len() > MAX_WAV_BYTES {
        return Err(DeskSignalError::new_custom_error(
            DeskErrorCode::INVALID_PARAMS,
            "wav size out of range",
        ));
    }
    let speech_cfg = crate::db::get_db()
        .config_read()
        .await
        .speech_gateway
        .clone();
    let cancel = CancellationToken::new();
    let filename = body.filename.as_deref().unwrap_or("utterance.wav");
    let asr = crate::speech_dial::transcribe_wav(&speech_cfg, &wav_bytes, filename, &cancel)
        .await
        .map_err(|e| {
            DeskSignalError::new_custom_error(
                DeskErrorCode::SPEECH_GATEWAY_UNAVAILABLE,
                &e.to_string(),
            )
        })?;
    let resp = global_desktop_assistance().store_utterance(
        &owner,
        body.observation_id.clone(),
        asr.text,
        asr.duration_ms,
    );
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(resp)))
}

#[utoipa::path(
    tag = TAG,
    request_body = CancelDesktopAssistanceTtsRequest,
    responses((status = 200, body = RestResponse<CancelDesktopAssistanceTtsResponse>)),
)]
#[post("/desktop-assistance/tts/cancel")]
pub async fn cancel_desktop_assistance_tts(
    session: Session,
    body: web::Json<CancelDesktopAssistanceTtsRequest>,
) -> Result<HttpResponse, DeskSignalError> {
    let owner = require_owner(&session)?;
    let resp = global_desktop_assistance()
        .cancel_tts(&owner, &body)
        .map_err(map_err)?;
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(resp)))
}

fn same_origin(req: &HttpRequest) -> bool {
    let Some(origin) = req
        .headers()
        .get(actix_web::http::header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let info = req.connection_info();
    let scheme = match info.scheme() {
        "ws" => "http",
        "wss" => "https",
        scheme => scheme,
    };
    let Ok(expected) = url::Url::parse(&format!("{scheme}://{}", info.host())) else {
        return false;
    };
    let Ok(actual) = url::Url::parse(origin) else {
        return false;
    };
    actual.origin() == expected.origin()
}

#[utoipa::path(
    tag = TAG,
    summary = "Open authenticated WebSocket for desktop assistance TTS PCM playback",
    responses((status = 101, description = "WebSocket 24 kHz mono PCM stream")),
)]
#[get("/api/desktop-assistance/tts/ws")]
pub async fn desktop_assistance_tts_ws(
    req: HttpRequest,
    payload: web::Payload,
    session: Session,
) -> Result<HttpResponse, actix_web::Error> {
    if !same_origin(&req) {
        return Ok(HttpResponse::Forbidden().body("WebSocket Origin does not match this server"));
    }
    let Ok(owner) = require_owner(&session) else {
        return Ok(HttpResponse::Unauthorized().finish());
    };
    let (response, mut ws_session, stream) = actix_ws::handle(&req, payload)?;
    let mut stream = stream.max_frame_size(16 * 1024);

    actix_web::rt::spawn(async move {
        let mut current_cancel: Option<(u64, CancellationToken)> = None;
        while let Some(Ok(msg)) = stream.next().await {
            let actix_ws::Message::Text(text) = msg else {
                if matches!(msg, actix_ws::Message::Close(_)) {
                    break;
                }
                continue;
            };
            let Ok(parsed) = serde_json::from_str::<TtsClientMessage>(&text) else {
                continue;
            };
            match parsed {
                TtsClientMessage::Cancel { play_generation } => {
                    if let Some((generation, token)) = current_cancel.as_ref()
                        && *generation == play_generation
                    {
                        token.cancel();
                        current_cancel = None;
                    }
                }
                TtsClientMessage::Start {
                    observation_id,
                    answer_id,
                    play_generation,
                } => {
                    if let Some((_, prev)) = current_cancel.take() {
                        prev.cancel();
                    }
                    let (answer_text, cancel) = match global_desktop_assistance().lookup_tts_text(
                        &owner,
                        &observation_id,
                        &answer_id,
                        play_generation,
                    ) {
                        Ok(v) => v,
                        Err(DesktopAssistanceError::Coded(code, message)) => {
                            let err_json = serde_json::to_string(&TtsServerMessage::Error {
                                play_generation,
                                code: code.code(),
                                message,
                            })
                            .unwrap_or_default();
                            let _ = ws_session.text(err_json).await;
                            continue;
                        }
                    };
                    current_cancel = Some((play_generation, cancel.clone()));
                    let speech_cfg = crate::db::get_db()
                        .config_read()
                        .await
                        .speech_gateway
                        .clone();
                    let ready = serde_json::to_string(&TtsServerMessage::Ready {
                        play_generation,
                        sample_rate_hz: 24_000,
                    })
                    .unwrap_or_default();
                    let _ = ws_session.text(ready).await;

                    let mut stream_ws = ws_session.clone();
                    actix_web::rt::spawn(async move {
                        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(16);
                        let mut fwd_ws = stream_ws.clone();
                        let fwd = actix_web::rt::spawn(async move {
                            while let Some(chunk) = rx.recv().await {
                                if fwd_ws.binary(chunk).await.is_err() {
                                    break;
                                }
                            }
                        });
                        let billed_chars = answer_text.chars().count() as u64;
                        let dial_res = crate::speech_dial::stream_tts_pcm(
                            &speech_cfg,
                            &answer_text,
                            None,
                            &cancel,
                            tx,
                        )
                        .await;
                        let _ = fwd.await;
                        match dial_res {
                            Ok(_) => {
                                let done = serde_json::to_string(&TtsServerMessage::Finish {
                                    play_generation,
                                    billed_chars,
                                })
                                .unwrap_or_default();
                                let _ = stream_ws.text(done).await;
                            }
                            Err(crate::speech_dial::SpeechDialError::Cancelled) => {}
                            Err(err) => {
                                let err_json = serde_json::to_string(&TtsServerMessage::Error {
                                    play_generation,
                                    code: DeskErrorCode::SPEECH_GATEWAY_UNAVAILABLE.code(),
                                    message: err.to_string(),
                                })
                                .unwrap_or_default();
                                let _ = stream_ws.text(err_json).await;
                            }
                        }
                    });
                }
            }
        }
        if let Some((_, token)) = current_cancel.take() {
            token.cancel();
        }
        let _ = ws_session.close(None).await;
    });

    Ok(response)
}

#[utoipa::path(
    tag = TAG,
    responses((status = 200, body = RestResponse<SpeechGatewayPublic>)),
)]
#[get("/speech-gateway")]
pub async fn get_speech_gateway(session: Session) -> Result<HttpResponse, DeskSignalError> {
    let _owner = require_owner(&session)?;
    let view = crate::db::get_db()
        .config_read()
        .await
        .speech_gateway
        .public_view();
    Ok(HttpResponse::Ok()
        .insert_header(("Cache-Control", "no-store"))
        .json(RestResponse::succeed_with_data(view)))
}

#[utoipa::path(
    tag = TAG,
    request_body = SpeechGatewayUpdate,
    responses((status = 200, body = RestResponse<SpeechGatewayPublic>)),
)]
#[put("/speech-gateway")]
pub async fn update_speech_gateway(
    session: Session,
    body: web::Json<SpeechGatewayUpdate>,
) -> Result<HttpResponse, DeskSignalError> {
    let _owner = require_owner(&session)?;
    let update = body.into_inner();
    if let Some(raw_url) = update.base_url.as_deref()
        && !raw_url.trim().is_empty()
    {
        let normalized = NormalizedBaseUrl::parse(raw_url).map_err(|e| {
            DeskSignalError::new_custom_error(DeskErrorCode::INVALID_PARAMS, &e.to_string())
        })?;
        check_normalized_provider_url(
            &normalized,
            configured_ssrf_mode(),
            configured_enforce_public_tls(),
        )
        .map_err(|e| {
            DeskSignalError::new_custom_error(DeskErrorCode::INVALID_PARAMS, &e.to_string())
        })?;
    }
    let saved = crate::speech_gateway::save_update(crate::db::get_db(), update).await?;
    Ok(HttpResponse::Ok()
        .insert_header(("Cache-Control", "no-store"))
        .json(RestResponse::succeed_with_data(saved.public_view())))
}

#[cfg(test)]
mod tests {
    use super::same_origin;
    use actix_web::{HttpRequest, test::TestRequest};

    fn request(origin: Option<&str>, headers: &[(&str, &str)]) -> HttpRequest {
        let mut req = TestRequest::get().insert_header(("Host", "localhost:5174"));
        if let Some(origin) = origin {
            req = req.insert_header(("Origin", origin));
        }
        for &(name, value) in headers {
            req = req.insert_header((name, value));
        }
        req.to_http_request()
    }

    #[test]
    fn tts_ws_same_origin_accepts_matching_http_and_ws_origins_and_rejects_others() {
        assert!(same_origin(&request(Some("http://localhost:5174"), &[])));
        assert!(same_origin(&request(
            Some("http://localhost:5174"),
            &[("X-Forwarded-Proto", "ws")],
        )));
        assert!(same_origin(&request(
            Some("https://localhost:5174"),
            &[("X-Forwarded-Proto", "wss")],
        )));
        assert!(!same_origin(&request(None, &[])));
        assert!(!same_origin(&request(Some("http://evil.example"), &[])));
        assert!(!same_origin(&request(Some("http://localhost:5175"), &[])));
        assert!(!same_origin(&request(
            Some("http://localhost:5174"),
            &[("X-Forwarded-Proto", "wss")],
        )));
    }
}
