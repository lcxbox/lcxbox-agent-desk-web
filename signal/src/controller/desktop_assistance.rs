//! REST & authenticated TTS WebSocket endpoints for OSS desktop assistance
//! and speech gateway configuration.

use actix_session::Session;
use actix_web::{HttpRequest, HttpResponse, get, post, put, web};
use base64::Engine as _;
use desk_agent_protocol::desktop_assistance::{
    CancelDesktopAssistanceTtsRequest, CancelDesktopAssistanceTtsResponse,
    DesktopAssistanceCapabilities, DesktopAssistanceSessionView,
    DesktopAssistanceUtteranceResponse, InitCollaborationSessionRequest,
    InitCollaborationSessionResponse, IssueDesktopAssistanceTtsTicketRequest,
    IssueDesktopAssistanceTtsTicketResponse, MAX_FRAME_MULTIPART_BYTES, MAX_WAV_BYTES,
    RenewDesktopAssistanceRequest, StartDesktopAssistanceRequest, StopDesktopAssistanceRequest,
    StopDesktopAssistanceResponse, SubmitDesktopAssistanceFrameResponse, TtsClientMessage,
    TtsServerMessage, UpdateCollaborationScopeRequest, UpdateCollaborationScopeResponse,
    encode_tts_pcm_frame,
};
use desk_diagnose_core::desktop_assistance::{
    clamp_asr_duration_ms, estimate_wav_duration_ms, parse_frame_multipart, validate_jpeg_bytes,
};
use desk_server_user::{model::CurrentUser, service::UserSessionAccessor};
use desk_signal_facade::model::connection::SharedConnectionMap;
use desk_utils::{error::DeskErrorCode, rest::RestResponse};
use futures_util::StreamExt as _;
use serde::Deserialize;
use std::time::Duration;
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
    #[serde(default)]
    pub utterance_start_ms: Option<i64>,
    #[serde(default)]
    pub utterance_end_ms: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct TtsWsQuery {
    #[serde(default)]
    pub ticket: Option<String>,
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
    request_body = InitCollaborationSessionRequest,
    responses((status = 200, body = RestResponse<InitCollaborationSessionResponse>)),
)]
#[post("/desktop-assistance/session/init")]
pub async fn init_collaboration_session(
    session: Session,
    connections: web::Data<SharedConnectionMap>,
    body: web::Json<InitCollaborationSessionRequest>,
) -> Result<HttpResponse, DeskSignalError> {
    let owner = require_owner(&session)?;
    let resp = global_desktop_assistance()
        .init_collaboration_session(
            crate::db::get_db(),
            connections.get_ref(),
            &owner,
            body.into_inner(),
        )
        .await
        .map_err(map_err)?;
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(resp)))
}

#[utoipa::path(
    tag = TAG,
    request_body = UpdateCollaborationScopeRequest,
    responses((status = 200, body = RestResponse<UpdateCollaborationScopeResponse>)),
)]
#[post("/desktop-assistance/session/scope")]
pub async fn update_collaboration_scope(
    session: Session,
    body: web::Json<UpdateCollaborationScopeRequest>,
) -> Result<HttpResponse, DeskSignalError> {
    let owner = require_owner(&session)?;
    let resp = global_desktop_assistance()
        .update_collaboration_scope(crate::db::get_db(), &owner, body.into_inner())
        .await
        .map_err(map_err)?;
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(resp)))
}

#[utoipa::path(
    tag = TAG,
    request_body = IssueDesktopAssistanceTtsTicketRequest,
    responses((status = 200, body = RestResponse<IssueDesktopAssistanceTtsTicketResponse>)),
)]
#[post("/desktop-assistance/tts/ticket")]
pub async fn issue_desktop_assistance_tts_ticket(
    req: HttpRequest,
    session: Session,
    body: web::Json<IssueDesktopAssistanceTtsTicketRequest>,
) -> Result<HttpResponse, DeskSignalError> {
    if !same_origin(&req) {
        return Err(DeskSignalError::new_custom_error(
            DeskErrorCode::PERMISSION_ERROR,
            "Origin does not match this server",
        ));
    }
    let owner = require_owner(&session)?;
    let resp = global_desktop_assistance()
        .issue_tts_ticket(&owner, &body)
        .map_err(map_err)?;
    Ok(HttpResponse::Ok()
        .insert_header(("Cache-Control", "no-store"))
        .json(RestResponse::succeed_with_data(resp)))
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

#[derive(Debug, ToSchema)]
#[allow(dead_code)]
pub struct SubmitDesktopAssistanceFrameMultipartSchema {
    /// JSON-serialized `SubmitDesktopAssistanceFrameRequest`.
    pub meta: String,
    /// Raw JPEG bytes (`image/jpeg`, <= 400_000 bytes).
    #[schema(format = Binary)]
    pub image: Vec<u8>,
}

#[utoipa::path(
    tag = TAG,
    request_body(content = SubmitDesktopAssistanceFrameMultipartSchema, content_type = "multipart/form-data"),
    responses((status = 200, body = RestResponse<SubmitDesktopAssistanceFrameResponse>)),
)]
#[post("/desktop-assistance/frame")]
pub async fn submit_desktop_assistance_frame(
    req: HttpRequest,
    session: Session,
    connections: web::Data<SharedConnectionMap>,
    body: web::Bytes,
) -> Result<HttpResponse, DeskSignalError> {
    let owner = require_owner(&session)?;
    if body.len() > MAX_FRAME_MULTIPART_BYTES {
        return Err(DeskSignalError::new_custom_error(
            DeskErrorCode::INVALID_PARAMS,
            "multipart_body_too_large",
        ));
    }
    let content_type = req
        .headers()
        .get(actix_web::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let (meta, image_bytes) = parse_frame_multipart(content_type, &body)
        .map_err(|e| DeskSignalError::new_custom_error(DeskErrorCode::INVALID_PARAMS, e))?;
    let validated = validate_jpeg_bytes(&image_bytes)
        .map_err(|e| DeskSignalError::new_custom_error(DeskErrorCode::INVALID_PARAMS, e))?;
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
            meta,
            validated,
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
    let cancel = if let Some(obs_id) = body.observation_id.as_deref() {
        global_desktop_assistance()
            .begin_asr_for_obs(&owner, obs_id)
            .map_err(map_err)?
    } else {
        CancellationToken::new()
    };
    let filename = body.filename.as_deref().unwrap_or("utterance.wav");
    let asr = crate::speech_dial::transcribe_wav(&speech_cfg, &wav_bytes, filename, &cancel)
        .await
        .map_err(|e| {
            DeskSignalError::new_custom_error(
                DeskErrorCode::SPEECH_GATEWAY_UNAVAILABLE,
                &e.to_string(),
            )
        })?;
    let clamped_ms = clamp_asr_duration_ms(
        asr.duration_ms,
        estimate_wav_duration_ms(&wav_bytes),
        30_000,
    );
    let resp = match (body.utterance_start_ms, body.utterance_end_ms) {
        (Some(start_ms), Some(end_ms)) => global_desktop_assistance().store_utterance_with_window(
            &owner,
            body.observation_id.clone(),
            asr.text,
            clamped_ms,
            start_ms,
            end_ms,
        ),
        _ => global_desktop_assistance().store_utterance(
            &owner,
            body.observation_id.clone(),
            asr.text,
            clamped_ms,
        ),
    };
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

enum TtsWsFrame {
    Text(String),
    Binary(Vec<u8>),
    Pong(actix_web::web::Bytes),
    Ping,
    Close,
}

struct ActivePlayback {
    obs_id: String,
    playback_id: String,
    play_generation: u64,
    cancel: CancellationToken,
}

fn spawn_tts_writer(
    mut ws_session: actix_ws::Session,
) -> (mpsc::Sender<TtsWsFrame>, tokio::task::JoinHandle<()>) {
    let (tx, mut rx) = mpsc::channel::<TtsWsFrame>(32);
    let handle = actix_web::rt::spawn(async move {
        while let Some(frame) = rx.recv().await {
            let res = match frame {
                TtsWsFrame::Text(t) => ws_session.text(t).await,
                TtsWsFrame::Binary(b) => ws_session.binary(b).await,
                TtsWsFrame::Pong(p) => ws_session.pong(&p).await,
                TtsWsFrame::Ping => ws_session.ping(b"").await,
                TtsWsFrame::Close => {
                    let _ = ws_session.close(None).await;
                    break;
                }
            };
            if res.is_err() {
                break;
            }
        }
    });
    (tx, handle)
}

#[utoipa::path(
    tag = TAG,
    summary = "Open authenticated WebSocket for desktop assistance TTS PCM playback",
    params(("ticket" = Option<String>, Query, description = "Optional single-use WS ticket")),
    responses((status = 101, description = "WebSocket 24 kHz mono PCM stream")),
)]
#[get("/api/desktop-assistance/tts/ws")]
pub async fn desktop_assistance_tts_ws(
    req: HttpRequest,
    payload: web::Payload,
    session: Session,
    query: Option<web::Query<TtsWsQuery>>,
) -> Result<HttpResponse, actix_web::Error> {
    if !same_origin(&req) {
        return Ok(HttpResponse::Forbidden().body("WebSocket Origin does not match this server"));
    }
    let ticket_auth = if let Some(ticket) = query
        .as_ref()
        .and_then(|q| q.ticket.as_deref())
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        match global_desktop_assistance().consume_tts_ticket(ticket) {
            Ok(stored) => Some(stored),
            Err(_) => {
                return Ok(HttpResponse::Unauthorized().body("invalid or revoked tts ticket"));
            }
        }
    } else {
        None
    };
    let owner = if let Some(ref ticket) = ticket_auth {
        ticket.owner_user_id.clone()
    } else {
        let Ok(owner) = require_owner(&session) else {
            return Ok(HttpResponse::Unauthorized().finish());
        };
        owner
    };
    let (response, ws_session, stream) = actix_ws::handle(&req, payload)?;
    let mut stream = stream.max_frame_size(16 * 1024);

    actix_web::rt::spawn(async move {
        let (ws_tx, writer_handle) = spawn_tts_writer(ws_session);
        let mut active_playback: Option<ActivePlayback> = None;
        let mut ping_interval = tokio::time::interval(Duration::from_secs(20));
        ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_pong = tokio::time::Instant::now();

        loop {
            let cancel_fut = async {
                if let Some(active) = active_playback.as_ref() {
                    active.cancel.cancelled().await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                _ = ping_interval.tick() => {
                    if last_pong.elapsed() > Duration::from_secs(60) {
                        break;
                    }
                    if ws_tx.send(TtsWsFrame::Ping).await.is_err() {
                        break;
                    }
                }
                _ = cancel_fut => {
                    if let Some(active) = active_playback.take() {
                        let revoked = serde_json::to_string(&TtsServerMessage::Revoked {
                            playback_id: active.playback_id.clone(),
                            play_generation: active.play_generation,
                            reason: "observation_revoked".into(),
                        })
                        .unwrap_or_default();
                        let _ = ws_tx.send(TtsWsFrame::Text(revoked)).await;
                        global_desktop_assistance().clear_tts_playback(
                            &owner,
                            &active.obs_id,
                            &active.playback_id,
                            active.play_generation,
                        );
                    }
                }
                maybe_msg = stream.next() => {
                    let Some(Ok(msg)) = maybe_msg else {
                        break;
                    };
                    match msg {
                        actix_ws::Message::Close(_) => break,
                        actix_ws::Message::Ping(bytes) => {
                            let _ = ws_tx.send(TtsWsFrame::Pong(bytes)).await;
                            continue;
                        }
                        actix_ws::Message::Pong(_) => {
                            last_pong = tokio::time::Instant::now();
                            continue;
                        }
                        actix_ws::Message::Text(text) => {
                            let Ok(parsed) = serde_json::from_str::<TtsClientMessage>(&text) else {
                                continue;
                            };
                            match parsed {
                                TtsClientMessage::Cancel {
                                    playback_id,
                                    play_generation,
                                } => {
                                    if let Some(active) = active_playback.as_ref()
                                        && active.playback_id == playback_id
                                        && active.play_generation == play_generation
                                    {
                                        let active = active_playback.take().unwrap();
                                        active.cancel.cancel();
                                        global_desktop_assistance().clear_tts_playback(
                                            &owner,
                                            &active.obs_id,
                                            &active.playback_id,
                                            active.play_generation,
                                        );
                                    }
                                }
                                TtsClientMessage::Drained {
                                    playback_id,
                                    play_generation,
                                } => {
                                    if let Some(active) = active_playback.as_ref()
                                        && active.playback_id == playback_id
                                        && active.play_generation == play_generation
                                    {
                                        let active = active_playback.take().unwrap();
                                        global_desktop_assistance().clear_tts_playback(
                                            &owner,
                                            &active.obs_id,
                                            &active.playback_id,
                                            active.play_generation,
                                        );
                                    }
                                }
                                TtsClientMessage::Start {
                                    observation_id,
                                    answer_id,
                                    playback_id,
                                    sentence_seq,
                                    play_generation,
                                    turn_id,
                                    message_id,
                                } => {
                                    if let Some(ref ticket) = ticket_auth
                                        && (ticket.observation_id != observation_id
                                            || ticket.play_generation != play_generation
                                            || (turn_id.as_deref() != Some(ticket.turn_id.as_str()))
                                            || (message_id.as_deref()
                                                != Some(ticket.message_id.as_str())))
                                    {
                                        let err_json = serde_json::to_string(&TtsServerMessage::Error {
                                            playback_id,
                                            play_generation,
                                            code: DeskErrorCode::PERMISSION_ERROR.code(),
                                            message: "tts ticket binding mismatch".into(),
                                        })
                                        .unwrap_or_default();
                                        let _ = ws_tx.send(TtsWsFrame::Text(err_json)).await;
                                        continue;
                                    }
                                    if let Some(prev) = active_playback.take() {
                                        prev.cancel.cancel();
                                        global_desktop_assistance().clear_tts_playback(
                                            &owner,
                                            &prev.obs_id,
                                            &prev.playback_id,
                                            prev.play_generation,
                                        );
                                    }
                                    let (answer_text, cancel) = match global_desktop_assistance()
                                        .lookup_tts_text(
                                            &owner,
                                            &observation_id,
                                            &answer_id,
                                            &playback_id,
                                            play_generation,
                                        ) {
                                        Ok(v) => v,
                                        Err(DesktopAssistanceError::Coded(code, message)) => {
                                            let err_json = serde_json::to_string(&TtsServerMessage::Error {
                                                playback_id,
                                                play_generation,
                                                code: code.code(),
                                                message,
                                            })
                                            .unwrap_or_default();
                                            let _ = ws_tx.send(TtsWsFrame::Text(err_json)).await;
                                            continue;
                                        }
                                    };
                                    active_playback = Some(ActivePlayback {
                                        obs_id: observation_id,
                                        playback_id: playback_id.clone(),
                                        play_generation,
                                        cancel: cancel.clone(),
                                    });
                                    let speech_cfg = crate::db::get_db()
                                        .config_read()
                                        .await
                                        .speech_gateway
                                        .clone();
                                    let ready = serde_json::to_string(&TtsServerMessage::Ready {
                                        playback_id: playback_id.clone(),
                                        play_generation,
                                        sample_rate_hz: 24_000,
                                    })
                                    .unwrap_or_default();
                                    let _ = ws_tx.send(TtsWsFrame::Text(ready)).await;

                                    let tx_task = ws_tx.clone();
                                    let pb_id_task = playback_id.clone();
                                    actix_web::rt::spawn(async move {
                                        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(16);
                                        let fwd_tx = tx_task.clone();
                                        let fwd = actix_web::rt::spawn(async move {
                                            while let Some(chunk) = rx.recv().await {
                                                let framed = encode_tts_pcm_frame(play_generation, &chunk);
                                                if fwd_tx.send(TtsWsFrame::Binary(framed)).await.is_err() {
                                                    break;
                                                }
                                            }
                                        });
                                        let speakable_text =
                                            crate::desktop_assistance::OssDesktopAssistanceService::split_speakable_sentences(
                                                &answer_text,
                                            )
                                            .into_iter()
                                            .map(|s| s.text)
                                            .collect::<Vec<_>>()
                                            .join(" ");
                                        let text_to_speak = if speakable_text.is_empty() {
                                            answer_text.as_str()
                                        } else {
                                            speakable_text.as_str()
                                        };
                                        let billed_chars = text_to_speak.chars().count() as u64;
                                        let dial_res = crate::speech_dial::stream_tts_pcm(
                                            &speech_cfg,
                                            text_to_speak,
                                            None,
                                            &cancel,
                                            tx,
                                        )
                                        .await;
                                        let _ = fwd.await;
                                        // Keep playback ownership alive after `Finish` until client
                                        // `Drained`, `Cancel`, WS close, or revocation.
                                        match dial_res {
                                            Ok(_) => {
                                                let done = serde_json::to_string(&TtsServerMessage::Finish {
                                                    playback_id: pb_id_task,
                                                    sentence_seq,
                                                    play_generation,
                                                    billed_chars,
                                                })
                                                .unwrap_or_default();
                                                let _ = tx_task.send(TtsWsFrame::Text(done)).await;
                                            }
                                            Err(crate::speech_dial::SpeechDialError::Cancelled) => {}
                                            Err(err) => {
                                                let err_json = serde_json::to_string(&TtsServerMessage::Error {
                                                    playback_id: pb_id_task,
                                                    play_generation,
                                                    code: DeskErrorCode::SPEECH_GATEWAY_UNAVAILABLE.code(),
                                                    message: err.to_string(),
                                                })
                                                .unwrap_or_default();
                                                let _ = tx_task.send(TtsWsFrame::Text(err_json)).await;
                                            }
                                        }
                                    });
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        if let Some(active) = active_playback.take() {
            active.cancel.cancel();
            global_desktop_assistance().clear_tts_playback(
                &owner,
                &active.obs_id,
                &active.playback_id,
                active.play_generation,
            );
        }
        let _ = ws_tx.send(TtsWsFrame::Close).await;
        drop(ws_tx);
        let _ = writer_handle.await;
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

    #[actix_web::test]
    async fn tts_ticket_endpoint_rejects_missing_or_mismatched_origin() {
        let app = actix_web::test::init_service(
            actix_web::App::new()
                .wrap(
                    actix_session::SessionMiddleware::builder(
                        actix_session::storage::CookieSessionStore::default(),
                        actix_web::cookie::Key::generate(),
                    )
                    .build(),
                )
                .service(super::issue_desktop_assistance_tts_ticket),
        )
        .await;

        let body = serde_json::json!({
            "observation_id": "obs-1",
            "root_conversation_id": "root-1",
            "turn_id": "turn-1",
            "message_id": "msg-1",
            "play_generation": 1
        });
        let req_missing = TestRequest::post()
            .uri("/desktop-assistance/tts/ticket")
            .insert_header(("Host", "localhost:5174"))
            .set_json(&body)
            .to_request();
        let resp_missing = actix_web::test::call_service(&app, req_missing).await;
        assert_eq!(resp_missing.status(), actix_web::http::StatusCode::OK);
        let parsed_missing: desk_utils::rest::RestResponse<serde_json::Value> =
            actix_web::test::read_body_json(resp_missing).await;
        assert!(!parsed_missing.success);

        let req_evil = TestRequest::post()
            .uri("/desktop-assistance/tts/ticket")
            .insert_header(("Host", "localhost:5174"))
            .insert_header(("Origin", "http://evil.example"))
            .set_json(&body)
            .to_request();
        let resp_evil = actix_web::test::call_service(&app, req_evil).await;
        assert_eq!(resp_evil.status(), actix_web::http::StatusCode::OK);
        let parsed_evil: desk_utils::rest::RestResponse<serde_json::Value> =
            actix_web::test::read_body_json(resp_evil).await;
        assert!(!parsed_evil.success);
    }
}
