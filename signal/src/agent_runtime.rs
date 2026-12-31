//! Shared OSS Signal runtime helpers for AI Agent work.
//!
//! This module intentionally contains no Diagnose product loop or signaling
//! contract. It owns only model metering and the bounded, tool-free follow-up
//! used after a durable background execution completes.

use crate::config::connection::DatabaseConnection;
use actix_web::web;
use desk_agent_protocol::{AgentError, AgentErrorKind};
use desk_diagnose_core::agent_loop::{LoopDeps, LoopOutcome, resume_agent_turn};
use desk_diagnose_core::agentic_prompt::build_agentic_system_message;
use desk_diagnose_core::seam::{
    ClaimTurnParams, HeartbeatGuard, LeaseHeartbeat, ModelRequest, ModelSeam, SessionSeam,
    ToolRunOutput, ToolSeam, TurnSink,
};
use desk_diagnose_core::session::{
    AgentSessionSurface, PersistedAgentSession, TriggerOrigin, WorkKind,
};
use desk_signal_facade::model::{
    auth_context::AuthKind, connection::SharedConnectionMap, signal::RemoteDeskTypeEnum,
};
use desk_utils::error::DeskErrorCode;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use sha2::{Digest, Sha256};

use crate::model_dial::SignalModelSeam;
use crate::model_provider;

const HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

pub(crate) struct SignalStoreHeartbeat {
    pub(crate) cancel: tokio_util::sync::CancellationToken,
    pub(crate) store: crate::agent_session_store::SignalAgentSessionStore,
}

impl LeaseHeartbeat for SignalStoreHeartbeat {
    fn is_healthy(&self) -> bool {
        !self.cancel.is_cancelled()
    }
    fn start(&self, conversation_id: String, lease_token: u64) -> Box<dyn HeartbeatGuard> {
        let store = Box::new(self.store.clone());
        let cancel = self.cancel.clone();
        let handle = actix_web::rt::spawn(async move {
            let error = desk_signal_facade::service::lease_heartbeat::renew_until_lost(
                HEARTBEAT_INTERVAL,
                std::time::Duration::from_secs(crate::agent_session_store::LEASE_TTL_SECS as u64),
                || async {
                    store
                        .heartbeat(
                            &conversation_id,
                            lease_token,
                            &desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
                        )
                        .await
                },
            )
            .await;
            log::warn!(
                "[agent-lease] renewal stopped: conversation_id={conversation_id}, kind={:?}",
                error.kind
            );
            cancel.cancel();
        });
        Box::new(SignalHeartbeatGuard(handle))
    }
}

struct SignalHeartbeatGuard(actix_web::rt::task::JoinHandle<()>);
impl HeartbeatGuard for SignalHeartbeatGuard {}
impl Drop for SignalHeartbeatGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl SignalStoreHeartbeat {
    fn completion_model(
        &self,
        config: &model_provider::ModelProviderConfig,
        db: DatabaseConnection,
    ) -> Result<SignalModelSeam, AgentError> {
        Ok(SignalModelSeam::from_config(config)?
            .with_context_db(db)
            .with_cancellation(self.cancel.clone()))
    }
}

fn transport_error(message: impl Into<String>) -> AgentError {
    AgentError {
        kind: AgentErrorKind::TransportError,
        message: message.into(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

pub(crate) fn record_metered(
    context: Option<&desk_diagnose_core::model_observability::ObservationContext>,
) {
    if let Some(context) = context {
        context.metered(jiff::Timestamp::now().as_millisecond());
    }
}

struct MeteredSignalModel {
    inner: SignalModelSeam,
}

#[async_trait::async_trait(?Send)]
impl ModelSeam for MeteredSignalModel {
    fn native_batch_tokens(&self, request: &ModelRequest) -> Option<usize> {
        self.inner.native_batch_tokens(request)
    }

    fn prepare_request(
        &self,
        request: &ModelRequest,
    ) -> Result<Option<desk_diagnose_core::model_preparation::ModelRequestPreparation>, AgentError>
    {
        self.inner.prepare_request(request)
    }
    fn context_planning_options(
        &self,
    ) -> desk_diagnose_core::model_context::ContextPlanningOptions {
        self.inner.context_planning_options()
    }

    fn model_output_token_limit(&self, request: &ModelRequest) -> Result<i64, AgentError> {
        self.inner.model_output_token_limit(request)
    }
    fn model_input_token_upper_bound(
        &self,
        request: &ModelRequest,
    ) -> Result<Option<u64>, AgentError> {
        self.inner.model_input_token_upper_bound(request)
    }

    fn observation_context(
        &self,
        use_case: desk_diagnose_core::model_profile::ModelUseCase,
        origin: desk_diagnose_core::model_observability::Origin,
    ) -> Option<desk_diagnose_core::model_observability::ObservationContext> {
        self.inner.observation_context(use_case, origin)
    }
    fn submit_deferred_observation(
        &self,
        _session: &desk_diagnose_core::session::PersistedAgentSession,
        event: desk_diagnose_core::model_observability::ObservationEvent,
    ) {
        crate::model_metrics::runtime::submit(event);
    }
    fn context_compression_provenance(
        &self,
        turn_id: &str,
        created_at: &str,
    ) -> Result<desk_diagnose_core::model_context::CompressorProvenanceV1, AgentError> {
        self.inner
            .context_compression_provenance(turn_id, created_at)
    }
    async fn context_policy(
        &self,
        requirements: desk_diagnose_core::model_capability::ModelRequirements,
    ) -> Result<desk_diagnose_core::model_context::PinnedContextPolicy, AgentError> {
        self.inner.context_policy(requirements).await
    }

    fn collects_projection_metrics(&self) -> bool {
        log::log_enabled!(log::Level::Debug)
    }

    fn on_model_request_projected(
        &self,
        metrics: desk_diagnose_core::seam::ModelRequestProjectionMetrics,
    ) {
        log::debug!(
            "[ai-agent] completion projection static_bytes={} runtime_bytes={} definition_revision={} messages={} message_json_bytes={} tools={} tool_json_bytes={} conversation_messages={} session_snapshot_bytes={}",
            metrics.static_instruction_bytes,
            metrics.runtime_context_bytes,
            metrics.definition_revision,
            metrics.message_count,
            metrics.message_json_bytes,
            metrics.advertised_tool_count,
            metrics.advertised_tool_json_bytes,
            metrics.conversation_message_count,
            metrics.session_snapshot_json_bytes,
        );
    }

    async fn call(
        &self,
        request: ModelRequest,
        sink: &mut dyn TurnSink,
    ) -> Result<desk_diagnose_core::chat::ModelTurn, AgentError> {
        let mut request = request;
        if request.observation.is_none() {
            request.observation = self.observation_context(
                request.use_case,
                desk_diagnose_core::model_observability::Origin::WorkCompletion,
            );
        }
        let observation = request.observation.clone();
        let ingress = desk_diagnose_core::model_input::lenient::AgentTurnIngress::capture(&request);
        let mut turn = self.inner.call(request, sink).await?;
        if let Some(ingress) = ingress {
            ingress.apply(&mut turn);
        }
        record_metered(observation.as_ref());
        Ok(turn)
    }
}

struct CompletionOnlyTools;

fn export_denied() -> AgentError {
    AgentError {
        kind: AgentErrorKind::PermissionDenied,
        message: "The completed result is saved, but its original model export authorization is no longer available.".into(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

struct CompletionModel {
    command_completion: bool,
    inner: crate::agent_model::MeteredModel,
    run_id: String,
    actor_id: String,
    device_id: String,
    event_id: String,
    export: crate::capability_grant_store::computer_export::ComputerExportContext,
}

#[async_trait::async_trait(?Send)]
impl ModelSeam for CompletionModel {
    fn prepare_request(
        &self,
        request: &ModelRequest,
    ) -> Result<Option<desk_diagnose_core::model_preparation::ModelRequestPreparation>, AgentError>
    {
        self.inner.prepare_request(request)
    }
    fn context_planning_options(
        &self,
    ) -> desk_diagnose_core::model_context::ContextPlanningOptions {
        self.inner.context_planning_options()
    }

    fn model_output_token_limit(&self, request: &ModelRequest) -> Result<i64, AgentError> {
        self.inner.model_output_token_limit(request)
    }
    fn model_input_token_upper_bound(
        &self,
        request: &ModelRequest,
    ) -> Result<Option<u64>, AgentError> {
        self.inner.model_input_token_upper_bound(request)
    }

    fn observation_context(
        &self,
        use_case: desk_diagnose_core::model_profile::ModelUseCase,
        origin: desk_diagnose_core::model_observability::Origin,
    ) -> Option<desk_diagnose_core::model_observability::ObservationContext> {
        self.inner.observation_context(use_case, origin)
    }
    fn submit_deferred_observation(
        &self,
        _session: &desk_diagnose_core::session::PersistedAgentSession,
        event: desk_diagnose_core::model_observability::ObservationEvent,
    ) {
        crate::model_metrics::runtime::submit(event);
    }

    fn context_compression_provenance(
        &self,
        turn_id: &str,
        created_at: &str,
    ) -> Result<desk_diagnose_core::model_context::CompressorProvenanceV1, AgentError> {
        self.inner
            .context_compression_provenance(turn_id, created_at)
    }
    fn command_completion_event_id(&self) -> Option<&str> {
        self.command_completion.then_some(self.event_id.as_str())
    }

    fn model_egress_policy(
        &self,
    ) -> Result<Option<desk_diagnose_core::model_egress::ModelEgressPolicy>, AgentError> {
        self.inner.model_egress_policy()
    }

    async fn context_policy(
        &self,
        requirements: desk_diagnose_core::model_capability::ModelRequirements,
    ) -> Result<desk_diagnose_core::model_context::PinnedContextPolicy, AgentError> {
        self.inner.context_policy(requirements).await
    }

    fn on_context_compression_format_issue(
        &self,
        generation: u32,
        attempt: u32,
        issue: desk_diagnose_core::model_context::SummaryFormatIssue,
        output_bytes: usize,
        had_code_fence: bool,
        detail: &str,
    ) {
        self.inner.on_context_compression_format_issue(
            generation,
            attempt,
            issue,
            output_bytes,
            had_code_fence,
            detail,
        );
    }

    fn collects_projection_metrics(&self) -> bool {
        self.inner.collects_projection_metrics()
    }

    fn on_model_request_projected(
        &self,
        metrics: desk_diagnose_core::seam::ModelRequestProjectionMetrics,
    ) {
        self.inner.on_model_request_projected(metrics);
    }

    async fn call(
        &self,
        request: ModelRequest,
        sink: &mut dyn TurnSink,
    ) -> Result<desk_diagnose_core::chat::ModelTurn, AgentError> {
        // The initial context was loaded before claiming the turn. Recheck it
        // immediately before every model call so newer input or a detach cannot
        // reuse the old result's export selection through the claim race.
        use crate::entity::agent_session;
        let row = agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq(&self.run_id))
            .filter(agent_session::Column::ActorId.eq(&self.actor_id))
            .filter(agent_session::Column::DeviceId.eq(&self.device_id))
            .one(&self.inner.db)
            .await
            .map_err(|_| export_denied())?
            .ok_or_else(export_denied)?;
        let session =
            PersistedAgentSession::decode_json(&row.state_json).map_err(|_| export_denied())?;
        if session.version != row.version {
            return Err(export_denied());
        }
        let current_config = model_provider::load(&self.inner.db)
            .await
            .map_err(|_| export_denied())?;
        if current_config
            .destination_identity()
            .map_err(|_| export_denied())?
            != self.inner.destination
        {
            return Err(export_denied());
        }
        let export =
            crate::capability_grant_store::SignalCapabilityGrantStore::new(self.inner.db.clone())
                .completion_export(&session, &self.event_id, &self.inner.destination)
                .await
                .map_err(|_| export_denied())?;
        if export != self.export {
            return Err(export_denied());
        }
        if !crate::agent_subagent_store::check_child_action_on(&self.inner.db, &session)
            .await
            .map_err(|_| export_denied())?
        {
            return Err(export_denied());
        }
        let request =
            if session.pending_auto_triggers.iter().any(|trigger| {
                trigger.event_id == self.event_id && trigger.kind == WorkKind::AgentExec
            }) {
                desk_diagnose_core::command_completion::project_request(
                    request,
                    &session,
                    &self.event_id,
                )?
            } else {
                request
            };
        let request = self
            .inner
            .model_egress_policy()?
            .ok_or_else(export_denied)?
            .authorize_request(request)
            .map_err(|error| {
                log::warn!("[ai-agent] command completion model egress denied: {error}");
                error.agent_error()
            })?
            .request;
        // A historical replay/retention filter may omit the original tool
        // group. Never call that a reaction to a result the model cannot see.
        if !request
            .messages
            .iter()
            .any(|message| message.message_id == self.event_id)
        {
            return Err(export_denied());
        }
        self.inner.call(request, sink).await
    }
}

#[async_trait::async_trait(?Send)]
impl ToolSeam for CompletionOnlyTools {
    async fn run_read(
        &self,
        _call: &desk_diagnose_core::chat::ToolCall,
    ) -> Result<ToolRunOutput, AgentError> {
        Err(AgentError {
            kind: AgentErrorKind::UnsupportedCapability,
            message: "tools are not available in a completion follow-up".into(),
            retryable: false,
            safe_for_model: true,
            error_code: None,
        })
    }
}

struct DiscardTurnSink;

impl TurnSink for DiscardTurnSink {
    fn on_text_delta(&mut self, _delta: &str) {}
}

/// The host's connection map, registered at startup. The completion publishers
/// start from database initialization, before any connection map exists.
static CONTINUATION_CONNECTIONS: std::sync::OnceLock<web::Data<SharedConnectionMap>> =
    std::sync::OnceLock::new();

pub fn register_continuation_connections(connections: web::Data<SharedConnectionMap>) {
    let _ = CONTINUATION_CONNECTIONS.set(connections);
}

/// The one live target for this device whose readiness is current. Any other
/// state defers the continuation; the pending trigger stays durable meanwhile.
async fn continuation_target(connections: &SharedConnectionMap, device_id: &str) -> Option<String> {
    let map = connections.read().await;
    let mut targets = map.values().filter(|target| {
        target.auth_context.auth_kind == AuthKind::TokenAuth
            && target.auth_context.remote_desk_type == RemoteDeskTypeEnum::Server
            && target.client_id.as_deref() == Some(device_id)
    });
    let connection_id = targets.next()?.model.connection_id.clone();
    if targets.next().is_some() {
        return None;
    }
    crate::computer_use_readiness::global_computer_use_readiness_cache()
        .get_fresh(&connection_id, jiff::Timestamp::now())
        .map(|_| connection_id)
}

/// A completion follow-up runs under the configured per-turn limits, like an
/// interactive turn.
fn completion_turn_limits(config: &model_provider::ModelProviderConfig) -> (u32, u32) {
    (
        config.max_steps_per_turn,
        config.max_same_tool_calls_per_turn,
    )
}

/// Run one bounded model turn after a durable execution completion: a continuation
/// for the main agent's command, otherwise a tool-free interpretation.
pub fn resume_completion_turn(
    db: DatabaseConnection,
    session: PersistedAgentSession,
    work_kind: desk_diagnose_core::session::WorkKind,
    event_id: String,
) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<LoopOutcome, AgentError>>>> {
    desk_diagnose_core::future::boxed(move || {
        resume_completion_turn_inner(db, session, work_kind, event_id)
    })
}

async fn resume_completion_turn_inner(
    db: DatabaseConnection,
    session: PersistedAgentSession,
    work_kind: desk_diagnose_core::session::WorkKind,
    event_id: String,
) -> Result<LoopOutcome, AgentError> {
    if session.surface == AgentSessionSurface::AiAgent
        && !crate::ai_agent_gate::global_ai_agent_gate().is_enabled()
    {
        return Err(AgentError {
            kind: AgentErrorKind::UnsupportedCapability,
            message: "AI Agent is disabled on this device".into(),
            retryable: false,
            safe_for_model: true,
            error_code: Some(DeskErrorCode::FEATURE_UNAVAILABLE.code()),
        });
    }
    // A finished command continues the main agent's requirement through its
    // ordinary turn. Delegated children and native action results stay tool-free.
    if session.surface == AgentSessionSurface::AiAgent
        && session.agent_role.is_main()
        && work_kind == WorkKind::AgentExec
    {
        let Some(connections) = CONTINUATION_CONNECTIONS.get() else {
            return Ok(LoopOutcome::TurnBusy);
        };
        let target = if session.has_admitted_personal_input() {
            let pending = session
                .pending_auto_triggers
                .iter()
                .find(|pending| {
                    pending.event_id == event_id
                        && pending.kind == WorkKind::AgentExec
                        && pending.is_current(&session)
                })
                .ok_or_else(export_denied)?;
            let original = crate::capability_grant_store::computer_binding::original_on(
                &db,
                &pending.execution_id,
            )
            .await
            .map_err(|_| export_denied())?;
            let (_, work, payload) = original.as_ref();
            let origin = payload.command_origin.as_ref().ok_or_else(export_denied)?;
            if work.conversation_id != session.conversation_id
                || work.actor_id != session.actor_id
                || origin.tool_call_id != pending.tool_call_id
                // The trigger's binding, not the original input, names the
                // request this continuation runs for.
                || !session.admits_agent_device(&work.target_device_id)
                || crate::agent_run_event_store::eligible_request_device_ids(
                    &db,
                    std::slice::from_ref(&work.target_device_id),
                )
                .await?
                .is_empty()
            {
                return Err(export_denied());
            }
            String::new()
        } else {
            let Some(target) = continuation_target(connections, &session.device_id).await else {
                return Ok(LoopOutcome::TurnBusy);
            };
            target
        };
        return crate::ai_agent_orchestrator::resume_after_work_completion(
            connections.clone(),
            db,
            target,
            session,
            Some(event_id),
        )
        .await;
    }
    let _activity = desk_utils::process_activity::Activity::BackgroundAgent.begin();
    // A subagent's result is interpreted like the main conversation's, while
    // the subagent and the scheduled run it works for still exist.
    if !crate::agent_subagent_store::check_child_action_on(&db, &session)
        .await
        .map_err(|_| export_denied())?
    {
        return Ok(LoopOutcome::TurnBusy);
    }
    let response_locale = session.response_locale.clone();
    let config = model_provider::load(&db).await.map_err(|error| {
        transport_error(format!("failed to load model provider config: {error}"))
    })?;
    let sessions = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .with_client_metadata(session.client_conversation_id.clone(), session.surface)
        .with_work_event(event_id.clone());
    let heartbeat = SignalStoreHeartbeat {
        store: sessions.clone(),
        cancel: tokio_util::sync::CancellationToken::new(),
    };
    let seam = heartbeat.completion_model(&config, db.clone())?;
    let turn_id = uuid::Uuid::new_v4().to_string();
    let model: Box<dyn ModelSeam> = if session.surface == AgentSessionSurface::AiAgent {
        // Legacy completions lacking an original export selection stay visible
        // to the owner, but cannot mint new permission from an execution grant.
        let pending = session
            .pending_auto_triggers
            .iter()
            .find(|pending| {
                pending.event_id == event_id
                    && pending.kind == work_kind
                    && pending.is_current(&session)
            })
            .filter(|_| matches!(work_kind, WorkKind::ComputerAction | WorkKind::AgentExec))
            .ok_or_else(export_denied)?;
        let destination = config.destination_identity().map_err(|_| export_denied())?;
        let export = crate::capability_grant_store::SignalCapabilityGrantStore::new(db.clone())
            .completion_export(&session, &pending.event_id, &destination)
            .await
            .map_err(|_| export_denied())?;
        Box::new(CompletionModel {
            command_completion: pending.kind == WorkKind::AgentExec,
            inner: crate::agent_model::MeteredModel {
                fresh_task: None,
                inner: seam,
                db: db.clone(),
                destination,
                selected_source_tools: export.selected_source_tools.clone(),
                export_authorization_id: format!(
                    "completion-export-{:x}",
                    Sha256::digest(
                        format!("{}:{turn_id}", export.export_authorization_id).as_bytes()
                    )
                ),
                permission_resume: false,
                completed_compression_receipt: std::cell::RefCell::new(None),
                model_call_ordinal: std::sync::atomic::AtomicU64::new(0),
                collaboration: None,
            },
            run_id: session.conversation_id.clone(),
            actor_id: session.actor_id.clone(),
            device_id: session.device_id.clone(),
            event_id: pending.event_id.clone(),
            export,
        })
    } else {
        Box::new(MeteredSignalModel { inner: seam })
    };
    let clock = || desk_utils::datetime::rfc3339(jiff::Timestamp::now());
    let (secret_scope, _) = session.agent_role.secret_scope(&session.conversation_id);
    let known_secrets = desk_diagnose_core::future::boxed(|| {
        crate::agent_secrets::known_for(&db, &session.actor_id, secret_scope)
    })
    .await?;
    let claim = ClaimTurnParams {
        conversation_id: session.conversation_id,
        actor_id: session.actor_id,
        device_id: session.device_id,
        policy_revision: session.policy_revision,
        current_pdp_scope: session.scope_snapshot,
        turn_id,
        request_id: session.current_request_id,
        connection_id: None,
        trigger_origin: TriggerOrigin::WorkCompletion { kind: work_kind },
        now: clock(),
    };
    let (max_steps_per_turn, max_same_tool_per_turn) = completion_turn_limits(&config);
    let tools = CompletionOnlyTools;
    let registry = Vec::new();
    let deps = LoopDeps {
        session_seam: &sessions,
        model: model.as_ref(),
        tools: &tools,
        content_safety: desk_diagnose_core::content_safety::ContentSafetyMode::Disabled,
        registry: &registry,
        provider_registry: None,
        capability_inventory: None,
        capability_permission_candidates: &[],
        capability_catalog_metrics: None,
        response_format: desk_diagnose_core::prompt::ResponseFormatSpec::None,
        system_prompt: build_agentic_system_message(None),
        response_locale,
        interactive_user_home: None,
        interactive_user_home_incarnation: None,
        max_steps_per_turn,
        max_same_tool_per_turn,
        clock: &clock,
        heartbeat: Some(&heartbeat),
        known_secrets,
    };
    let mut sink = DiscardTurnSink;
    resume_agent_turn(&deps, claim, &mut sink).await
}

#[cfg(test)]
mod tests;
