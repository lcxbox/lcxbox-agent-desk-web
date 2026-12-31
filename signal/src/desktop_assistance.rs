//! Single-instance in-memory desktop assistance service for OSS signal.
//!
//! Deliberately decoupled from `agent_run_event_store` and independent assistant
//! workspace history. Has no Redis or cross-node routing; process restart clears
//! active observations and live collaboration bindings so recovery fails closed.
//! Shares exact wire contracts (`desk_agent_protocol::desktop_assistance`) and
//! pure scheduling/validation logic (`desk_diagnose_core::desktop_assistance`)
//! with Manager.

pub mod collaboration;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use desk_agent_data_store::main_request::FrameReviewStatus;
#[cfg(test)]
use desk_agent_protocol::ai_agent::AiAgentAsk;
use desk_agent_protocol::desktop_assistance::{
    CancelDesktopAssistanceTtsRequest, CancelDesktopAssistanceTtsResponse, CollaborationBinding,
    CollaborationBindingCheckpoint, CollaborationInputKind, DEFAULT_LEASE_RENEW_SECS,
    DEFAULT_LEASE_TTL_SECS, DEFAULT_MAX_DURATION_SECS, DEFAULT_MAX_IMAGES,
    DEFAULT_MIN_IMAGE_INTERVAL_SECS, DesktopAssistanceCapabilities, DesktopAssistanceMode,
    DesktopAssistanceSessionView, DesktopAssistanceStatus, DesktopAssistanceUtteranceResponse,
    EphemeralCollaborationFrameRef, InitCollaborationSessionRequest,
    InitCollaborationSessionResponse, IssueDesktopAssistanceTtsTicketRequest,
    IssueDesktopAssistanceTtsTicketResponse, RenewDesktopAssistanceRequest,
    StartDesktopAssistanceRequest, StopDesktopAssistanceRequest, StopDesktopAssistanceResponse,
    SubmitDesktopAssistanceFrameRequest, SubmitDesktopAssistanceFrameResponse,
    UpdateCollaborationScopeRequest, UpdateCollaborationScopeResponse,
};
use desk_agent_protocol::desktop_observation::{
    CollaborationAnnotationDenyReason, CollaborationAnnotationDisplayedPayload,
    DesktopObservationDenyReason, DesktopObservationRevokeReason,
    DesktopObservationStateChangedPayload, DesktopObservationVerifiedPayload,
    DesktopObservationVerifyPayload, DisplayCollaborationAnnotationPayload,
};
use desk_diagnose_core::desktop_assistance::{
    CollaborationTurnOrigin, DEFAULT_PLAYBACK_OVERLAP_MARGIN_MS, FrameAdmissionCheck,
    PlaybackInterval, SpeakableSentence, StreamingProseFilter, UtteranceAutoSubmitAssessment,
    ValidatedJpegFrame, assess_utterance_auto_submit, can_submit_frame, next_status_after_frame,
    validate_prompt,
};
use desk_signal_facade::model::auth_context::AuthKind;
use desk_signal_facade::model::connection::{ConnectionState, SharedConnectionMap};
use desk_signal_facade::model::signal::{ForwardSignalingSender, SignalingModel, SignalingType};
use desk_signal_facade::service::DesktopObservationObserver;
use desk_utils::error::DeskErrorCode;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::config::connection::DatabaseConnection;
use crate::model_provider::ModelProviderConfig;
use crate::speech_gateway::SpeechGatewayConfig;

pub use collaboration::{
    COLLABORATION_KEY_PREFIX, ClaimedEphemeralFrame, CollaborationConfirmationBinding,
    CollaborationDeliveryControl, CollaborationTurnGuard, DeliveryDecision, EphemeralFrameEntry,
    EphemeralFrameStore, LiveCollaborationSession, allows_command_template_exemption_for_session,
    allows_indirect_delegation_for_session, apply_streaming_prose_filter, attach_transient_frame,
    collaboration_guidance, derive_collaboration_conversation_key, effective_approval_update,
    filter_tools_for_collaboration_scope, is_reserved_collaboration_key,
    strip_indirect_delegation_tools,
};

const VERIFY_TIMEOUT: Duration = Duration::from_secs(5);
const ANNOTATION_TIMEOUT: Duration = Duration::from_secs(5);
const UTTERANCE_TTL_MS: i64 = 60_000;
const TTS_TICKET_TTL_MS: i64 = 30_000;
const MAX_OBSERVATIONS: usize = 128;
const MAX_UTTERANCES: usize = 256;
const MAX_TTS_TICKETS: usize = 256;
const MAX_TTS_REPLAYS_PER_ANSWER: u32 = 3;
const MAX_PLAYBACK_INTERVALS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopAssistanceError {
    Coded(DeskErrorCode, String),
}

impl DesktopAssistanceError {
    pub fn new(code: DeskErrorCode, msg: impl Into<String>) -> Self {
        Self::Coded(code, msg.into())
    }

    pub fn into_agent_error(self) -> desk_agent_protocol::AgentError {
        let Self::Coded(code, message) = self;
        let kind = match code {
            DeskErrorCode::PERMISSION_ERROR => {
                desk_agent_protocol::AgentErrorKind::PermissionDenied
            }
            DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED => {
                desk_agent_protocol::AgentErrorKind::SessionUnavailable
            }
            DeskErrorCode::AI_CONTENT_BLOCKED => {
                desk_agent_protocol::AgentErrorKind::PermissionDenied
            }
            DeskErrorCode::AI_MODEL_IMAGE_INPUT_UNSUPPORTED => {
                desk_agent_protocol::AgentErrorKind::ModelRejected
            }
            _ => desk_agent_protocol::AgentErrorKind::InvalidInput,
        };
        desk_agent_protocol::AgentError {
            kind,
            message,
            retryable: false,
            safe_for_model: false,
            error_code: Some(code.code()),
        }
    }
}

fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

type VerifyWaiter = (String, oneshot::Sender<DesktopObservationVerifiedPayload>);
type AnnotationWaiter = (
    String,
    oneshot::Sender<CollaborationAnnotationDisplayedPayload>,
);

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

    /// Drop every pending verification waiter bound to a disconnected device connection.
    pub fn drain_for_connection(&self, connection_id: &str) {
        self.waiters
            .lock()
            .unwrap()
            .retain(|_, (expected, _)| expected != connection_id);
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

#[derive(Default, Clone)]
pub struct PendingAnnotationDisplayStore {
    waiters: Arc<Mutex<HashMap<String, AnnotationWaiter>>>,
}

impl PendingAnnotationDisplayStore {
    pub fn register(
        &self,
        request_id: String,
        device_connection_id: String,
    ) -> oneshot::Receiver<CollaborationAnnotationDisplayedPayload> {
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

    pub fn drain_for_connection(&self, connection_id: &str) {
        self.waiters
            .lock()
            .unwrap()
            .retain(|_, (expected, _)| expected != connection_id);
    }

    pub fn complete(
        &self,
        request_id: &str,
        source_connection_id: &str,
        payload: CollaborationAnnotationDisplayedPayload,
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

/// Bounded single-use WebSocket ticket for TTS playback (`P1-2`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredTtsTicket {
    pub ticket: String,
    pub owner_user_id: String,
    pub observation_id: String,
    pub root_conversation_id: String,
    pub turn_id: String,
    pub message_id: String,
    pub play_generation: u64,
    pub expires_at_unix_ms: i64,
}

struct ActiveObservation {
    observation_id: String,
    owner_user_id: String,
    device_id: String,
    root_conversation_id: Option<String>,
    controller_connection_id: String,
    connection_epoch: String,
    source_generation: u64,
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
    approved_answers: HashMap<String, String>,
    last_answer_id: Option<String>,
    last_answer_text: Option<String>,
    last_answer_replays: u32,
    play_generation: u64,
    playback_revoked: bool,
    playback_intervals: Vec<PlaybackInterval>,
    active_tts_cancel: Option<(u64, CancellationToken)>,
    active_playback_id: Option<String>,
    active_asr_cancels: Vec<CancellationToken>,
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
        if let Some((_, cancel)) = self.active_tts_cancel.take() {
            cancel.cancel();
        }
        self.active_playback_id = None;
        self.playback_revoked = true;
        for cancel in self.active_asr_cancels.drain(..) {
            cancel.cancel();
        }
    }

    fn is_live_or_playing(&self, now: i64) -> bool {
        let unexpired = now < self.expires_at_unix_ms && now < self.lease_expires_at_unix_ms;
        (matches!(
            self.status,
            DesktopAssistanceStatus::Active | DesktopAssistanceStatus::Completed
        ) && unexpired)
            || (self.active_tts_cancel.is_some() && unexpired)
    }

    fn extend_active_window(&mut self, now: i64) {
        if self.status == DesktopAssistanceStatus::Active
            && now < self.expires_at_unix_ms
            && now < self.lease_expires_at_unix_ms
        {
            self.expires_at_unix_ms = self
                .expires_at_unix_ms
                .max(now + i64::from(DEFAULT_MAX_DURATION_SECS) * 1000);
            self.lease_expires_at_unix_ms =
                (now + i64::from(DEFAULT_LEASE_TTL_SECS) * 1000).min(self.expires_at_unix_ms);
        }
    }

    fn record_playback_interval(&mut self, interval: PlaybackInterval) {
        if self.playback_intervals.len() >= MAX_PLAYBACK_INTERVALS {
            self.playback_intervals.remove(0);
        }
        self.playback_intervals.push(interval);
    }
}

fn prune_state(state: &mut State, now: i64) {
    state.utterances.retain(|_, u| now < u.expires_at_unix_ms);
    if state.utterances.len() > MAX_UTTERANCES {
        let mut keys: Vec<(i64, String)> = state
            .utterances
            .iter()
            .map(|(k, u)| (u.expires_at_unix_ms, k.clone()))
            .collect();
        keys.sort_by_key(|(exp, _)| *exp);
        let drop_count = state.utterances.len() - MAX_UTTERANCES;
        for (_, key) in keys.into_iter().take(drop_count) {
            state.utterances.remove(&key);
        }
    }

    state.tts_tickets.retain(|_, t| now < t.expires_at_unix_ms);
    if state.tts_tickets.len() > MAX_TTS_TICKETS {
        let mut keys: Vec<(i64, String)> = state
            .tts_tickets
            .iter()
            .map(|(k, t)| (t.expires_at_unix_ms, k.clone()))
            .collect();
        keys.sort_by_key(|(exp, _)| *exp);
        let drop_count = state.tts_tickets.len() - MAX_TTS_TICKETS;
        for (_, key) in keys.into_iter().take(drop_count) {
            state.tts_tickets.remove(&key);
        }
    }

    state.ephemeral_frames.prune(now);
    state.desktop.permits.retain(|id, _| {
        state
            .observations
            .get(id)
            .is_some_and(|o| o.is_live_or_playing(now))
    });

    let expired_obs: Vec<String> = state
        .observations
        .iter()
        .filter(|(_, o)| !o.is_live_or_playing(now))
        .map(|(k, _)| k.clone())
        .collect();
    for key in expired_obs {
        if let Some(mut obs) = state.observations.remove(&key) {
            obs.cancel_active_calls();
            state
                .ephemeral_frames
                .purge_for_observation(&key, FrameReviewStatus::Expired);
            state.tts_tickets.retain(|_, t| t.observation_id != key);
        }
    }
    if state.observations.len() > MAX_OBSERVATIONS {
        let mut evictable: Vec<(i64, String)> = state
            .observations
            .iter()
            .filter(|(_, o)| {
                o.status != DesktopAssistanceStatus::Active && o.active_tts_cancel.is_none()
            })
            .map(|(k, o)| (o.expires_at_unix_ms, k.clone()))
            .collect();
        evictable.sort_by_key(|(exp, _)| *exp);
        for (_, key) in evictable {
            if state.observations.len() <= MAX_OBSERVATIONS {
                break;
            }
            if let Some(mut obs) = state.observations.remove(&key) {
                obs.cancel_active_calls();
                state
                    .ephemeral_frames
                    .purge_for_observation(&key, FrameReviewStatus::Expired);
                state.tts_tickets.retain(|_, t| t.observation_id != key);
            }
        }
    }
}

#[derive(Default)]
struct State {
    desktop: input::DesktopState,
    origins: HashMap<(String, String), (CollaborationTurnOrigin, u64)>,
    observations: HashMap<String, ActiveObservation>,
    collaboration_sessions: HashMap<String, LiveCollaborationSession>,
    ephemeral_frames: EphemeralFrameStore,
    utterances: HashMap<String, StoredUtterance>,
    tts_tickets: HashMap<String, StoredTtsTicket>,
}

type PendingInterrupts = HashMap<String, (String, oneshot::Sender<bool>)>;

#[derive(Clone, Default)]
pub struct OssDesktopAssistanceService {
    control_lock: Arc<tokio::sync::Mutex<()>>,
    interrupts: Arc<Mutex<PendingInterrupts>>,
    state: Arc<Mutex<State>>,
    pending_verify: PendingObservationVerifyStore,
    pending_annotations: PendingAnnotationDisplayStore,
    delivery_control: CollaborationDeliveryControl,
}

pub fn global_desktop_assistance() -> OssDesktopAssistanceService {
    static INSTANCE: OnceLock<OssDesktopAssistanceService> = OnceLock::new();
    INSTANCE
        .get_or_init(OssDesktopAssistanceService::default)
        .clone()
}

impl OssDesktopAssistanceService {
    #[cfg(test)]
    pub fn with_delivery_control(delivery_control: CollaborationDeliveryControl) -> Self {
        Self {
            delivery_control,
            ..Self::default()
        }
    }

    pub fn delivery_control(&self) -> CollaborationDeliveryControl {
        self.delivery_control
    }

    pub fn pending_verify(&self) -> PendingObservationVerifyStore {
        self.pending_verify.clone()
    }

    pub fn pending_annotations(&self) -> PendingAnnotationDisplayStore {
        self.pending_annotations.clone()
    }

    pub fn frame_review_status(&self, request_id: &str) -> Option<FrameReviewStatus> {
        let now = now_unix_ms();
        self.state
            .lock()
            .unwrap()
            .ephemeral_frames
            .status(request_id, now)
    }

    /// Admit a collaboration `AskAiAgent` request against the live in-memory
    /// binding and observation. Fails closed after OSS restart (missing live
    /// binding), on revoked/expired observation, stale `mode_revision`, `H4`
    /// violations, or missing/expired/claimed ephemeral frames. Never silently
    /// downgrades a frame request to text-only.
    #[cfg(test)]
    pub fn admit_collaboration_ask(
        &self,
        actor_user_id: &str,
        device_id: &str,
        browser_connection_id: &str,
        ask: &AiAgentAsk,
        ctx: &desk_agent_protocol::desktop_assistance::CollaborationAskContext,
        claim_frame: bool,
    ) -> Result<Arc<CollaborationTurnGuard>, DesktopAssistanceError> {
        if ctx.observation_id.trim().is_empty() || ctx.request_id.trim().is_empty() {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::INVALID_PARAMS,
                "collaboration observation_id and request_id are required",
            ));
        }
        if let Some(region) = ctx.user_focus_region {
            region
                .validate()
                .map_err(|e| DesktopAssistanceError::new(DeskErrorCode::INVALID_PARAMS, e))?;
        }
        let root_conversation_id = ask
            .conversation_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                DesktopAssistanceError::new(
                    DeskErrorCode::PERMISSION_ERROR,
                    "collaboration ask requires root_conversation_id",
                )
            })?;
        let now = now_unix_ms();
        let mut state = self.state.lock().unwrap();
        let Some(live_obs_id) = state
            .collaboration_sessions
            .get(root_conversation_id)
            .and_then(|live| live.observation_id.clone())
        else {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                "collaboration session binding missing (expired or host restarted)",
            ));
        };
        if live_obs_id != ctx.observation_id {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::PRECONDITION_FAILED,
                "collaboration observation_id mismatch",
            ));
        }
        let (obs_input_version, obs_owner, obs_device, obs_ctrl, obs_status, obs_exp, obs_lease) = {
            let obs = state.observations.get(&ctx.observation_id).ok_or_else(|| {
                DesktopAssistanceError::new(
                    DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                    "collaboration observation not found",
                )
            })?;
            (
                obs.input_version,
                obs.owner_user_id.clone(),
                obs.device_id.clone(),
                obs.controller_connection_id.clone(),
                obs.status,
                obs.expires_at_unix_ms,
                obs.lease_expires_at_unix_ms,
            )
        };
        if matches!(
            obs_status,
            DesktopAssistanceStatus::Stopped
                | DesktopAssistanceStatus::Revoked
                | DesktopAssistanceStatus::Expired
        ) || now >= obs_exp
            || now >= obs_lease
        {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                "collaboration observation stopped, revoked, or expired",
            ));
        }
        if obs_owner != actor_user_id
            || obs_device != device_id
            || obs_ctrl != browser_connection_id
        {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::PERMISSION_ERROR,
                "collaboration observation ownership mismatch",
            ));
        }

        let (binding, execution_scope, mode_revision) = {
            let live = state
                .collaboration_sessions
                .get_mut(root_conversation_id)
                .ok_or_else(|| {
                    DesktopAssistanceError::new(
                        DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                        "collaboration session binding missing (expired or host restarted)",
                    )
                })?;
            if live.owner_user_id != actor_user_id
                || live.device_id != device_id
                || live.controller_connection_id != browser_connection_id
            {
                return Err(DesktopAssistanceError::new(
                    DeskErrorCode::PERMISSION_ERROR,
                    "collaboration session ownership mismatch",
                ));
            }
            if live.mode_revision != ctx.mode_revision {
                return Err(DesktopAssistanceError::new(
                    DeskErrorCode::PRECONDITION_FAILED,
                    "collaboration mode_revision mismatch",
                ));
            }
            // Enforce H4 separation. Note that `submit_frame` may already have
            // registered this exact `request_id` in its kind-specific set.
            let already_admitted_same_kind = match ctx.input_kind {
                CollaborationInputKind::AutoObservationUpdate => {
                    if live.owner_request_ids.contains(&ctx.request_id) {
                        return Err(DesktopAssistanceError::new(
                            DeskErrorCode::INVALID_PARAMS,
                            "auto_observation_update cannot reuse an owner request_id",
                        ));
                    }
                    if live.completed_request_ids.contains(&ctx.request_id) {
                        return Err(DesktopAssistanceError::new(
                            DeskErrorCode::PRECONDITION_FAILED,
                            "auto_observation_update cannot replay a completed request",
                        ));
                    }
                    live.pending_auto_request_ids.contains(&ctx.request_id)
                }
                CollaborationInputKind::OwnerNewRequest | CollaborationInputKind::OwnerFollowUp => {
                    if live.completed_request_ids.contains(&ctx.request_id) {
                        return Err(DesktopAssistanceError::new(
                            DeskErrorCode::PRECONDITION_FAILED,
                            "request_id already completed",
                        ));
                    }
                    live.owner_request_ids.contains(&ctx.request_id)
                }
            };
            if claim_frame && !already_admitted_same_kind {
                live.record_request_admitted(&ctx.request_id, ctx.input_kind, obs_input_version)?;
            }
            (
                live.binding(&ctx.request_id)?,
                live.execution_scope,
                live.mode_revision,
            )
        };

        let (frame_ref, transient_image_data_url) = if let Some(fid) = ctx.frame_ref_id.as_deref() {
            if claim_frame {
                let claimed = state.ephemeral_frames.claim_for_ref(
                    actor_user_id,
                    &ctx.observation_id,
                    fid,
                    &ctx.request_id,
                    mode_revision,
                    now,
                )?;
                (Some(claimed.frame_ref), Some(claimed.data_url))
            } else {
                let Some(entry_ref) = state.ephemeral_frames.frame_ref(&ctx.request_id) else {
                    return Err(DesktopAssistanceError::new(
                        DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                        "ephemeral frame not found or purged",
                    ));
                };
                if entry_ref.frame_ref_id != fid || entry_ref.observation_id != ctx.observation_id {
                    return Err(DesktopAssistanceError::new(
                        DeskErrorCode::PRECONDITION_FAILED,
                        "ephemeral frame_ref_id mismatch",
                    ));
                }
                (Some(entry_ref.clone()), None)
            }
        } else {
            (None, None)
        };

        let frame_status = frame_ref
            .as_ref()
            .and_then(|f| state.ephemeral_frames.status(&f.request_id, now));
        collaboration::enforce_checkpoint(
            CollaborationBindingCheckpoint::Admit,
            &binding,
            &binding,
            frame_ref.as_ref(),
            frame_status,
            now,
        )?;

        Ok(Arc::new(CollaborationTurnGuard::new(
            ctx.clone(),
            binding,
            execution_scope,
            frame_ref,
            transient_image_data_url,
            ask.client_message_id.clone(),
            self.delivery_control,
            obs_input_version,
        )))
    }

    pub(crate) fn remember_turn(&self, turn: &str, g: &CollaborationTurnGuard) {
        let mut state = self.state.lock().unwrap();
        let State {
            origins,
            observations,
            ..
        } = &mut *state;
        let now = now_unix_ms();
        origins.retain(|_, (o, _)| {
            observations
                .get(&o.binding.observation_id)
                .is_some_and(|obs| {
                    now < obs.expires_at_unix_ms && now < obs.lease_expires_at_unix_ms
                })
        });
        origins
            .entry((g.binding.root_conversation_id.clone(), turn.to_owned()))
            .or_insert_with(|| {
                (
                    CollaborationTurnOrigin {
                        binding: g.binding.clone(),
                        execution_scope: g.execution_scope,
                        input_kind: g.ctx.input_kind,
                    },
                    g.input_version,
                )
            });
    }

    pub(crate) fn resume_question(
        &self,
        session: &desk_diagnose_core::session::PersistedAgentSession,
        turn: &str,
        request: &str,
    ) -> Option<Arc<CollaborationTurnGuard>> {
        let (origin, version) = self
            .state
            .lock()
            .unwrap()
            .origins
            .get(&(session.conversation_id.clone(), turn.to_owned()))
            .cloned()?;
        if !origin.matches_session(session)
            || self
                .require_live_binding(&session.conversation_id)
                .ok()?
                .execution_scope
                != origin.execution_scope
        {
            return None;
        }
        let mut binding = origin.binding;
        binding.request_id = request.into();
        self.verify_checkpoint(
            CollaborationBindingCheckpoint::ApprovalResume,
            &binding,
            request,
            None,
        )
        .ok()?;
        let ctx = desk_agent_protocol::desktop_assistance::CollaborationAskContext {
            observation_id: binding.observation_id.clone(),
            request_id: request.into(),
            input_kind: origin.input_kind,
            mode_revision: binding.mode_revision,
            frame_ref_id: None,
            user_focus_region: None,
        };
        Some(Arc::new(CollaborationTurnGuard::new(
            ctx,
            binding,
            origin.execution_scope,
            None,
            None,
            request.into(),
            self.delivery_control,
            version,
        )))
    }

    /// Fail-closed check returning the live in-memory collaboration session.
    /// After OSS restart, missing entries return `DESKTOP_ASSISTANCE_SESSION_EXPIRED`.
    pub fn require_live_binding(
        &self,
        root_conversation_id: &str,
    ) -> Result<LiveCollaborationSession, DesktopAssistanceError> {
        let state = self.state.lock().unwrap();
        state
            .collaboration_sessions
            .get(root_conversation_id)
            .cloned()
            .ok_or_else(|| {
                DesktopAssistanceError::new(
                    DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                    "collaboration session binding missing (expired or host restarted)",
                )
            })
    }

    /// Initialize or re-bind a dedicated device-bound collaboration root session.
    pub async fn init_collaboration_session(
        &self,
        db: &DatabaseConnection,
        connections: &SharedConnectionMap,
        owner_user_id: &str,
        req: InitCollaborationSessionRequest,
    ) -> Result<InitCollaborationSessionResponse, DesktopAssistanceError> {
        collaboration::check_personal_owner(owner_user_id)?;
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
        if req.device_id.trim().is_empty() {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::INVALID_PARAMS,
                "missing device or controller binding fields",
            ));
        }
        let approval_update =
            effective_approval_update(req.approval_mode, req.confirmed_no_review_id.as_deref())?;
        let root_conversation_id = derive_collaboration_conversation_key(
            owner_user_id,
            &req.device_id,
            req.client_conversation_id.as_deref(),
        )?;
        let now = jiff::Timestamp::now();
        let now_rfc3339 = desk_utils::datetime::rfc3339(now);
        let now_db = desk_agent_data_store::datetime::utc_now();
        let resp = collaboration::persist_init_collaboration_session(
            db,
            owner_user_id,
            &req,
            &root_conversation_id,
            &now_rfc3339,
            now_db,
        )
        .await?;

        let confirmation_binding = approval_update.and_then(|(_, conf_id)| {
            conf_id.map(|confirmed_no_review_id| CollaborationConfirmationBinding {
                root_conversation_id: root_conversation_id.clone(),
                owner_user_id: owner_user_id.to_string(),
                device_id: req.device_id.clone(),
                start_generation: resp.start_generation,
                confirmed_no_review_id,
            })
        });
        let mut state = self.state.lock().unwrap();
        let source_generation = state
            .collaboration_sessions
            .get(&root_conversation_id)
            .map(|prev| prev.source_generation.saturating_add(1))
            .unwrap_or(1);
        state.collaboration_sessions.insert(
            root_conversation_id.clone(),
            LiveCollaborationSession {
                root_conversation_id: root_conversation_id.clone(),
                owner_user_id: owner_user_id.to_string(),
                device_id: req.device_id,
                controller_connection_id: req.controller_connection_id,
                connection_epoch: req.connection_epoch,
                device_connection_generation: resp.start_generation,
                execution_scope: resp.execution_scope,
                mode_revision: resp.mode_revision,
                start_generation: resp.start_generation,
                source_generation,
                observation_id: None,
                confirmation_binding,
                completed_request_ids: Default::default(),
                owner_request_ids: Default::default(),
                pending_auto_request_ids: Default::default(),
                last_completed_owner_input_version: 0,
            },
        );
        Ok(InitCollaborationSessionResponse {
            source_generation,
            ..resp
        })
    }

    /// CAS-fenced scope transition (`Executable` <-> `ExplainOnly`).
    /// Bumping `mode_revision` immediately purges stale ephemeral frames,
    /// cancels in-flight TTS/ASR, and withdraws pending permission requests.
    pub async fn update_collaboration_scope(
        &self,
        db: &DatabaseConnection,
        owner_user_id: &str,
        req: UpdateCollaborationScopeRequest,
    ) -> Result<UpdateCollaborationScopeResponse, DesktopAssistanceError> {
        collaboration::check_personal_owner(owner_user_id)?;
        // Fail closed after restart if live in-memory binding is missing.
        {
            let state = self.state.lock().unwrap();
            let Some(live) = state.collaboration_sessions.get(&req.root_conversation_id) else {
                return Err(DesktopAssistanceError::new(
                    DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                    "collaboration session binding missing (expired or host restarted)",
                ));
            };
            if live.owner_user_id != owner_user_id || live.device_id != req.device_id {
                return Err(DesktopAssistanceError::new(
                    DeskErrorCode::PERMISSION_ERROR,
                    "collaboration session ownership mismatch",
                ));
            }
            if live.mode_revision != req.expected_mode_revision {
                return Err(DesktopAssistanceError::new(
                    DeskErrorCode::PRECONDITION_FAILED,
                    "collaboration mode_revision mismatch",
                ));
            }
        }
        let approval_update =
            effective_approval_update(req.approval_mode, req.confirmed_no_review_id.as_deref())?;
        let now = jiff::Timestamp::now();
        let now_rfc3339 = desk_utils::datetime::rfc3339(now);
        let now_db = desk_agent_data_store::datetime::utc_now();
        let resp = collaboration::persist_update_collaboration_scope(
            db,
            owner_user_id,
            &req,
            &now_rfc3339,
            now_db,
        )
        .await?;

        let mut state = self.state.lock().unwrap();
        let obs_id = if let Some(live) = state
            .collaboration_sessions
            .get_mut(&req.root_conversation_id)
        {
            live.execution_scope = resp.execution_scope;
            live.mode_revision = resp.mode_revision;
            if let Some((_, conf_id)) = approval_update {
                live.confirmation_binding =
                    conf_id.map(|confirmed_no_review_id| CollaborationConfirmationBinding {
                        root_conversation_id: live.root_conversation_id.clone(),
                        owner_user_id: live.owner_user_id.clone(),
                        device_id: live.device_id.clone(),
                        start_generation: live.start_generation,
                        confirmed_no_review_id,
                    });
            }
            live.pending_auto_request_ids.clear();
            live.observation_id.clone()
        } else {
            None
        };
        if let Some(obs_id) = obs_id {
            state
                .ephemeral_frames
                .purge_stale_mode_revision(&obs_id, resp.mode_revision);
            state.tts_tickets.retain(|_, t| t.observation_id != obs_id);
            if let Some(obs) = state.observations.get_mut(&obs_id) {
                let now = now_unix_ms();
                obs.cancel_active_calls();
                if obs.status == DesktopAssistanceStatus::Active
                    && now < obs.expires_at_unix_ms
                    && now < obs.lease_expires_at_unix_ms
                {
                    obs.playback_revoked = false;
                    obs.extend_active_window(now);
                }
            }
        }
        Ok(resp)
    }

    /// Enforce all 6 collaboration binding checkpoints against the live session
    /// and optional ephemeral frame reference.
    pub fn verify_checkpoint(
        &self,
        checkpoint: CollaborationBindingCheckpoint,
        actual: &CollaborationBinding,
        request_id: &str,
        frame_ref: Option<&EphemeralCollaborationFrameRef>,
    ) -> Result<(), DesktopAssistanceError> {
        let now = now_unix_ms();
        let state = self.state.lock().unwrap();
        if !is_reserved_collaboration_key(&actual.root_conversation_id)
            && !state
                .collaboration_sessions
                .contains_key(&actual.root_conversation_id)
        {
            return state.desktop.check(actual, frame_ref, now);
        }
        let live = state
            .collaboration_sessions
            .get(&actual.root_conversation_id)
            .ok_or_else(|| {
                DesktopAssistanceError::new(
                    DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                    "collaboration session binding missing (expired or host restarted)",
                )
            })?;
        let expected = live.binding(request_id)?;
        let obs = state
            .observations
            .get(&expected.observation_id)
            .ok_or_else(|| {
                DesktopAssistanceError::new(
                    DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                    "collaboration observation not found",
                )
            })?;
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
                "collaboration observation stopped, revoked, or expired",
            ));
        }
        let frame_status =
            frame_ref.and_then(|f| state.ephemeral_frames.status(&f.request_id, now));
        collaboration::enforce_checkpoint(
            checkpoint,
            actual,
            &expected,
            frame_ref,
            frame_status,
            now,
        )
    }

    /// Single-consumer atomic claim of an approved ephemeral frame.
    pub fn claim_ephemeral_frame(
        &self,
        owner_user_id: &str,
        observation_id: &str,
        request_id: &str,
    ) -> Result<ClaimedEphemeralFrame, DesktopAssistanceError> {
        let now = now_unix_ms();
        let mut state = self.state.lock().unwrap();
        let current_mode_revision = state
            .observations
            .get(observation_id)
            .and_then(|obs| obs.root_conversation_id.as_deref())
            .and_then(|root| state.collaboration_sessions.get(root))
            .map(|live| live.mode_revision)
            .unwrap_or(1);
        state.ephemeral_frames.claim(
            owner_user_id,
            observation_id,
            request_id,
            current_mode_revision,
            now,
        )
    }

    /// Compaction guard: returns `false` when an observation holds an unreviewed
    /// unique frame so compaction cannot drop it or downgrade to text-only (`H-R2`).
    pub fn can_compact_observation(&self, observation_id: &str) -> bool {
        let now = now_unix_ms();
        let state = self.state.lock().unwrap();
        !state
            .ephemeral_frames
            .has_unreviewed_frame(observation_id, now)
    }

    /// Mark an observation's collaboration request completed (`H4` anti-replay).
    pub fn mark_request_completed(
        &self,
        root_conversation_id: &str,
        request_id: &str,
        input_kind: CollaborationInputKind,
        input_version: u64,
    ) {
        let mut state = self.state.lock().unwrap();
        if let Some(live) = state.collaboration_sessions.get_mut(root_conversation_id) {
            live.mark_request_completed(request_id, input_kind, input_version);
        }
    }

    /// Record an approved answer for an observation so TTS playback and replay
    /// checks remain strictly server-authored.
    pub fn record_approved_answer(
        &self,
        observation_id: &str,
        answer_id: String,
        answer_text: String,
    ) {
        let mut state = self.state.lock().unwrap();
        if let Some(obs) = state.observations.get_mut(observation_id) {
            obs.approved_answers
                .insert(answer_id.clone(), answer_text.clone());
            obs.last_answer_id = Some(answer_id);
            obs.last_answer_text = Some(answer_text);
            obs.last_answer_replays = 0;
        }
    }

    /// Sentence-level prose filter helper for streaming TTS (`P1-2`).
    pub fn split_speakable_sentences(text: &str) -> Vec<SpeakableSentence> {
        let mut filter = StreamingProseFilter::new();
        let mut out = filter.push_delta(text).sentences;
        out.extend(filter.finish().sentences);
        out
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
            asr_available: speech_pub.asr_available,
            tts_available: speech_pub.tts_available,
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

    /// Relay transient collaboration annotations (`665` -> `666`) ONLY for
    /// `Approved` annotations (or explicit `clear: true`) bound to the active
    /// owner observation session.
    pub async fn display_collaboration_annotation(
        &self,
        connections: &SharedConnectionMap,
        owner_user_id: &str,
        observation_id: &str,
        review_status: FrameReviewStatus,
        payload: DisplayCollaborationAnnotationPayload,
    ) -> Result<CollaborationAnnotationDisplayedPayload, DesktopAssistanceError> {
        if !self
            .delivery_control
            .allows_annotation_relay(review_status, payload.clear)
        {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::AI_CONTENT_BLOCKED,
                "only approved annotations may be relayed to device",
            ));
        }
        let device_id = {
            let now = now_unix_ms();
            let state = self.state.lock().unwrap();
            let obs = state.observations.get(observation_id).ok_or_else(|| {
                DesktopAssistanceError::new(
                    DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                    "observation not found",
                )
            })?;
            if obs.owner_user_id != owner_user_id
                || payload.owner_user_id != owner_user_id
                || obs.controller_connection_id != payload.controller_connection_id
                || obs.connection_epoch != payload.connection_epoch
            {
                return Err(DesktopAssistanceError::new(
                    DeskErrorCode::PERMISSION_ERROR,
                    "annotation ownership mismatch",
                ));
            }
            if obs.status != DesktopAssistanceStatus::Active
                || now >= obs.expires_at_unix_ms
                || now >= obs.lease_expires_at_unix_ms
            {
                return Err(DesktopAssistanceError::new(
                    DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                    "observation is no longer active",
                ));
            }
            if obs
                .video_source_key
                .as_deref()
                .is_some_and(|expected| expected != payload.video_source_key)
                || obs.source_generation != payload.source_generation
            {
                return Ok(CollaborationAnnotationDisplayedPayload {
                    applied: false,
                    reason: Some(CollaborationAnnotationDenyReason::VideoSourceChanged),
                });
            }
            obs.device_id.clone()
        };

        let target = connections
            .read()
            .await
            .current_oss_server(&device_id)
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
            .pending_annotations
            .register(request_id.clone(), device_conn_id);
        let frame = SignalingModel::new(
            &request_id,
            SignalingType::DisplayCollaborationAnnotation,
            None,
            None,
            Some(serde_json::to_value(payload).map_err(|e| {
                DesktopAssistanceError::new(DeskErrorCode::SYSTEM_ERROR, e.to_string())
            })?),
            None,
        );
        if let Err(err) = target.send_response(None, &frame).await {
            self.pending_annotations.remove(&request_id);
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::REMOTE_DESK_OFFLINE,
                format!("failed to send collaboration annotation: {err}"),
            ));
        }
        match tokio::time::timeout(ANNOTATION_TIMEOUT, rx).await {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(_)) | Err(_) => {
                self.pending_annotations.remove(&request_id);
                Err(DesktopAssistanceError::new(
                    DeskErrorCode::TIMEOUT,
                    "collaboration annotation display timed out",
                ))
            }
        }
    }

    pub fn revoke_from_device(
        &self,
        device_id: &str,
        payload: &DesktopObservationStateChangedPayload,
    ) -> Vec<(String, String)> {
        let mut state = self.state.lock().unwrap();
        let mut targets = Vec::new();
        let DesktopObservationStateChangedPayload {
            controller_connection_id,
            connection_epoch,
            reason,
            revocation_generation,
            ..
        } = payload;
        let desktop = &mut state.desktop;
        for (source, (revision, paused)) in &mut desktop.controls {
            if source.0 != device_id
                || controller_connection_id
                    .as_ref()
                    .is_some_and(|c| c != &source.1)
                || connection_epoch.as_ref().is_some_and(|e| e != &source.2)
            {
                continue;
            }
            let latest = desktop.generations.entry(source.clone()).or_default();
            if *revocation_generation != 0 && *revocation_generation <= *latest {
                continue;
            }
            *latest = (*latest).max(*revocation_generation);
            if matches!(
                reason,
                DesktopObservationRevokeReason::SessionClosed
                    | DesktopObservationRevokeReason::SecureDesktopActive
                    | DesktopObservationRevokeReason::PolicyRevoked
            ) {
                *revision += 1;
                *paused = true;
            }
            targets.push((source.1.clone(), source.2.clone()));
        }
        let revoke_status = match payload.reason {
            DesktopObservationRevokeReason::SensitiveContentDetected => FrameReviewStatus::Blocked,
            _ => FrameReviewStatus::Expired,
        };
        let mut revoked_obs_ids = Vec::new();
        for obs in state.observations.values_mut() {
            if obs.device_id != device_id
                || (payload.revocation_generation != 0
                    && obs.source_generation >= payload.revocation_generation)
                || !matches!(
                    obs.status,
                    DesktopAssistanceStatus::Active | DesktopAssistanceStatus::Completed
                )
            {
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
            revoked_obs_ids.push(obs.observation_id.clone());
        }
        for obs_id in revoked_obs_ids {
            state.desktop.permits.remove(&obs_id);
            state
                .ephemeral_frames
                .purge_for_observation(&obs_id, revoke_status);
            state.tts_tickets.retain(|_, t| t.observation_id != obs_id);
        }
        targets
    }

    /// Stop and cancel all active/playing observations owned by a disconnected controller WS.
    pub fn revoke_for_controller_connection(&self, controller_connection_id: &str) {
        let mut state = self.state.lock().unwrap();
        state
            .desktop
            .generations
            .retain(|(_, c, _), _| c != controller_connection_id);
        let mut stopped_obs_ids = Vec::new();
        for obs in state.observations.values_mut() {
            if obs.controller_connection_id != controller_connection_id {
                continue;
            }
            if matches!(
                obs.status,
                DesktopAssistanceStatus::Active | DesktopAssistanceStatus::Completed
            ) {
                obs.status = DesktopAssistanceStatus::Stopped;
            }
            obs.cancel_active_calls();
            stopped_obs_ids.push(obs.observation_id.clone());
        }
        state
            .desktop
            .controls
            .retain(|(_, c, _), _| c != controller_connection_id);
        for obs_id in stopped_obs_ids {
            state.desktop.permits.remove(&obs_id);
            state
                .ephemeral_frames
                .purge_for_observation(&obs_id, FrameReviewStatus::Expired);
            state.tts_tickets.retain(|_, t| t.observation_id != obs_id);
        }
        state
            .collaboration_sessions
            .retain(|_, live| live.controller_connection_id != controller_connection_id);
    }

    pub async fn start(
        &self,
        owner_user_id: &str,
        connections: &SharedConnectionMap,
        model_cfg: &ModelProviderConfig,
        req: StartDesktopAssistanceRequest,
    ) -> Result<DesktopAssistanceSessionView, DesktopAssistanceError> {
        if model_cfg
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
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::DESKTOP_ASSISTANCE_UNAVAILABLE,
                "vision_model_not_configured",
            ));
        }
        if !model_cfg.supports_image_input {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::DESKTOP_ASSISTANCE_UNAVAILABLE,
                "vision_model_image_unsupported",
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
        let (prompt, consume_utterance_id) = {
            let state = self.state.lock().unwrap();
            if let Some(uid) = req.utterance_id.as_deref() {
                let u = peek_utterance(&state, owner_user_id, None, uid, now_unix_ms())?;
                (u.text.clone(), Some(uid.to_string()))
            } else {
                (
                    validate_prompt(&req.prompt).map_err(|e| {
                        DesktopAssistanceError::new(DeskErrorCode::INVALID_PARAMS, e)
                    })?,
                    None,
                )
            }
        };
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
        let mut state = self.state.lock().unwrap();
        prune_state(&mut state, now);

        // Attach to an existing live collaboration root for this controller+device, if any.
        let (root_conversation_id, source_generation) = state
            .collaboration_sessions
            .values_mut()
            .find(|live| {
                live.owner_user_id == owner_user_id
                    && live.device_id == req.device_id
                    && live.controller_connection_id == req.controller_connection_id
                    && live.connection_epoch == req.connection_epoch
            })
            .map(|live| {
                live.observation_id = Some(obs_id.clone());
                (
                    Some(live.root_conversation_id.clone()),
                    live.source_generation,
                )
            })
            .unwrap_or((None, verified.revocation_generation));

        let obs = ActiveObservation {
            observation_id: obs_id.clone(),
            owner_user_id: owner_user_id.to_string(),
            device_id: req.device_id,
            root_conversation_id,
            controller_connection_id: req.controller_connection_id,
            connection_epoch: req.connection_epoch,
            source_generation,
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
            approved_answers: HashMap::new(),
            last_answer_id: None,
            last_answer_text: None,
            last_answer_replays: 0,
            play_generation: 0,
            playback_revoked: false,
            playback_intervals: Vec::new(),
            active_tts_cancel: None,
            active_playback_id: None,
            active_asr_cancels: Vec::new(),
        };
        let view = obs.view();
        state.observations.insert(obs_id, obs);
        if let Some(uid) = consume_utterance_id.as_deref() {
            state.utterances.remove(uid);
        }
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
                let obs_id = obs.observation_id.clone();
                state
                    .ephemeral_frames
                    .purge_for_observation(&obs_id, FrameReviewStatus::Expired);
                state.tts_tickets.retain(|_, t| t.observation_id != obs_id);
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
        let (obs_id, status) = {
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
            (obs.observation_id.clone(), obs.status)
        };
        state
            .ephemeral_frames
            .purge_for_observation(&obs_id, FrameReviewStatus::Expired);
        state.tts_tickets.retain(|_, t| t.observation_id != obs_id);
        for live in state.collaboration_sessions.values_mut() {
            if live.observation_id.as_deref() == Some(obs_id.as_str()) {
                live.observation_id = None;
                live.pending_auto_request_ids.clear();
            }
        }
        Ok(StopDesktopAssistanceResponse {
            observation_id: obs_id,
            status,
        })
    }

    /// Evolved `POST /desktop-assistance/frame` intake: validates the JPEG frame,
    /// checks collaboration binding (`Admit` checkpoint), `CollaborationInputKind`
    /// separation (`H4`), and optional focus region, then stores a bounded
    /// ephemeral frame reference (TTL = observation lease). The legacy tool-less
    /// visual chat prompt and `handoff_proposal` driver are retired.
    pub async fn submit_frame(
        &self,
        owner_user_id: &str,
        connections: &SharedConnectionMap,
        model_cfg: &ModelProviderConfig,
        speech_cfg: &SpeechGatewayConfig,
        req: SubmitDesktopAssistanceFrameRequest,
        validated: ValidatedJpegFrame,
    ) -> Result<SubmitDesktopAssistanceFrameResponse, DesktopAssistanceError> {
        if !model_cfg.supports_image_input {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::AI_MODEL_IMAGE_INPUT_UNSUPPORTED,
                "vision_model_image_unsupported",
            ));
        }
        if req.request_id.trim().is_empty() {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::INVALID_PARAMS,
                "missing request_id",
            ));
        }
        if let Some(region) = req.user_focus_region {
            region
                .validate()
                .map_err(|e| DesktopAssistanceError::new(DeskErrorCode::INVALID_PARAMS, e))?;
        }

        let (
            device_id,
            controller_id,
            epoch,
            expected_source_key,
            effective_prompt,
            root_conversation_id,
            execution_scope,
            mode_revision,
        ) = {
            let now = now_unix_ms();
            let mut state = self.state.lock().unwrap();
            let peeked_utterance_text = req
                .utterance_id
                .as_deref()
                .map(|id| {
                    peek_utterance(&state, owner_user_id, Some(&req.observation_id), id, now)
                        .map(|u| u.text.clone())
                })
                .transpose()?;
            let (obs_root, obs_device_id, obs_ctrl_id, obs_epoch, obs_src_key, next_prompt) = {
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
                if now >= obs.lease_expires_at_unix_ms
                    && obs.status == DesktopAssistanceStatus::Active
                {
                    obs.status = DesktopAssistanceStatus::Expired;
                    obs.cancel_active_calls();
                }
                if let Err(reason) = can_submit_frame(FrameAdmissionCheck {
                    status: obs.status,
                    trigger: req.trigger,
                    now_unix_ms: now,
                    expires_at_unix_ms: obs.expires_at_unix_ms,
                    lease_expires_at_unix_ms: obs.lease_expires_at_unix_ms,
                    remaining_images: obs.remaining_images,
                    last_frame_at_unix_ms: obs.last_frame_at_unix_ms,
                    min_interval_secs: DEFAULT_MIN_IMAGE_INTERVAL_SECS,
                    in_flight: false,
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
                let next_prompt = if let Some(text) = peeked_utterance_text {
                    text
                } else if let Some(override_text) = req.prompt_override.as_deref() {
                    validate_prompt(override_text).map_err(|e| {
                        DesktopAssistanceError::new(DeskErrorCode::INVALID_PARAMS, e)
                    })?
                } else {
                    obs.prompt.clone()
                };
                (
                    obs.root_conversation_id.clone(),
                    obs.device_id.clone(),
                    obs.controller_connection_id.clone(),
                    obs.connection_epoch.clone(),
                    obs.video_source_key.clone(),
                    next_prompt,
                )
            };

            let (execution_scope, mode_revision) = if let Some(root_id) = obs_root.as_deref() {
                let live = state
                    .collaboration_sessions
                    .get_mut(root_id)
                    .ok_or_else(|| {
                        DesktopAssistanceError::new(
                            DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                            "collaboration session binding missing (expired or host restarted)",
                        )
                    })?;
                live.record_request_admitted(&req.request_id, req.input_kind, req.input_version)?;
                let binding = live.binding(&req.request_id)?;
                collaboration::enforce_checkpoint(
                    CollaborationBindingCheckpoint::Admit,
                    &binding,
                    &binding,
                    None,
                    None,
                    now,
                )?;
                (Some(live.execution_scope), Some(live.mode_revision))
            } else {
                (None, None)
            };

            if let Some(uid) = req.utterance_id.as_deref() {
                state.utterances.remove(uid);
            }
            (
                obs_device_id,
                obs_ctrl_id,
                obs_epoch,
                obs_src_key,
                next_prompt,
                obs_root,
                execution_scope,
                mode_revision,
            )
        };

        let verified = self
            .verify_device(connections, &device_id, &controller_id, &epoch)
            .await?;
        if !verified.allowed {
            self.revoke_from_device(
                &device_id,
                &DesktopObservationStateChangedPayload {
                    revocation_generation: 0,
                    controller_connection_id: Some(controller_id.clone()),
                    connection_epoch: Some(epoch.clone()),
                    reason: DesktopObservationRevokeReason::PolicyRevoked,
                    ai_agent_revision: verified.ai_agent_revision,
                    computer_use_revision: verified.computer_use_revision,
                },
            );
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::DESKTOP_ASSISTANCE_UNAVAILABLE,
                format_deny_reason(verified.reason),
            ));
        }
        if let (Some(expected_src), Some(actual_src)) = (
            expected_source_key.as_deref(),
            verified.video_source_key.as_deref(),
        ) && expected_src != actual_src
        {
            self.revoke_from_device(
                &device_id,
                &DesktopObservationStateChangedPayload {
                    revocation_generation: 0,
                    controller_connection_id: Some(controller_id.clone()),
                    connection_epoch: Some(epoch.clone()),
                    reason: DesktopObservationRevokeReason::VideoSourceChanged,
                    ai_agent_revision: verified.ai_agent_revision,
                    computer_use_revision: verified.computer_use_revision,
                },
            );
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                "video source changed",
            ));
        }

        let mut state = self.state.lock().unwrap();
        let now = now_unix_ms();
        let single = state.desktop.permits.contains_key(&req.observation_id);
        if single
            && !state
                .observations
                .get(&req.observation_id)
                .is_some_and(|o| {
                    o.source_generation == verified.revocation_generation
                        && o.video_source_key == verified.video_source_key
                })
        {
            return Err(input::conflict());
        }
        let (
            frame_expires_at,
            obs_expires_at,
            remaining_images,
            completed,
            play_generation,
            input_version,
            video_source_key,
        ) = {
            let Some(obs) = state.observations.get_mut(&req.observation_id) else {
                return Err(DesktopAssistanceError::new(
                    DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                    "observation not found",
                ));
            };
            if obs.status != DesktopAssistanceStatus::Active
                || now >= obs.expires_at_unix_ms
                || now >= obs.lease_expires_at_unix_ms
            {
                obs.status = DesktopAssistanceStatus::Expired;
                obs.cancel_active_calls();
                return Err(DesktopAssistanceError::new(
                    DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                    "observation invalidated before frame store",
                ));
            }
            if obs.remaining_images == 0 {
                return Err(DesktopAssistanceError::new(
                    DeskErrorCode::DESKTOP_ASSISTANCE_RATE_LIMITED,
                    "image_quota_exhausted",
                ));
            }
            obs.remaining_images = obs.remaining_images.saturating_sub(1);
            obs.frame_seq = req.frame_seq;
            obs.input_version = req.input_version.max(obs.input_version);
            obs.last_frame_at_unix_ms = Some(now);
            obs.prompt = effective_prompt;
            if !single
                && matches!(
                    req.input_kind,
                    CollaborationInputKind::OwnerNewRequest | CollaborationInputKind::OwnerFollowUp
                )
            {
                obs.extend_active_window(now);
            }
            obs.status = next_status_after_frame(obs.mode, obs.remaining_images);
            obs.play_generation = obs.play_generation.saturating_add(1);
            (
                obs.expires_at_unix_ms,
                obs.expires_at_unix_ms,
                obs.remaining_images,
                obs.status != DesktopAssistanceStatus::Active,
                obs.play_generation,
                obs.input_version,
                obs.video_source_key.clone(),
            )
        };

        let frame_ref = EphemeralCollaborationFrameRef {
            frame_ref_id: format!("ef-{}", uuid::Uuid::new_v4()),
            observation_id: req.observation_id.clone(),
            frame_seq: req.frame_seq,
            width: validated.width,
            height: validated.height,
            video_source_key,
            expires_at_unix_ms: frame_expires_at,
            request_id: req.request_id.clone(),
        };
        let initial_status = self.delivery_control.initial_frame_status();
        state.ephemeral_frames.insert(
            EphemeralFrameEntry {
                frame_ref: frame_ref.clone(),
                owner_user_id: owner_user_id.to_string(),
                mode_revision: mode_revision.unwrap_or(1),
                review_status: initial_status,
                claimed: false,
                bytes: validated.bytes,
                data_url: validated.data_url,
            },
            now,
        )?;
        let tts_available = speech_cfg.public_view().tts_available;
        Ok(SubmitDesktopAssistanceFrameResponse {
            observation_id: req.observation_id,
            request_id: req.request_id,
            input_kind: req.input_kind,
            frame_ref,
            input_version,
            remaining_images,
            completed,
            tts_available,
            play_generation,
            root_conversation_id,
            execution_scope,
            mode_revision,
            expires_at_unix_ms: Some(obs_expires_at),
        })
    }

    pub fn begin_asr_for_obs(
        &self,
        owner_user_id: &str,
        observation_id: &str,
    ) -> Result<CancellationToken, DesktopAssistanceError> {
        let now = now_unix_ms();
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
        if obs.status != DesktopAssistanceStatus::Active
            || now >= obs.expires_at_unix_ms
            || now >= obs.lease_expires_at_unix_ms
        {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                "observation is no longer active",
            ));
        }
        obs.active_asr_cancels.retain(|t| !t.is_cancelled());
        let token = CancellationToken::new();
        obs.active_asr_cancels.push(token.clone());
        Ok(token)
    }

    pub fn store_utterance(
        &self,
        owner_user_id: &str,
        observation_id: Option<String>,
        text: String,
        duration_ms: u64,
    ) -> DesktopAssistanceUtteranceResponse {
        let now = now_unix_ms();
        let start_ms = now.saturating_sub(i64::try_from(duration_ms).unwrap_or(0));
        self.store_utterance_with_window(
            owner_user_id,
            observation_id,
            text,
            duration_ms,
            start_ms,
            now,
        )
    }

    pub fn store_utterance_with_window(
        &self,
        owner_user_id: &str,
        observation_id: Option<String>,
        text: String,
        duration_ms: u64,
        utterance_start_ms: i64,
        utterance_end_ms: i64,
    ) -> DesktopAssistanceUtteranceResponse {
        let now = now_unix_ms();
        let mut state = self.state.lock().unwrap();
        prune_state(&mut state, now);
        let (active_tts_text, intervals, playback_revoked) = observation_id
            .as_deref()
            .and_then(|id| state.observations.get(id))
            .filter(|o| o.owner_user_id == owner_user_id)
            .map(|o| {
                (
                    o.last_answer_text.clone(),
                    o.playback_intervals.clone(),
                    o.playback_revoked,
                )
            })
            .unwrap_or((None, Vec::new(), false));
        let assessment: UtteranceAutoSubmitAssessment = assess_utterance_auto_submit(
            &text,
            active_tts_text.as_deref(),
            utterance_start_ms,
            utterance_end_ms,
            &intervals,
            playback_revoked,
            DEFAULT_PLAYBACK_OVERLAP_MARGIN_MS,
        );
        let empty = text.trim().is_empty();
        let utterance_id = uuid::Uuid::new_v4().to_string();
        state.utterances.insert(
            utterance_id.clone(),
            StoredUtterance {
                owner_user_id: owner_user_id.to_string(),
                observation_id,
                text: text.clone(),
                allow_auto_submit: assessment.allow_auto_submit,
                expires_at_unix_ms: now + UTTERANCE_TTL_MS,
            },
        );
        DesktopAssistanceUtteranceResponse {
            utterance_id,
            text,
            duration_ms,
            empty,
            suspected_echo: assessment.suspected_echo,
            allow_auto_submit: assessment.allow_auto_submit,
        }
    }

    /// Issue a bounded single-use TTS WS ticket after verifying ownership and
    /// revocation status (`P1-2`).
    pub fn issue_tts_ticket(
        &self,
        owner_user_id: &str,
        req: &IssueDesktopAssistanceTtsTicketRequest,
    ) -> Result<IssueDesktopAssistanceTtsTicketResponse, DesktopAssistanceError> {
        let now = now_unix_ms();
        let mut state = self.state.lock().unwrap();
        prune_state(&mut state, now);
        let obs = state.observations.get(&req.observation_id).ok_or_else(|| {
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
            DesktopAssistanceStatus::Stopped
                | DesktopAssistanceStatus::Revoked
                | DesktopAssistanceStatus::Expired
        ) || now >= obs.expires_at_unix_ms
            || now >= obs.lease_expires_at_unix_ms
            || obs.playback_revoked
        {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                "observation stopped, revoked, or expired",
            ));
        }
        if let Some(root) = obs.root_conversation_id.as_deref()
            && root != req.root_conversation_id
        {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::PERMISSION_ERROR,
                "tts ticket root_conversation_id mismatch",
            ));
        }
        let ticket = format!("ttst-{}", uuid::Uuid::new_v4());
        let expires_at_unix_ms = (now + TTS_TICKET_TTL_MS).min(obs.lease_expires_at_unix_ms);
        state.tts_tickets.insert(
            ticket.clone(),
            StoredTtsTicket {
                ticket: ticket.clone(),
                owner_user_id: owner_user_id.to_string(),
                observation_id: req.observation_id.clone(),
                root_conversation_id: req.root_conversation_id.clone(),
                turn_id: req.turn_id.clone(),
                message_id: req.message_id.clone(),
                play_generation: req.play_generation,
                expires_at_unix_ms,
            },
        );
        Ok(IssueDesktopAssistanceTtsTicketResponse {
            ticket,
            expires_at_unix_ms,
            observation_id: req.observation_id.clone(),
            play_generation: req.play_generation,
        })
    }

    /// Atomically consume a single-use TTS WS ticket and recheck observation revocation.
    pub fn consume_tts_ticket(
        &self,
        ticket: &str,
    ) -> Result<StoredTtsTicket, DesktopAssistanceError> {
        let now = now_unix_ms();
        let mut state = self.state.lock().unwrap();
        let Some(stored) = state.tts_tickets.remove(ticket) else {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::PERMISSION_ERROR,
                "invalid or already consumed tts ticket",
            ));
        };
        if now >= stored.expires_at_unix_ms {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                "tts ticket expired",
            ));
        }
        let Some(obs) = state.observations.get(&stored.observation_id) else {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                "observation no longer exists",
            ));
        };
        if matches!(
            obs.status,
            DesktopAssistanceStatus::Stopped
                | DesktopAssistanceStatus::Revoked
                | DesktopAssistanceStatus::Expired
        ) || now >= obs.expires_at_unix_ms
            || now >= obs.lease_expires_at_unix_ms
            || obs.playback_revoked
            || obs.owner_user_id != stored.owner_user_id
        {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::DESKTOP_ASSISTANCE_SESSION_EXPIRED,
                "observation revoked or expired",
            ));
        }
        Ok(stored)
    }

    pub fn lookup_tts_text(
        &self,
        owner_user_id: &str,
        observation_id: &str,
        answer_id: &str,
        playback_id: &str,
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
        if obs.last_answer_id.as_deref() == Some(answer_id)
            && obs.last_answer_replays >= MAX_TTS_REPLAYS_PER_ANSWER
        {
            return Err(DesktopAssistanceError::new(
                DeskErrorCode::DESKTOP_ASSISTANCE_RATE_LIMITED,
                "TTS replay limit reached for this answer",
            ));
        }
        if obs.last_answer_id.as_deref() == Some(answer_id) {
            obs.last_answer_replays = obs.last_answer_replays.saturating_add(1);
        }
        if let Some((_, prev)) = obs.active_tts_cancel.take() {
            prev.cancel();
        }
        let cancel = CancellationToken::new();
        obs.active_playback_id = Some(playback_id.to_string());
        obs.active_tts_cancel = Some((play_generation, cancel.clone()));
        obs.playback_revoked = false;
        obs.record_playback_interval(PlaybackInterval {
            play_generation,
            start_ms: now,
            end_ms: now - 1, // open interval until cleared/drained
            paused: false,
        });
        Ok((text, cancel))
    }

    pub fn clear_tts_playback(
        &self,
        owner_user_id: &str,
        observation_id: &str,
        playback_id: &str,
        play_generation: u64,
    ) {
        let now = now_unix_ms();
        let mut state = self.state.lock().unwrap();
        if let Some(obs) = state.observations.get_mut(observation_id)
            && obs.owner_user_id == owner_user_id
            && obs.active_playback_id.as_deref() == Some(playback_id)
            && obs
                .active_tts_cancel
                .as_ref()
                .is_some_and(|(gen_id, _)| *gen_id == play_generation)
        {
            obs.active_playback_id = None;
            obs.active_tts_cancel = None;
            if let Some(interval) = obs
                .playback_intervals
                .iter_mut()
                .rev()
                .find(|i| i.play_generation == play_generation && i.end_ms < i.start_ms)
            {
                interval.end_ms = now;
            }
        }
    }

    pub fn cancel_tts(
        &self,
        owner_user_id: &str,
        req: &CancelDesktopAssistanceTtsRequest,
    ) -> Result<CancelDesktopAssistanceTtsResponse, DesktopAssistanceError> {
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
            obs.active_playback_id = None;
            if let Some(interval) = obs
                .playback_intervals
                .iter_mut()
                .rev()
                .find(|i| i.play_generation == req.play_generation && i.end_ms < i.start_ms)
            {
                interval.end_ms = now;
            }
            true
        } else {
            false
        };
        Ok(CancelDesktopAssistanceTtsResponse { cancelled })
    }
}

fn peek_utterance<'a>(
    state: &'a State,
    owner_user_id: &str,
    observation_id: Option<&str>,
    utterance_id: &str,
    now: i64,
) -> Result<&'a StoredUtterance, DesktopAssistanceError> {
    let Some(u) = state.utterances.get(utterance_id) else {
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

fn take_utterance(
    state: &mut State,
    owner_user_id: &str,
    observation_id: Option<&str>,
    utterance_id: &str,
    now: i64,
) -> Result<StoredUtterance, DesktopAssistanceError> {
    peek_utterance(state, owner_user_id, observation_id, utterance_id, now)?;
    Ok(state.utterances.remove(utterance_id).unwrap())
}

fn format_deny_reason(reason: Option<DesktopObservationDenyReason>) -> String {
    match reason {
        Some(r) => format!("device denied observation: {r:?}"),
        None => "device denied observation".to_string(),
    }
}

/// Signal observer forwarding device `DesktopObservationVerified`,
/// `DesktopObservationStateChanged`, and `CollaborationAnnotationDisplayed`
/// frames into [`OssDesktopAssistanceService`].
pub struct SignalDesktopObservationObserver {
    connections: Arc<SharedConnectionMap>,
    service: OssDesktopAssistanceService,
}

impl SignalDesktopObservationObserver {
    pub fn new(
        service: OssDesktopAssistanceService,
        connections: Arc<SharedConnectionMap>,
    ) -> Self {
        Self {
            service,
            connections,
        }
    }
}

impl DesktopObservationObserver for SignalDesktopObservationObserver {
    fn on_desktop_actions_interrupted<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let Ok(p)=model.get_data::<desk_agent_protocol::desktop_assistance::DesktopActionsInterruptedPayload>() else{return};
            let mut pending = self.service.interrupts.lock().unwrap();
            if pending
                .get(&model.request_id)
                .is_some_and(|(id, _)| id == &source.model.connection_id)
                && let Some((_, tx)) = pending.remove(&model.request_id)
            {
                let _ = tx.send(p.applied);
            }
        })
    }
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
            let recipients = {
                let registry = self.connections.read().await;
                if registry
                    .current_oss_server(device_id)
                    .is_none_or(|c| c.model.connection_id != source.model.connection_id)
                {
                    return;
                }
                self.service
                    .revoke_from_device(device_id, &payload)
                    .into_iter()
                    .filter_map(|(id, epoch)| {
                        registry.get(&id).cloned().map(|conn| (conn, id, epoch))
                    })
                    .collect::<Vec<_>>()
            };
            for (target, id, epoch) in recipients {
                if matches!(
                    payload.reason,
                    DesktopObservationRevokeReason::SessionClosed
                        | DesktopObservationRevokeReason::SecureDesktopActive
                        | DesktopObservationRevokeReason::PolicyRevoked
                ) {
                    let source = (device_id.to_owned(), id.clone(), epoch.clone());
                    if let Err(err) = self
                        .service
                        .close_invalid_waits(crate::db::get_db(), &source)
                        .await
                    {
                        log::warn!("could not close revoked desktop wait: {err:?}");
                    }
                }
                let mut notice = payload.clone();
                notice.controller_connection_id = Some(id);
                notice.connection_epoch = Some(epoch);
                let msg = SignalingModel::new(
                    &uuid::Uuid::new_v4().to_string(),
                    SignalingType::DesktopObservationStateChanged,
                    None,
                    None,
                    serde_json::to_value(notice).ok(),
                    None,
                );
                let _ = target.send_response(None, &msg).await;
            }
        })
    }

    fn on_collaboration_annotation_displayed<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let Ok(payload) = model.get_data::<CollaborationAnnotationDisplayedPayload>() else {
                return;
            };
            let _ = self.service.pending_annotations.complete(
                &model.request_id,
                &source.model.connection_id,
                payload,
            );
        })
    }
}

#[cfg(test)]
mod tests;

mod input;
pub(crate) use input::close_desktop_wait;
