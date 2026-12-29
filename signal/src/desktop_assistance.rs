//! Single-instance in-memory desktop assistance service for OSS signal.
//!
//! Deliberately decoupled from `agent_run_event_store` and independent assistant
//! workspace history. Has no Redis or cross-node routing; process restart clears
//! active observations. Shares exact wire contracts (`desk_agent_protocol::desktop_assistance`)
//! and pure scheduling/validation logic (`desk_diagnose_core::desktop_assistance`) with Manager.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use desk_agent_protocol::desktop_assistance::{
    CancelDesktopAssistanceTtsRequest, CancelDesktopAssistanceTtsResponse,
    DEFAULT_LEASE_RENEW_SECS, DEFAULT_LEASE_TTL_SECS, DEFAULT_MAX_DURATION_SECS,
    DEFAULT_MAX_IMAGES, DEFAULT_MIN_IMAGE_INTERVAL_SECS, DesktopAssistanceCapabilities,
    DesktopAssistanceMode, DesktopAssistanceSessionView, DesktopAssistanceStatus,
    DesktopAssistanceTrigger, DesktopAssistanceUtteranceResponse, RenewDesktopAssistanceRequest,
    StartDesktopAssistanceRequest, StopDesktopAssistanceRequest, StopDesktopAssistanceResponse,
    SubmitDesktopAssistanceFrameRequest, SubmitDesktopAssistanceFrameResponse,
};
use desk_agent_protocol::desktop_observation::{
    DesktopObservationDenyReason, DesktopObservationStateChangedPayload,
    DesktopObservationVerifiedPayload, DesktopObservationVerifyPayload,
};
use desk_diagnose_core::chat::{ChatMessage, ChatRole};
use desk_diagnose_core::desktop_assistance::{
    FrameAdmissionCheck, LastApprovedTurn, build_round_user_text, build_system_prompt,
    can_submit_frame, is_suspected_echo, next_status_after_frame,
    parse_structured_desktop_assist_output, validate_jpeg_frame, validate_prompt,
};
use desk_diagnose_core::prompt::ResponseFormatSpec;
use desk_diagnose_core::seam::{ModelRequest, ModelSeam as _, NullTurnSink};
use desk_signal_facade::model::auth_context::AuthKind;
use desk_signal_facade::model::connection::{ConnectionState, SharedConnectionMap};
use desk_signal_facade::model::signal::{ForwardSignalingSender, SignalingModel, SignalingType};
use desk_signal_facade::service::DesktopObservationObserver;
use desk_utils::error::DeskErrorCode;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::model_dial::SignalModelSeam;
use crate::model_provider::ModelProviderConfig;
use crate::speech_gateway::SpeechGatewayConfig;

const VERIFY_TIMEOUT: Duration = Duration::from_secs(5);
const UTTERANCE_TTL_MS: i64 = 60_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopAssistanceError {
    Coded(DeskErrorCode, String),
}

impl DesktopAssistanceError {
    pub fn new(code: DeskErrorCode, msg: impl Into<String>) -> Self {
        Self::Coded(code, msg.into())
    }
}

fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

type VerifyWaiter = (String, oneshot::Sender<DesktopObservationVerifiedPayload>);

#[derive(Default, Clone)]
pub struct PendingObservationVerifyStore {
    waiters: Arc<Mutex<HashMap<String, VerifyWaiter>>>,
}

impl PendingObservationVerifyStore {
    pub fn register(
        &self,
        request_id: String,
        device_connection_id: String,
    ) -> oneshot::Receiver<DesktopObservationVerifiedPayload> {
        let (tx, rx) = oneshot::channel();
        self.waiters
            .lock()
            .unwrap()
            .insert(request_id, (device_connection_id, tx));
        rx
    }

    pub fn remove(&self, request_id: &str) {
        self.waiters.lock().unwrap().remove(request_id);
    }

    pub fn complete(
        &self,
        request_id: &str,
        source_connection_id: &str,
        payload: DesktopObservationVerifiedPayload,
    ) -> bool {
        let mut map = self.waiters.lock().unwrap();
        let Some((expected, _)) = map.get(request_id) else {
            return false;
        };
        if expected != source_connection_id {
            return false;
        }
        if let Some((_, tx)) = map.remove(request_id) {
            let _ = tx.send(payload);
            return true;
        }
        false
    }
}

#[derive(Clone)]
struct StoredUtterance {
    owner_user_id: String,
    observation_id: Option<String>,
    text: String,
    allow_auto_submit: bool,
    expires_at_unix_ms: i64,
}

struct ActiveObservation {
    observation_id: String,
    owner_user_id: String,
    device_id: String,
    controller_connection_id: String,
    connection_epoch: String,
    mode: DesktopAssistanceMode,
    prompt: String,
    input_version: u64,
    frame_seq: u64,
    remaining_images: u32,
    expires_at_unix_ms: i64,
    lease_expires_at_unix_ms: i64,
    last_frame_at_unix_ms: Option<i64>,
    status: DesktopAssistanceStatus,
    video_source_key: Option<String>,
    in_flight: bool,
    last_approved: Option<LastApprovedTurn>,
    approved_answers: HashMap<String, String>,
    last_answer_id: Option<String>,
    last_answer_text: Option<String>,
    play_generation: u64,
    active_vision_cancel: Option<CancellationToken>,
    active_tts_cancel: Option<(u64, CancellationToken)>,
}

impl ActiveObservation {
    fn view(&self) -> DesktopAssistanceSessionView {
        DesktopAssistanceSessionView {
            observation_id: self.observation_id.clone(),
            device_id: self.device_id.clone(),
            mode: self.mode,
            prompt: self.prompt.clone(),
            input_version: self.input_version,
            expires_at_unix_ms: self.expires_at_unix_ms,
            remaining_images: self.remaining_images,
            status: self.status,
            video_source_key: self.video_source_key.clone(),
            last_answer_id: self.last_answer_id.clone(),
            last_answer_text: self.last_answer_text.clone(),
        }
    }

    fn cancel_active_calls(&mut self) {
        if let Some(cancel) = self.active_vision_cancel.take() {
            cancel.cancel();
        }
        if let Some((_, cancel)) = self.active_tts_cancel.take() {
            cancel.cancel();
        }
    }
}

#[derive(Default)]
struct State {
    observations: HashMap<String, ActiveObservation>,
    utterances: HashMap<String, StoredUtterance>,
}

#[derive(Clone, Default)]
pub struct OssDesktopAssistanceService {
    state: Arc<Mutex<State>>,
    pending_verify: PendingObservationVerifyStore,
}

pub fn global_desktop_assistance() -> OssDesktopAssistanceService {
    static INSTANCE: OnceLock<OssDesktopAssistanceService> = OnceLock::new();
    INSTANCE
        .get_or_init(OssDesktopAssistanceService::default)
        .clone()
}

impl OssDesktopAssistanceService {
    pub fn pending_verify(&self) -> PendingObservationVerifyStore {
        self.pending_verify.clone()
    }

    pub fn capabilities(
        &self,
        model_cfg: &ModelProviderConfig,
        speech_cfg: &SpeechGatewayConfig,
    ) -> DesktopAssistanceCapabilities {
        let vision_reason = if model_cfg
            .base_url
            .as_deref()
            .is_none_or(|v| v.trim().is_empty())
            || model_cfg
                .api_key
                .as_deref()
                .is_none_or(|v| v.trim().is_empty())
            || model_cfg
                .model
                .as_deref()
                .is_none_or(|v| v.trim().is_empty())
        {
            Some("vision_model_not_configured".to_string())
        } else if !model_cfg.supports_image_input {
            Some("vision_model_image_unsupported".to_string())
        } else {
            None
        };
        let speech_pub = speech_cfg.public_view();
        let annotations_supported = vision_reason.is_none();
        DesktopAssistanceCapabilities {
            available: vision_reason.is_none(),
            vision_available: vision_reason.is_none(),
            asr_available: vision_reason.is_none() && speech_pub.asr_available,
            tts_available: vision_reason.is_none() && speech_pub.tts_available,
            unavailable_reason: vision_reason,
            asr_unavailable_reason: (!speech_pub.asr_available)
                .then(|| speech_pub.unavailable_reason.clone())
                .flatten(),
            tts_unavailable_reason: (!speech_pub.tts_available)
                .then_some(speech_pub.unavailable_reason)
                .flatten(),
            max_duration_secs: DEFAULT_MAX_DURATION_SECS,
            max_images: DEFAULT_MAX_IMAGES,
            min_image_interval_secs: DEFAULT_MIN_IMAGE_INTERVAL_SECS,
            lease_renew_secs: DEFAULT_LEASE_RENEW_SECS,
            lease_ttl_secs: DEFAULT_LEASE_TTL_SECS,
            annotations_supported,
        }
    }

    pub async fn verify_device(
        &self,
        connections: &SharedConnectionMap,
        device_id: &str,
        controller_connection_id: &str,
        connection_epoch: &str,
    ) -> Result<DesktopObservationVerifiedPayload, DesktopAssistanceError> {
        let target = connections
            .read()
            .await
            .current_oss_server(device_id)
            .cloned()
            .ok_or_else(|| {
                DesktopAssistanceError::new(
                    DeskErrorCode::REMOTE_DESK_OFFLINE,
                    "target device is offline",
                )
            })?;
        let device_conn_id = target.model.connection_id.clone();
        let request_id = uuid::Uuid::new_v4().to_string();
        let rx = self
            .pending_verify
            .register(request_id.clone(), device_conn_id);
        let payload = DesktopObservationVerifyPayload {
            controller_connection_id: controller_connection_id.to_string(),
            connection_epoch: connection_epoch.to_string(),
        };
        let frame = SignalingModel::new(
            &request_id,
            SignalingType::VerifyDesktopObservation,
            None,
            None,
            Some(serde_json::to_value(payload).map_err(|e| {
                DesktopAssistanceError::new(DeskErrorCode::SYSTEM_ERROR, e.to_string())
            })?),
            None,
        );
        if let Err(err) = target.send_response(None, &frame).await {
            self.pending_verify.remove(&request_id);
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::REMOTE_DESK_OFFLINE,
                format!("failed to verify device observation: {err}"),
            ));
        }
        match tokio::time::timeout(VERIFY_TIMEOUT, rx).await {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(_)) | Err(_) => {
                self.pending_verify.remove(&request_id);
                Err(DesktopAssistanceError::new(
                    DeskErrorCode::TIMEOUT,
                    "device observation verification timed out",
                ))
            }
        }
    }

    pub fn revoke_from_device(
        &self,
        device_id: &str,
        payload: &DesktopObservationStateChangedPayload,
    ) {
        let mut state = self.state.lock().unwrap();
        for obs in state.observations.values_mut() {
            if obs.device_id != device_id || obs.status != DesktopAssistanceStatus::Active {
                continue;
            }
            if let Some(ctrl) = payload.controller_connection_id.as_deref()
                && obs.controller_connection_id != ctrl
            {
                continue;
            }
            if let Some(epoch) = payload.connection_epoch.as_deref()
                && obs.connection_epoch != epoch
            {
                continue;
            }
            obs.status = DesktopAssistanceStatus::Revoked;
            obs.cancel_active_calls();
        }
    }

    pub async fn start(
        &self,
        owner_user_id: &str,
        connections: &SharedConnectionMap,
        model_cfg: &ModelProviderConfig,
        req: StartDesktopAssistanceRequest,
    ) -> Result<DesktopAssistanceSessionView, DesktopAssistanceError> {
        if !model_cfg.supports_image_input {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::DESKTOP_ASSISTANCE_UNAVAILABLE,
                "vision model does not support image input",
            ));
        }
        let controller_ok = connections
            .read()
            .await
            .get(&req.controller_connection_id)
            .is_some_and(|conn| conn.auth_context.auth_kind == AuthKind::CookieAuth);
        if !controller_ok {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::PERMISSION_ERROR,
                "active owner browser connection required",
            ));
        }
        let prompt = self.resolve_prompt(
            owner_user_id,
            None,
            Some(&req.prompt),
            req.utterance_id.as_deref(),
        )?;
        let verified = self
            .verify_device(
                connections,
                &req.device_id,
                &req.controller_connection_id,
                &req.connection_epoch,
            )
            .await?;
        if !verified.allowed {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::DESKTOP_ASSISTANCE_UNAVAILABLE,
                format_deny_reason(verified.reason),
            ));
        }

        let now = now_unix_ms();
        let obs_id = uuid::Uuid::new_v4().to_string();
        let obs = ActiveObservation {
            observation_id: obs_id.clone(),
            owner_user_id: owner_user_id.to_string(),
            device_id: req.device_id,
            controller_connection_id: req.controller_connection_id,
            connection_epoch: req.connection_epoch,
            mode: req.mode,
            prompt,
            input_version: req.input_version.max(1),
            frame_seq: 0,
            remaining_images: DEFAULT_MAX_IMAGES,
            expires_at_unix_ms: now + i64::from(DEFAULT_MAX_DURATION_SECS) * 1000,
            lease_expires_at_unix_ms: now + i64::from(DEFAULT_LEASE_TTL_SECS) * 1000,
            last_frame_at_unix_ms: None,
            status: DesktopAssistanceStatus::Active,
            video_source_key: verified.video_source_key,
            in_flight: false,
            last_approved: None,
            approved_answers: HashMap::new(),
            last_answer_id: None,
            last_answer_text: None,
            play_generation: 0,
            active_vision_cancel: None,
            active_tts_cancel: None,
        };
        let view = obs.view();
        self.state.lock().unwrap().observations.insert(obs_id, obs);
        Ok(view)
    }

    pub fn renew(
        &self,
        owner_user_id: &str,
        req: &RenewDesktopAssistanceRequest,
    ) -> Result<DesktopAssistanceSessionView, DesktopAssistanceError> {
        let now = now_unix_ms();
        let mut state = self.state.lock().unwrap();
        let obs = state
            .observations
            .get_mut(&req.observation_id)
            .ok_or_else(|| {
                DesktopAssistanceError::new(
                    DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                    "observation not found",
                )
            })?;
        if obs.owner_user_id != owner_user_id
            || obs.controller_connection_id != req.controller_connection_id
            || obs.connection_epoch != req.connection_epoch
        {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::PERMISSION_ERROR,
                "observation ownership mismatch",
            ));
        }
        if obs.status != DesktopAssistanceStatus::Active
            || now >= obs.expires_at_unix_ms
            || now >= obs.lease_expires_at_unix_ms
        {
            if obs.status == DesktopAssistanceStatus::Active {
                obs.status = DesktopAssistanceStatus::Expired;
                obs.cancel_active_calls();
            }
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                "observation is no longer active",
            ));
        }
        obs.lease_expires_at_unix_ms =
            (now + i64::from(DEFAULT_LEASE_TTL_SECS) * 1000).min(obs.expires_at_unix_ms);
        Ok(obs.view())
    }

    pub fn stop(
        &self,
        owner_user_id: &str,
        req: &StopDesktopAssistanceRequest,
    ) -> Result<StopDesktopAssistanceResponse, DesktopAssistanceError> {
        let mut state = self.state.lock().unwrap();
        let obs = state
            .observations
            .get_mut(&req.observation_id)
            .ok_or_else(|| {
                DesktopAssistanceError::new(
                    DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                    "observation not found",
                )
            })?;
        if obs.owner_user_id != owner_user_id {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::PERMISSION_ERROR,
                "observation ownership mismatch",
            ));
        }
        if matches!(
            obs.status,
            DesktopAssistanceStatus::Active | DesktopAssistanceStatus::Completed
        ) {
            obs.status = DesktopAssistanceStatus::Stopped;
            obs.cancel_active_calls();
        }
        Ok(StopDesktopAssistanceResponse {
            observation_id: obs.observation_id.clone(),
            status: obs.status,
        })
    }

    pub async fn submit_frame(
        &self,
        owner_user_id: &str,
        connections: &SharedConnectionMap,
        model_cfg: &ModelProviderConfig,
        speech_cfg: &SpeechGatewayConfig,
        req: SubmitDesktopAssistanceFrameRequest,
    ) -> Result<SubmitDesktopAssistanceFrameResponse, DesktopAssistanceError> {
        let validated = validate_jpeg_frame(&req.image_base64_jpeg, req.width, req.height)
            .map_err(|e| DesktopAssistanceError::new(DeskErrorCode::INVALID_PARAMS, e))?;

        let (
            device_id,
            controller_id,
            epoch,
            expected_input_version,
            effective_prompt,
            prev_turn,
            cancel,
        ) = {
            let now = now_unix_ms();
            let mut state = self.state.lock().unwrap();
            let resolved_utterance = req
                .utterance_id
                .as_deref()
                .map(|id| {
                    take_utterance(
                        &mut state,
                        owner_user_id,
                        Some(&req.observation_id),
                        id,
                        now,
                    )
                })
                .transpose()?;
            let obs = state
                .observations
                .get_mut(&req.observation_id)
                .ok_or_else(|| {
                    DesktopAssistanceError::new(
                        DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                        "observation not found",
                    )
                })?;
            if obs.owner_user_id != owner_user_id
                || obs.controller_connection_id != req.controller_connection_id
                || obs.connection_epoch != req.connection_epoch
            {
                return Err(DesktopAssistanceError::new(
                    DeskErrorCode::PERMISSION_ERROR,
                    "observation ownership mismatch",
                ));
            }
            if now >= obs.lease_expires_at_unix_ms && obs.status == DesktopAssistanceStatus::Active
            {
                obs.status = DesktopAssistanceStatus::Expired;
                obs.cancel_active_calls();
            }
            if let Err(reason) = can_submit_frame(FrameAdmissionCheck {
                status: obs.status,
                now_unix_ms: now,
                expires_at_unix_ms: obs.expires_at_unix_ms,
                lease_expires_at_unix_ms: obs.lease_expires_at_unix_ms,
                remaining_images: obs.remaining_images,
                last_frame_at_unix_ms: obs.last_frame_at_unix_ms,
                min_interval_secs: DEFAULT_MIN_IMAGE_INTERVAL_SECS,
                in_flight: obs.in_flight,
                frame_seq: req.frame_seq,
                last_frame_seq: obs.frame_seq,
                input_version: req.input_version,
                current_input_version: obs.input_version,
            }) {
                let code = match reason {
                    "session_not_active" | "session_expired" => {
                        DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED
                    }
                    "image_quota_exhausted"
                    | "image_interval_not_elapsed"
                    | "request_in_flight" => DeskErrorCode::DESKTOP_ASSISTANCE_RATE_LIMITED,
                    _ => DeskErrorCode::INVALID_PARAMS,
                };
                return Err(DesktopAssistanceError::new(code, reason));
            }
            let next_prompt = if let Some(u) = resolved_utterance {
                u.text
            } else if let Some(override_text) = req.prompt_override.as_deref() {
                validate_prompt(override_text)
                    .map_err(|e| DesktopAssistanceError::new(DeskErrorCode::INVALID_PARAMS, e))?
            } else {
                obs.prompt.clone()
            };
            obs.prompt = next_prompt.clone();
            obs.input_version = req.input_version.max(obs.input_version);
            obs.frame_seq = req.frame_seq;
            obs.in_flight = true;
            obs.last_frame_at_unix_ms = Some(now);
            let cancel = CancellationToken::new();
            obs.active_vision_cancel = Some(cancel.clone());
            (
                obs.device_id.clone(),
                obs.controller_connection_id.clone(),
                obs.connection_epoch.clone(),
                obs.input_version,
                next_prompt,
                obs.last_approved.clone(),
                cancel,
            )
        };

        let result = async {
            let verified = self
                .verify_device(connections, &device_id, &controller_id, &epoch)
                .await?;
            if !verified.allowed {
                self.revoke_from_device(
                    &device_id,
                    &DesktopObservationStateChangedPayload {
                        controller_connection_id: Some(controller_id.clone()),
                        connection_epoch: Some(epoch.clone()),
                        reason: desk_agent_protocol::desktop_observation::DesktopObservationRevokeReason::PolicyRevoked,
                        ai_agent_revision: verified.ai_agent_revision,
                        computer_use_revision: verified.computer_use_revision,
                    },
                );
                return Err(DesktopAssistanceError::new(
                    DeskErrorCode::DESKTOP_ASSISTANCE_UNAVAILABLE,
                    format_deny_reason(verified.reason),
                ));
            }
            if cancel.is_cancelled() {
                return Err(DesktopAssistanceError::new(
                    DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                    "observation cancelled",
                ));
            }
            let seam = SignalModelSeam::from_config(model_cfg).map_err(|e| {
                DesktopAssistanceError::new(DeskErrorCode::DESKTOP_ASSISTANCE_UNAVAILABLE, e.message)
            })?;
            let user_text = build_round_user_text(
                prev_turn.as_ref(),
                &effective_prompt,
                matches!(req.trigger, DesktopAssistanceTrigger::Change),
            );
            let messages = vec![
                ChatMessage::text(
                    format!("da-sys-{}", req.frame_seq),
                    ChatRole::System,
                    build_system_prompt(req.include_annotations),
                ),
                ChatMessage::text(
                    format!("da-user-{}", req.frame_seq),
                    ChatRole::User,
                    user_text,
                )
                .with_image(validated.data_url),
            ];
            let model_req = ModelRequest::text_only(messages, ResponseFormatSpec::None);
            let mut sink = NullTurnSink;
            let turn = tokio::select! {
                _ = cancel.cancelled() => {
                    return Err(DesktopAssistanceError::new(
                        DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                        "observation cancelled",
                    ));
                }
                res = seam.call(model_req, &mut sink) => res.map_err(|e| {
                    DesktopAssistanceError::new(DeskErrorCode::SYSTEM_ERROR, e.message)
                })?,
            };
            Ok(parse_structured_desktop_assist_output(
                &turn.text,
                req.include_annotations,
            ))
        }
        .await;

        let mut state = self.state.lock().unwrap();
        let Some(obs) = state.observations.get_mut(&req.observation_id) else {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                "observation not found",
            ));
        };
        obs.in_flight = false;
        obs.active_vision_cancel = None;

        let parsed = result?;
        let answer_text = parsed.answer_text;
        let delivery_now = now_unix_ms();
        if obs.status != DesktopAssistanceStatus::Active
            || obs.input_version != expected_input_version
            || delivery_now >= obs.expires_at_unix_ms
            || delivery_now >= obs.lease_expires_at_unix_ms
        {
            if obs.status == DesktopAssistanceStatus::Active
                && (delivery_now >= obs.expires_at_unix_ms
                    || delivery_now >= obs.lease_expires_at_unix_ms)
            {
                obs.status = DesktopAssistanceStatus::Expired;
            }
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                "observation invalidated before delivery",
            ));
        }
        obs.remaining_images = obs.remaining_images.saturating_sub(1);
        obs.status = next_status_after_frame(obs.mode, obs.remaining_images);
        let answer_id = uuid::Uuid::new_v4().to_string();
        obs.play_generation = obs.play_generation.saturating_add(1);
        obs.last_approved = Some(LastApprovedTurn {
            prompt: effective_prompt,
            answer_text: answer_text.clone(),
        });
        obs.approved_answers
            .insert(answer_id.clone(), answer_text.clone());
        obs.last_answer_id = Some(answer_id.clone());
        obs.last_answer_text = Some(answer_text.clone());
        let tts_available = speech_cfg.public_view().tts_available;
        Ok(SubmitDesktopAssistanceFrameResponse {
            observation_id: obs.observation_id.clone(),
            answer_id,
            answer_text,
            input_version: obs.input_version,
            remaining_images: obs.remaining_images,
            completed: obs.status != DesktopAssistanceStatus::Active,
            tts_available,
            play_generation: obs.play_generation,
            frame_seq: req.frame_seq,
            frame_width: validated.width,
            frame_height: validated.height,
            video_source_key: obs.video_source_key.clone(),
            annotations: parsed.annotations,
            handoff_proposal: parsed.handoff_proposal,
        })
    }

    pub fn store_utterance(
        &self,
        owner_user_id: &str,
        observation_id: Option<String>,
        text: String,
        duration_ms: u64,
    ) -> DesktopAssistanceUtteranceResponse {
        let now = now_unix_ms();
        let mut state = self.state.lock().unwrap();
        let active_tts_text = observation_id
            .as_deref()
            .and_then(|id| state.observations.get(id))
            .and_then(|o| o.last_answer_text.clone());
        let empty = text.trim().is_empty();
        let suspected_echo = !empty && is_suspected_echo(&text, active_tts_text.as_deref());
        let allow_auto_submit = !empty && !suspected_echo;
        let utterance_id = uuid::Uuid::new_v4().to_string();
        state.utterances.insert(
            utterance_id.clone(),
            StoredUtterance {
                owner_user_id: owner_user_id.to_string(),
                observation_id,
                text: text.clone(),
                allow_auto_submit,
                expires_at_unix_ms: now + UTTERANCE_TTL_MS,
            },
        );
        DesktopAssistanceUtteranceResponse {
            utterance_id,
            text,
            duration_ms,
            empty,
            suspected_echo,
            allow_auto_submit,
        }
    }

    pub fn lookup_tts_text(
        &self,
        owner_user_id: &str,
        observation_id: &str,
        answer_id: &str,
        play_generation: u64,
    ) -> Result<(String, CancellationToken), DesktopAssistanceError> {
        let mut state = self.state.lock().unwrap();
        let obs = state.observations.get_mut(observation_id).ok_or_else(|| {
            DesktopAssistanceError::new(
                DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                "observation not found",
            )
        })?;
        if obs.owner_user_id != owner_user_id {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::PERMISSION_ERROR,
                "observation ownership mismatch",
            ));
        }
        let now = now_unix_ms();
        if matches!(
            obs.status,
            DesktopAssistanceStatus::Stopped
                | DesktopAssistanceStatus::Revoked
                | DesktopAssistanceStatus::Expired
        ) || now >= obs.expires_at_unix_ms
            || now >= obs.lease_expires_at_unix_ms
        {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                "observation stopped, revoked, or expired",
            ));
        }
        let text = obs
            .approved_answers
            .get(answer_id)
            .cloned()
            .ok_or_else(|| {
                DesktopAssistanceError::new(
                    DeskErrorCode::INVALID_PARAMS,
                    "answer_id not found in observation",
                )
            })?;
        if let Some((_, prev)) = obs.active_tts_cancel.take() {
            prev.cancel();
        }
        let cancel = CancellationToken::new();
        obs.active_tts_cancel = Some((play_generation, cancel.clone()));
        Ok((text, cancel))
    }

    pub fn cancel_tts(
        &self,
        owner_user_id: &str,
        req: &CancelDesktopAssistanceTtsRequest,
    ) -> Result<CancelDesktopAssistanceTtsResponse, DesktopAssistanceError> {
        let mut state = self.state.lock().unwrap();
        let obs = state
            .observations
            .get_mut(&req.observation_id)
            .ok_or_else(|| {
                DesktopAssistanceError::new(
                    DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                    "observation not found",
                )
            })?;
        if obs.owner_user_id != owner_user_id {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::PERMISSION_ERROR,
                "observation ownership mismatch",
            ));
        }
        let cancelled = if obs
            .active_tts_cancel
            .as_ref()
            .is_some_and(|(generation, _)| *generation == req.play_generation)
        {
            if let Some((_, token)) = obs.active_tts_cancel.take() {
                token.cancel();
            }
            true
        } else {
            false
        };
        Ok(CancelDesktopAssistanceTtsResponse { cancelled })
    }

    fn resolve_prompt(
        &self,
        owner_user_id: &str,
        observation_id: Option<&str>,
        prompt: Option<&str>,
        utterance_id: Option<&str>,
    ) -> Result<String, DesktopAssistanceError> {
        if let Some(uid) = utterance_id {
            let mut state = self.state.lock().unwrap();
            let u = take_utterance(
                &mut state,
                owner_user_id,
                observation_id,
                uid,
                now_unix_ms(),
            )?;
            return Ok(u.text);
        }
        validate_prompt(prompt.unwrap_or_default())
            .map_err(|e| DesktopAssistanceError::new(DeskErrorCode::INVALID_PARAMS, e))
    }
}

fn take_utterance(
    state: &mut State,
    owner_user_id: &str,
    observation_id: Option<&str>,
    utterance_id: &str,
    now: i64,
) -> Result<StoredUtterance, DesktopAssistanceError> {
    let Some(u) = state.utterances.remove(utterance_id) else {
        return Err(DesktopAssistanceError::new(
            DeskErrorCode::INVALID_PARAMS,
            "utterance_id missing or already consumed",
        ));
    };
    if u.owner_user_id != owner_user_id
        || now >= u.expires_at_unix_ms
        || !u.allow_auto_submit
        || (observation_id.is_some()
            && u.observation_id.is_some()
            && u.observation_id != observation_id.map(str::to_string))
    {
        return Err(DesktopAssistanceError::new(
            DeskErrorCode::INVALID_PARAMS,
            "utterance_id expired or ineligible",
        ));
    }
    Ok(u)
}

fn format_deny_reason(reason: Option<DesktopObservationDenyReason>) -> String {
    match reason {
        Some(r) => format!("device denied observation: {r:?}"),
        None => "device denied observation".to_string(),
    }
}

/// Signal observer forwarding device `DesktopObservationVerified` and
/// `DesktopObservationStateChanged` frames into [`OssDesktopAssistanceService`].
pub struct SignalDesktopObservationObserver {
    service: OssDesktopAssistanceService,
}

impl SignalDesktopObservationObserver {
    pub fn new(service: OssDesktopAssistanceService) -> Self {
        Self { service }
    }
}

impl DesktopObservationObserver for SignalDesktopObservationObserver {
    fn on_desktop_observation_verified<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let Ok(payload) = model.get_data::<DesktopObservationVerifiedPayload>() else {
                return;
            };
            let _ = self.service.pending_verify.complete(
                &model.request_id,
                &source.model.connection_id,
                payload,
            );
        })
    }

    fn on_desktop_observation_state_changed<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let Ok(payload) = model.get_data::<DesktopObservationStateChangedPayload>() else {
                return;
            };
            let Some(device_id) = source.client_id.as_deref() else {
                return;
            };
            self.service.revoke_from_device(device_id, &payload);
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::desktop_observation::DesktopObservationRevokeReason;

    #[test]
    fn capabilities_reflect_image_support_and_speech_config() {
        let svc = OssDesktopAssistanceService::default();
        let mut model = ModelProviderConfig {
            base_url: Some("https://llm.example.com".into()),
            api_key: Some("k".into()),
            model: Some("m".into()),
            supports_image_input: false,
            ..ModelProviderConfig::default()
        };
        let speech = SpeechGatewayConfig::default();

        let caps = svc.capabilities(&model, &speech);
        assert!(!caps.available);
        assert!(!caps.annotations_supported);
        assert_eq!(
            caps.unavailable_reason.as_deref(),
            Some("vision_model_image_unsupported")
        );

        model.supports_image_input = true;
        let caps = svc.capabilities(&model, &speech);
        assert!(caps.available);
        assert!(caps.annotations_supported);
        assert!(!caps.asr_available);
        assert!(!caps.tts_available);
    }

    #[test]
    fn revoke_marks_observation_revoked_and_prevents_renew() {
        let svc = OssDesktopAssistanceService::default();
        let now = now_unix_ms();
        let cancel = CancellationToken::new();
        svc.state.lock().unwrap().observations.insert(
            "obs-1".into(),
            ActiveObservation {
                observation_id: "obs-1".into(),
                owner_user_id: "u-1".into(),
                device_id: "dev-1".into(),
                controller_connection_id: "ctrl-1".into(),
                connection_epoch: "ep-1".into(),
                mode: DesktopAssistanceMode::ContinuousObserve,
                prompt: "check".into(),
                input_version: 1,
                frame_seq: 0,
                remaining_images: 10,
                expires_at_unix_ms: now + 60_000,
                lease_expires_at_unix_ms: now + 30_000,
                last_frame_at_unix_ms: None,
                status: DesktopAssistanceStatus::Active,
                video_source_key: None,
                in_flight: false,
                last_approved: None,
                approved_answers: HashMap::new(),
                last_answer_id: None,
                last_answer_text: None,
                play_generation: 0,
                active_vision_cancel: Some(cancel.clone()),
                active_tts_cancel: None,
            },
        );
        svc.revoke_from_device(
            "dev-1",
            &DesktopObservationStateChangedPayload {
                controller_connection_id: None,
                connection_epoch: None,
                reason: DesktopObservationRevokeReason::SecureDesktopActive,
                ai_agent_revision: 1,
                computer_use_revision: 1,
            },
        );
        assert!(cancel.is_cancelled());
        let err = svc
            .renew(
                "u-1",
                &RenewDesktopAssistanceRequest {
                    observation_id: "obs-1".into(),
                    controller_connection_id: "ctrl-1".into(),
                    connection_epoch: "ep-1".into(),
                },
            )
            .unwrap_err();
        assert!(matches!(
            err,
            DesktopAssistanceError::Coded(DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED, _)
        ));
    }

    #[test]
    fn utterance_is_single_use_and_short_readback_is_not_suppressed() {
        let svc = OssDesktopAssistanceService::default();
        let u = svc.store_utterance("u-1", Some("obs-1".into()), "3759".into(), 420);
        assert!(u.allow_auto_submit);
        let mut state = svc.state.lock().unwrap();
        assert!(
            take_utterance(
                &mut state,
                "u-1",
                Some("obs-1"),
                &u.utterance_id,
                now_unix_ms()
            )
            .is_ok()
        );
        assert!(
            take_utterance(
                &mut state,
                "u-1",
                Some("obs-1"),
                &u.utterance_id,
                now_unix_ms()
            )
            .is_err()
        );
    }

    #[test]
    fn completed_stop_cancels_active_tts_and_expired_obs_rejects_tts() {
        let svc = OssDesktopAssistanceService::default();
        let now = now_unix_ms();
        let tts_cancel = CancellationToken::new();
        let mut answers = HashMap::new();
        answers.insert("ans-1".to_string(), "ok".to_string());
        svc.state.lock().unwrap().observations.insert(
            "obs-comp".into(),
            ActiveObservation {
                observation_id: "obs-comp".into(),
                owner_user_id: "u-1".into(),
                device_id: "dev-1".into(),
                controller_connection_id: "ctrl-1".into(),
                connection_epoch: "ep-1".into(),
                mode: DesktopAssistanceMode::AskOnce,
                prompt: "check".into(),
                input_version: 1,
                frame_seq: 1,
                remaining_images: 9,
                expires_at_unix_ms: now + 60_000,
                lease_expires_at_unix_ms: now + 30_000,
                last_frame_at_unix_ms: Some(now),
                status: DesktopAssistanceStatus::Completed,
                video_source_key: None,
                in_flight: false,
                last_approved: None,
                approved_answers: answers.clone(),
                last_answer_id: Some("ans-1".into()),
                last_answer_text: Some("ok".into()),
                play_generation: 1,
                active_vision_cancel: None,
                active_tts_cancel: Some((1, tts_cancel.clone())),
            },
        );
        // Active TTS on Completed is allowed before expiry/stop.
        let (_, _) = svc.lookup_tts_text("u-1", "obs-comp", "ans-1", 2).unwrap();
        assert!(tts_cancel.is_cancelled());

        // Stopping a Completed observation cancels active TTS and blocks future TTS.
        let active_after_lookup = svc
            .state
            .lock()
            .unwrap()
            .observations
            .get("obs-comp")
            .unwrap()
            .active_tts_cancel
            .as_ref()
            .unwrap()
            .1
            .clone();
        let stopped = svc
            .stop(
                "u-1",
                &StopDesktopAssistanceRequest {
                    observation_id: "obs-comp".into(),
                    reason: Some("handoff".into()),
                },
            )
            .unwrap();
        assert_eq!(stopped.status, DesktopAssistanceStatus::Stopped);
        assert!(active_after_lookup.is_cancelled());
        assert!(svc.lookup_tts_text("u-1", "obs-comp", "ans-1", 3).is_err());

        // Expired lease rejects TTS even when status is Completed.
        svc.state.lock().unwrap().observations.insert(
            "obs-exp-tts".into(),
            ActiveObservation {
                observation_id: "obs-exp-tts".into(),
                owner_user_id: "u-1".into(),
                device_id: "dev-1".into(),
                controller_connection_id: "ctrl-1".into(),
                connection_epoch: "ep-1".into(),
                mode: DesktopAssistanceMode::AskOnce,
                prompt: "check".into(),
                input_version: 1,
                frame_seq: 1,
                remaining_images: 9,
                expires_at_unix_ms: now + 60_000,
                lease_expires_at_unix_ms: now - 1,
                last_frame_at_unix_ms: Some(now - 5_000),
                status: DesktopAssistanceStatus::Completed,
                video_source_key: None,
                in_flight: false,
                last_approved: None,
                approved_answers: answers,
                last_answer_id: Some("ans-1".into()),
                last_answer_text: Some("ok".into()),
                play_generation: 1,
                active_vision_cancel: None,
                active_tts_cancel: None,
            },
        );
        assert!(
            svc.lookup_tts_text("u-1", "obs-exp-tts", "ans-1", 1)
                .is_err()
        );
    }

    #[test]
    fn structured_output_helper_strips_metadata_and_respects_flag() {
        let raw = "Click here.\n```desktop_assist_meta\n\
{\"annotations\":[{\"order\":1,\"kind\":\"box\",\"label\":\"OK\",\"x\":100,\"y\":100,\"width\":50,\"height\":50}],\
\"handoff_proposal\":{\"summary\":\"Click\",\"instruction\":\"Click OK\"}}\n```";
        let with_ann = parse_structured_desktop_assist_output(raw, true);
        assert_eq!(with_ann.answer_text, "Click here.");
        assert_eq!(with_ann.annotations.len(), 1);
        assert!(with_ann.handoff_proposal.is_some());

        let without_ann = parse_structured_desktop_assist_output(raw, false);
        assert_eq!(without_ann.answer_text, "Click here.");
        assert!(without_ann.annotations.is_empty());
        assert!(without_ann.handoff_proposal.is_none());
    }
}
