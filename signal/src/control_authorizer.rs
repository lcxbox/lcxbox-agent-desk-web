//! Signal single-account policy decision point for control-end AI frames.
//!
//! The portable signal server is the OSS central brain (thin-edge model): it
//! authorizes and wraps control-end capability and execution frames as they are
//! relayed to the edge, and owns AI Agent / terminal AI frames which it
//! runs centrally rather than
//! relaying. This mirrors the manager's `ManagerControlAuthorizer`, but as a
//! **separate, much simpler implementation**: OSS signal is single-account, so
//! there is no organization governance matrix, no cross-instance ledger / quota /
//! presence routing — the one account is treated as the owner of every device it
//! reaches, with the edge's local command switch the real bound.
//!
//! Trusted-field discipline is identical to the manager's: the actor is the
//! single account (server-resolved from the cookie session, never self-reported),
//! the target device is resolved from the **receiving** token-authenticated
//! `Server` connection (a control end can never claim to *be* a device), and the
//! decision is stamped into an [`AuthorizationBlock`]. The edge (PEP) validates
//! the binding and enforces the carried decision.
//!
//! Single-node assumption: short-lived approval/result waiters stay in process
//! memory, while dispatched Agent execution tasks and completion delivery are
//! durable in the local SQLite database (it is not horizontally scaled like the
//! manager).

use crate::config::connection::DatabaseConnection;
use actix_web::web;
use desk_agent_protocol::ai_agent::{AiAgentAsk, AiAgentContextUpdate, AiAgentObjectContextUpdate};
use desk_agent_protocol::authz::{
    AUTHORIZATION_BLOCK_VERSION, AuthorizationBlock, AuthorizedControlPayload, AuthzActor,
    AuthzDevice, ExecAdmissionPolicy,
};
use desk_agent_protocol::exec::ResolveExecData;
use desk_agent_protocol::{AgentScope, Capability, RiskLevel};
use desk_signal_facade::model::auth_context::{AuthContext, AuthKind};
use desk_signal_facade::model::connection::{ConnectionState, SharedConnectionMap};
use desk_signal_facade::model::signal::{RemoteDeskTypeEnum, SignalingModel, SignalingType};
use desk_signal_facade::service::{
    ControlFrameAuthorizer, ControlFrameOutcome, RemoteAccessAdmissionAuthorizer,
    RemoteAccessAdmissionOutcome, admit_remote_access,
};
use desk_utils::error::DeskErrorCode;

use crate::model_provider;

/// The single account's synthetic user id. OSS signal has no multi-user table;
/// every authenticated operator is the one account, so a fixed id stamps the
/// `actor` for audit attribution and exec ownership.
pub const SINGLE_ACCOUNT_USER_ID: i32 = 1;

/// The single account's synthetic token id. OSS signal validates node tokens
/// without a per-token registry row, so a fixed id tags the token-authenticated
/// (`Server`) connections in the auth context.
pub const SINGLE_ACCOUNT_TOKEN_ID: i32 = 1;

/// Validity window of an injected authorization block (seconds). Matches the
/// manager's `AUTHZ_TTL_SECS`; doubles as the wrapper replay window the edge
/// enforces via `expires_at`.
const AUTHZ_TTL_SECS: i64 = 300;
/// The uniform refusal for an actor that does not own the target device.
const NOT_PERMITTED: &str = "not permitted by policy";
/// The orchestrator-layer permission gating AI Agent.
const AI_AGENT_GRANT: &str = "ai.agent";
/// The orchestrator-layer permission gating the Terminal AI Agent / completion.
const AI_AI_AGENT_GRANT: &str = "ai.terminal_ai_agent";

fn starts_ai_agent_work(signaling_type: SignalingType) -> bool {
    matches!(
        signaling_type,
        SignalingType::AskAiAgent
            | SignalingType::GetAiAgentCapabilities
            | SignalingType::UpdateAiAgentContext
            | SignalingType::UpdateAiAgentObjectContext
            | SignalingType::SelectAiAgentSession
            | SignalingType::RequestDocumentPreviewPage
    )
}

/// The nine shared read-evidence capabilities exposed through Providers.
fn read_evidence_capabilities() -> [Capability; 9] {
    [
        Capability::SystemInfo,
        Capability::ProcessList,
        Capability::NetworkPorts,
        Capability::ServiceStatus,
        Capability::LogRecent,
        Capability::ContainerList,
        Capability::ContainerInspect,
        Capability::ContainerLogs,
        Capability::ScreenCaptureCurrent,
    ]
}

/// Read-only Computer Use capabilities available to the single-account owner.
///
/// These grants only let an authorized request reach the edge PEP. The worker's
/// dynamic Computer Use readiness and fail-closed local settings still decide
/// whether the requested observation is supported and ready for this session.
fn computer_use_observation_capabilities() -> [Capability; 3] {
    [
        Capability::DesktopSessionInspect,
        Capability::DesktopUiInspect,
        Capability::OfficeDocumentInspect,
    ]
}

/// The broad decision the single account is granted over any device it reaches.
/// Read evidence is always granted; confirmed and read-only exec are granted
/// while the central command switch (the provider config's `exec_enabled`) is
/// on. The edge still applies its own command switch. The risk ceiling is the
/// highest non-blocked level; the edge's confirm-exec gate is the real bound.
fn single_account_decision(commands_enabled: bool) -> (AgentScope, Vec<String>, RiskLevel) {
    let mut granted: Vec<Capability> = read_evidence_capabilities().to_vec();
    granted.extend(computer_use_observation_capabilities());
    if commands_enabled {
        granted.push(Capability::ShellExecReadonly);
        granted.push(Capability::ShellExecConfirmed);
    }
    let scope = AgentScope {
        granted,
        expires_at: None,
        policy_name: Some("single-account".to_string()),
    };
    (
        scope,
        vec![
            AI_AGENT_GRANT.to_string(),
            AI_AI_AGENT_GRANT.to_string(),
            "shell.plan".to_string(),
        ],
        RiskLevel::Critical,
    )
}

/// Resolve the actor user id from a sending connection's auth context. Only a
/// cookie-authenticated control end is a valid actor; a token (node) connection
/// or an anonymous one is not.
fn actor_user_id(ctx: &AuthContext) -> Option<i32> {
    if ctx.auth_kind == AuthKind::CookieAuth {
        ctx.user_id
    } else {
        None
    }
}

/// Why resolving the target device from the receiving connection failed.
struct TargetReject {
    code: DeskErrorCode,
    message: &'static str,
}

/// Resolve the audience (the target edge's `client_id`) from the receiving
/// connection's validated state. The target must be a token-authenticated
/// `Server` carrying a client id; a control end can never satisfy this, so it
/// can never address a frame to a non-device or claim to be one itself. Pure
/// over the validated fields so it is unit-testable without a live connection.
fn resolve_target_audience(
    auth_kind: AuthKind,
    remote_desk_type: RemoteDeskTypeEnum,
    client_id: Option<&str>,
) -> Result<String, TargetReject> {
    let is_server =
        auth_kind == AuthKind::TokenAuth && remote_desk_type == RemoteDeskTypeEnum::Server;
    if !is_server {
        return Err(TargetReject {
            code: DeskErrorCode::PERMISSION_ERROR,
            message: "target is not an authorized device",
        });
    }
    match client_id {
        Some(id) if !id.is_empty() => Ok(id.to_string()),
        _ => Err(TargetReject {
            code: DeskErrorCode::PERMISSION_ERROR,
            message: "target device has no client id",
        }),
    }
}

/// Build the authorized wrapper relay outcome for a resolved decision. Pure over
/// its inputs (the expiry is passed in) so the stamped block is unit-testable.
/// OSS signal carries no device-registry primary key, so `device.device_id` is
/// `None`; the audience (target client id) is the replay/misroute binding the
/// edge enforces. Returns `Forward` with the wrapped frame, or `Reject` if the
/// frame had no payload to authorize / could not be encoded.
#[allow(clippy::too_many_arguments)]
fn build_wrapper_outcome(
    model: &SignalingModel,
    scope: AgentScope,
    orchestrator_grants: Vec<String>,
    max_risk: RiskLevel,
    actor_user_id: i32,
    audience: String,
    issuer: String,
    expires_at_rfc3339: String,
) -> ControlFrameOutcome {
    let Some(inner) = model.get_raw_data().clone() else {
        return ControlFrameOutcome::Reject {
            code: DeskErrorCode::INVALID_PARAMS,
            message: "AI frame had no payload".to_string(),
        };
    };
    // Snapshot roots and a sandbox come only from the AI command policy; an
    // operator's own command never names roots and always runs unrestricted.
    if model.signaling_type == SignalingType::PreviewExecution
        && let Ok(data) = model.get_data::<desk_agent_protocol::exec::ConfirmExecData>()
        && let desk_agent_protocol::OperationInput::Exec(input) = &data.operation.input
    {
        let refusal = if !input.snapshot_roots.is_empty() {
            Some("an operator command cannot carry snapshot roots")
        } else if input.sandbox_mode != desk_agent_protocol::exec::ExecSandboxMode::Unrestricted {
            Some("an operator command cannot request a sandbox mode")
        } else {
            None
        };
        if let Some(message) = refusal {
            return ControlFrameOutcome::Reject {
                code: DeskErrorCode::INVALID_PARAMS,
                message: message.to_string(),
            };
        }
    }
    let authz = AuthorizationBlock {
        file_recovery_registration: None,
        version: AUTHORIZATION_BLOCK_VERSION,
        exec_admission_policy: if scope.granted.contains(&Capability::ShellExecConfirmed) {
            ExecAdmissionPolicy::OwnerInteractive
        } else {
            ExecAdmissionPolicy::TemplateOnly
        },
        scope,
        orchestrator_grants,
        max_risk,
        actor: AuthzActor {
            user_id: Some(actor_user_id),
        },
        device: AuthzDevice { device_id: None },
        request_id: model.request_id.clone(),
        session_id: None,
        expires_at: Some(expires_at_rfc3339),
        issuer,
        audience,
        signature: None,
    };
    let wrapper = AuthorizedControlPayload { inner, authz };
    let data = match serde_json::to_value(&wrapper) {
        Ok(v) => v,
        Err(e) => {
            return ControlFrameOutcome::Reject {
                code: DeskErrorCode::SYSTEM_ERROR,
                message: format!("failed to encode authorization wrapper: {e}"),
            };
        }
    };
    ControlFrameOutcome::Forward(SignalingModel::new(
        &model.request_id,
        model.signaling_type,
        model.from_connection_id.clone(),
        model.to_connection_id.clone(),
        Some(data),
        model.response_state.clone(),
    ))
}

/// Signal single-account policy decision point.
pub struct SignalControlAuthorizer {
    db: DatabaseConnection,
    issuer: String,
    ai_agent_gate: std::sync::Arc<crate::ai_agent_gate::AiAgentGate>,
    /// Connection map handle used to stream centrally-orchestrated terminal
    /// agent / completion results back to the asking browser. Held (not just
    /// borrowed per call) so a spawned, `!Send` model dial can reach the browser
    /// after `authorize` returns.
    connection_map: web::Data<SharedConnectionMap>,
}

impl SignalControlAuthorizer {
    /// Refuse a frame. An AI request is answered with its own typed failure, as
    /// the manager's authorizer answers it, so the browser settles it instead of
    /// waiting; other frames are rejected without a reply.
    async fn reject_frame(
        &self,
        actor: &ConnectionState,
        model: &SignalingModel,
        code: DeskErrorCode,
        message: String,
    ) -> ControlFrameOutcome {
        match model.signaling_type {
            SignalingType::UpdateAiAgentContext => {
                crate::ai_agent_orchestrator::reject_live_context(actor, model, message).await;
            }
            SignalingType::UpdateAiAgentObjectContext => {
                crate::ai_agent_orchestrator::reject_object_context(actor, model, message).await;
            }
            SignalingType::AskAiAgent => {
                crate::ai_agent_orchestrator::reject_ask(
                    actor,
                    model,
                    rejection_error(code, message),
                )
                .await;
            }
            SignalingType::AskTerminalAiAgent => {
                crate::terminal_orchestrator::reject_agent(
                    &self.connection_map,
                    &actor.model.connection_id,
                    &model.request_id,
                    rejection_error(code, message),
                )
                .await;
            }
            SignalingType::GenerateTerminalCompletions => {
                crate::terminal_orchestrator::reject_completion(
                    &self.connection_map,
                    &actor.model.connection_id,
                    &model.request_id,
                    rejection_error(code, message),
                )
                .await;
            }
            _ => return ControlFrameOutcome::Reject { code, message },
        }
        ControlFrameOutcome::Handled
    }
    pub fn new(
        db: DatabaseConnection,
        connection_map: web::Data<SharedConnectionMap>,
        ai_agent_gate: std::sync::Arc<crate::ai_agent_gate::AiAgentGate>,
    ) -> Self {
        Self {
            db,
            issuer: "signal".to_string(),
            connection_map,
            ai_agent_gate,
        }
    }

    async fn start_ai_agent_turn(
        &self,
        actor: &ConnectionState,
        model: &SignalingModel,
        actor_user_id: i32,
        target: Option<(String, String)>,
    ) -> ControlFrameOutcome {
        let (target_connection, device_id) = target.unwrap_or_default();
        // The decode error is not echoed: the payload may carry secrets.
        let mut ask = match model.get_data::<AiAgentAsk>() {
            Ok(ask) => ask,
            Err(_) => {
                return self
                    .reject_frame(
                        actor,
                        model,
                        DeskErrorCode::INVALID_PARAMS,
                        "invalid AiAgentAsk payload".into(),
                    )
                    .await;
            }
        };
        if let Err(err) =
            desk_agent_data_store::upload_store::validate_upload_count(&ask.upload_ids)
        {
            return self
                .reject_frame(
                    actor,
                    model,
                    DeskErrorCode::from_wire(
                        err.error_code
                            .unwrap_or(DeskErrorCode::AI_UPLOAD_TOO_LARGE.code()),
                    ),
                    err.message,
                )
                .await;
        }
        if let Err(message) =
            desk_diagnose_core::agent_policy::validate_agent_ask_scope(&ask, !device_id.is_empty())
        {
            return self
                .reject_frame(actor, model, DeskErrorCode::INVALID_PARAMS, message.into())
                .await;
        }
        let limits = crate::agent_data_config::policy(&self.db)
            .await
            .limits
            .conversation;
        if let Err(message) = ask.validate_with_limits(&limits).and_then(|_| {
            desk_diagnose_core::ai_agent::source::valid_statement_timezone(&ask.client_timezone)
                .then_some(())
                .ok_or("invalid AI Agent client timezone")
        }) {
            return self
                .reject_frame(actor, model, DeskErrorCode::INVALID_PARAMS, message.into())
                .await;
        }
        if desk_diagnose_core::ai_agent::selected_context_capabilities(&ask.selected_capability_ids)
            .is_err()
        {
            return self
                .reject_frame(
                    actor,
                    model,
                    DeskErrorCode::INVALID_PARAMS,
                    "unknown or non-context AI Agent capability".into(),
                )
                .await;
        }
        // Convert the owner's secrets before anything copies or stores the
        // ask; the raw input already passed the size checks above.
        let actor_id = actor_user_id.to_string();
        let entered_secret_refs = match crate::ai_agent_orchestrator::owner_submission_conversation(
            &actor_id,
            &device_id,
            &ask,
            &model.request_id,
        ) {
            Ok(conversation) => {
                match crate::agent_secrets::prepare_ask(
                    &self.db,
                    &actor_id,
                    &conversation,
                    &mut ask,
                    limits.question_bytes as usize,
                )
                .await
                {
                    Ok(refs) => refs,
                    Err(refused) => {
                        return self
                            .reject_frame(actor, model, refused.code, refused.message.into())
                            .await;
                    }
                }
            }
            Err(error) => {
                return self
                    .reject_frame(actor, model, DeskErrorCode::INVALID_PARAMS, error.message)
                    .await;
            }
        };
        let cancellation =
            crate::ai_agent_orchestrator::cancellation::register(actor_user_id, &model.request_id);
        let turn = crate::ai_agent_orchestrator::submit_owner_turn(
            self.connection_map.clone(),
            self.db.clone(),
            model.request_id.clone(),
            actor.model.connection_id.clone(),
            target_connection,
            actor_user_id,
            device_id,
            ask,
            entered_secret_refs,
        );
        actix_web::rt::spawn(async move {
            let _cancellation = cancellation;
            turn.await;
        });
        ControlFrameOutcome::Handled
    }

    /// Load the central command switch (the configured provider's
    /// `exec_enabled`). On a load error, fail closed to off so a transient DB
    /// issue can never widen what the edge runs.
    async fn central_commands_enabled(&self) -> bool {
        match model_provider::load(&self.db).await {
            Ok(config) => config.exec_enabled,
            Err(e) => {
                log::warn!(
                    "[control-authz] failed to load provider config, disabling commands: {e}"
                );
                false
            }
        }
    }
}

impl ControlFrameAuthorizer for SignalControlAuthorizer {
    fn authorize<'a>(
        &'a self,
        actor: &'a ConnectionState,
        connection_map: &'a SharedConnectionMap,
        model: &'a SignalingModel,
        remote_access: Option<&'a dyn RemoteAccessAdmissionAuthorizer>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ControlFrameOutcome> + Send + 'a>> {
        Box::pin(async move {
            // Owner gate first: only the cookie-authenticated single account owns
            // the devices it reaches. An access-code session gets the same
            // permission error for every AI frame, before the feature switch or
            // the device lock could reveal anything about the target.
            let Some(actor_user_id) = actor_user_id(&actor.auth_context) else {
                return self
                    .reject_frame(
                        actor,
                        model,
                        DeskErrorCode::PERMISSION_ERROR,
                        NOT_PERMITTED.into(),
                    )
                    .await;
            };
            // The owner is still bound by the target device's remote-access lock.
            if let RemoteAccessAdmissionOutcome::Reject { code, message } =
                admit_remote_access(remote_access, actor, connection_map, model).await
            {
                return self.reject_frame(actor, model, code, message).await;
            }
            if model.signaling_type == SignalingType::ManageFileRecovery {
                return ControlFrameOutcome::Reject {
                    code: DeskErrorCode::PERMISSION_ERROR,
                    message: "Use the authenticated file recovery management API".into(),
                };
            }
            if model.signaling_type == SignalingType::ManageScheduledTasks {
                return crate::schedule_management::handle(
                    &self.db,
                    actor,
                    model,
                    self.connection_map.clone(),
                    self.ai_agent_gate.clone(),
                )
                .await;
            }
            // A agent cancel is consumed centrally (the agent runs on signal,
            // not the edge); best-effort no-op, never relayed.
            if model.signaling_type == SignalingType::CancelTerminalAiAgent {
                return ControlFrameOutcome::Handled;
            }
            // Main stops need durable input/control fences and an explicit child
            // scope, committed by the owner REST endpoint before token delivery.
            if model.signaling_type == SignalingType::CancelAiAgent {
                return ControlFrameOutcome::Reject {
                    code: DeskErrorCode::PRECONDITION_FAILED,
                    message:
                        "Use the owner AI Agent stop API with current input and control revisions"
                            .into(),
                };
            }
            if starts_ai_agent_work(model.signaling_type) && !self.ai_agent_gate.is_enabled() {
                return self
                    .reject_frame(
                        actor,
                        model,
                        DeskErrorCode::FEATURE_UNAVAILABLE,
                        "AI Agent is disabled on this device".into(),
                    )
                    .await;
            }
            // A signal-owned agentic exec parks its approval here. Consume only
            // when the request id and browser connection both match; otherwise
            // this is the ordinary browser-initiated ConfirmExec flow and still
            // relays to the host unchanged.
            if model.signaling_type == SignalingType::ResolveExecution {
                if let Ok(data) = model.get_data::<ResolveExecData>()
                    && crate::agent_exec::global_agent_exec_pending()
                        .resolve(&actor.model.connection_id, &data)
                {
                    log::info!(
                        "[agent-exec] approval resolved exec_request_id={} browser={} decision={:?}",
                        data.exec_request_id.0,
                        actor.model.connection_id,
                        data.decision
                    );
                    return ControlFrameOutcome::Handled;
                }
                return ControlFrameOutcome::Forward(model.clone());
            }

            if model.signaling_type == SignalingType::AskAiAgent && model.to_connection_id.is_none()
            {
                return self
                    .start_ai_agent_turn(actor, model, actor_user_id, None)
                    .await;
            }

            // Target device: resolved from the receiving connection's validated
            // state, never from a control-end self-report.
            let Some(to_id) = model.to_connection_id.clone() else {
                return self
                    .reject_frame(
                        actor,
                        model,
                        DeskErrorCode::INVALID_PARAMS,
                        "AI frame missing target connection".into(),
                    )
                    .await;
            };
            let target_descriptor = {
                let map = connection_map.read().await;
                match map.get(&to_id) {
                    None => Err(TargetReject {
                        code: DeskErrorCode::REMOTE_DESK_OFFLINE,
                        message: "target host is not connected",
                    }),
                    Some(target) => resolve_target_audience(
                        target.auth_context.auth_kind,
                        target.auth_context.remote_desk_type,
                        target.client_id.as_deref(),
                    )
                    .map(|audience| {
                        (
                            audience,
                            target.model.exec_capabilities.available_exec_shells.clone(),
                            target
                                .model
                                .exec_capabilities
                                .max_ai_command_runtime_ms
                                .unwrap_or(desk_agent_protocol::exec_policy::DEFAULT_TIMEOUT_MS),
                        )
                    }),
                }
            };
            let (audience, _, _) = match target_descriptor {
                Ok(descriptor) => descriptor,
                Err(reject) => {
                    return self
                        .reject_frame(actor, model, reject.code, reject.message.into())
                        .await;
                }
            };

            let commands_enabled = self.central_commands_enabled().await;
            let (scope, orchestrator_grants, max_risk) = single_account_decision(commands_enabled);

            match model.signaling_type {
                // Acting on an already-authorized execution does not mint a new
                // plan. The authenticated single-account owner may forward a
                // cancel/query directly; the host answers from its durable ledger.
                SignalingType::ControlExecution => ControlFrameOutcome::Forward(model.clone()),
                // Single round-trip device frames: wrap with the decision and
                // relay to the edge, which re-checks and enforces.
                SignalingType::InvokeAgentCapability | SignalingType::PreviewExecution => {
                    let expires_at = format!(
                        "{:.0}",
                        jiff::Timestamp::now() + jiff::SignedDuration::from_secs(AUTHZ_TTL_SECS)
                    );
                    build_wrapper_outcome(
                        model,
                        scope,
                        orchestrator_grants,
                        max_risk,
                        actor_user_id,
                        audience,
                        self.issuer.clone(),
                        expires_at,
                    )
                }
                // The Terminal AI Agent / completion run centrally too: signal
                // dials its own model over the inline terminal context the browser
                // supplied (no edge round-trip) and streams the result back. The
                // dial is `!Send` and latency-sensitive, so it is spawned and the
                // frame reported `Handled`. The relay wrapper / audience are not
                // used on this path (the question is never relayed to the edge).
                SignalingType::GenerateTerminalCompletions => {
                    let ask = match model
                        .get_data::<desk_agent_protocol::terminal_complete::TerminalCompleteAsk>()
                    {
                        Ok(a) => a,
                        Err(e) => {
                            return self
                                .reject_frame(
                                    actor,
                                    model,
                                    DeskErrorCode::INVALID_PARAMS,
                                    format!("invalid TerminalCompleteAsk payload: {e}"),
                                )
                                .await;
                        }
                    };
                    actix_web::rt::spawn(crate::terminal_orchestrator::run_completion(
                        self.connection_map.clone(),
                        self.db.clone(),
                        model.request_id.clone(),
                        actor.model.connection_id.clone(),
                        ask,
                    ));
                    ControlFrameOutcome::Handled
                }
                SignalingType::AskTerminalAiAgent => {
                    let ask = match model
                        .get_data::<desk_agent_protocol::terminal_ai_agent::TerminalAiAgentAsk>()
                    {
                        Ok(a) => a,
                        Err(e) => {
                            return self
                                .reject_frame(
                                    actor,
                                    model,
                                    DeskErrorCode::INVALID_PARAMS,
                                    format!("invalid TerminalAiAgentAsk payload: {e}"),
                                )
                                .await;
                        }
                    };
                    actix_web::rt::spawn(crate::terminal_orchestrator::run_agent(
                        self.connection_map.clone(),
                        self.db.clone(),
                        model.request_id.clone(),
                        actor.model.connection_id.clone(),
                        ask,
                    ));
                    ControlFrameOutcome::Handled
                }
                SignalingType::AskAiAgent => {
                    self.start_ai_agent_turn(actor, model, actor_user_id, Some((to_id, audience)))
                        .await
                }
                SignalingType::GetAiAgentCapabilities => {
                    actix_web::rt::spawn(crate::ai_agent_orchestrator::send_capability_inventory(
                        self.connection_map.clone(),
                        self.db.clone(),
                        model.request_id.clone(),
                        actor.model.connection_id.clone(),
                        to_id,
                    ));
                    ControlFrameOutcome::Handled
                }
                SignalingType::UpdateAiAgentContext => {
                    let update = match model.get_data::<AiAgentContextUpdate>() {
                        Ok(update) => update,
                        Err(_) => {
                            return self
                                .reject_frame(
                                    actor,
                                    model,
                                    DeskErrorCode::INVALID_PARAMS,
                                    "Invalid AI Agent live context selection".into(),
                                )
                                .await;
                        }
                    };
                    if let Err(error) =
                        desk_diagnose_core::live_context::validate_durable_update(&update)
                    {
                        return self
                            .reject_frame(
                                actor,
                                model,
                                DeskErrorCode::INVALID_PARAMS,
                                error.message,
                            )
                            .await;
                    }
                    actix_web::rt::spawn(crate::ai_agent_orchestrator::update_context(
                        self.connection_map.clone(),
                        self.db.clone(),
                        model.request_id.clone(),
                        actor.model.connection_id.clone(),
                        to_id,
                        actor_user_id,
                        audience,
                        update,
                    ));
                    ControlFrameOutcome::Handled
                }
                SignalingType::UpdateAiAgentObjectContext => {
                    let update = match model.get_data::<AiAgentObjectContextUpdate>() {
                        Ok(update) => update,
                        Err(error) => {
                            return self
                                .reject_frame(
                                    actor,
                                    model,
                                    DeskErrorCode::INVALID_PARAMS,
                                    format!("invalid AiAgentObjectContextUpdate payload: {error}"),
                                )
                                .await;
                        }
                    };
                    if let Err(message) = update.validate() {
                        return self
                            .reject_frame(
                                actor,
                                model,
                                DeskErrorCode::INVALID_PARAMS,
                                message.into(),
                            )
                            .await;
                    }
                    if !desk_diagnose_core::conversation_key::is_valid_client_conversation_id(
                        &update.conversation_id,
                    ) {
                        return self
                            .reject_frame(
                                actor,
                                model,
                                DeskErrorCode::INVALID_PARAMS,
                                "invalid AI Agent conversation id".into(),
                            )
                            .await;
                    }
                    actix_web::rt::spawn(crate::ai_agent_orchestrator::update_object_context(
                        self.connection_map.clone(),
                        self.db.clone(),
                        model.request_id.clone(),
                        actor.model.connection_id.clone(),
                        to_id,
                        actor_user_id,
                        audience,
                        update,
                    ));
                    ControlFrameOutcome::Handled
                }
                SignalingType::RequestDocumentPreviewPage => {
                    let request = match model.get_data::<
                        desk_agent_protocol::document_conversion::DocumentPreviewPageRequest,
                    >() {
                        Ok(request) if request.validate().is_ok() => request,
                        _ => {
                            return ControlFrameOutcome::Reject {
                                code: DeskErrorCode::INVALID_PARAMS,
                                message: "invalid document preview page request".into(),
                            };
                        }
                    };
                    actix_web::rt::spawn(
                        crate::ai_agent_orchestrator::render_document_preview_page(
                            self.connection_map.clone(),
                            self.db.clone(),
                            model.request_id.clone(),
                            actor.model.connection_id.clone(),
                            to_id,
                            actor_user_id,
                            audience,
                            request,
                        ),
                    );
                    ControlFrameOutcome::Handled
                }
                // The authenticated single-account owner asks the host to apply
                // its own opaque 0/1/N session-target policy. The central never
                // decodes or rewrites the selector.
                SignalingType::SelectAiAgentSession => ControlFrameOutcome::Forward(model.clone()),
                // The relay branch only routes the frame types above through the
                // authorizer; any other type here is a routing bug.
                other => ControlFrameOutcome::Reject {
                    code: DeskErrorCode::INVALID_PARAMS,
                    message: format!("unexpected control frame for authorization: {other}"),
                },
            }
        })
    }
}

/// The failure an AI frame's requester receives when it is refused, classified
/// from the refusal's code as the manager classifies the same refusals.
fn rejection_error(code: DeskErrorCode, message: String) -> desk_agent_protocol::AgentError {
    use desk_agent_protocol::AgentErrorKind;
    let kind = if code == DeskErrorCode::REMOTE_DESK_OFFLINE {
        AgentErrorKind::TargetOffline
    } else if code == DeskErrorCode::PERMISSION_ERROR {
        AgentErrorKind::PermissionDenied
    } else if code == DeskErrorCode::INVALID_PARAMS {
        AgentErrorKind::InvalidInput
    } else if code == DeskErrorCode::FEATURE_UNAVAILABLE {
        AgentErrorKind::UnsupportedCapability
    } else if code == DeskErrorCode::RATE_LIMITED {
        AgentErrorKind::SessionUnavailable
    } else {
        AgentErrorKind::Internal
    };
    desk_agent_protocol::AgentError {
        kind,
        message,
        retryable: false,
        safe_for_model: true,
        error_code: Some(code.code()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent_model(request_id: &str, to: Option<&str>) -> SignalingModel {
        let data = serde_json::to_value(AiAgentAsk {
            client_timezone: "UTC".into(),
            temporary_conversation: None,
            question: "why slow?".to_string(),
            client_message_id: "message-1".to_string(),
            ..Default::default()
        })
        .unwrap();
        SignalingModel::new(
            request_id,
            SignalingType::AskAiAgent,
            Some("browser-1".to_string()),
            to.map(str::to_string),
            Some(data),
            None,
        )
    }

    fn confirm_exec_model(request_id: &str, to: Option<&str>) -> SignalingModel {
        use desk_agent_protocol::exec::ConfirmExecData;
        use desk_agent_protocol::{AgentOperation, ExecInput, ExecTarget, OperationInput};
        let data = serde_json::to_value(ConfirmExecData {
            operation: AgentOperation {
                risk_hint: None,
                input: OperationInput::Exec(ExecInput {
                    target: ExecTarget::Shell {
                        shell: "bash".to_string(),
                    },
                    command: "systemctl status nginx".to_string(),
                    cwd: Some("/srv".to_string()),
                    io_mode: desk_agent_protocol::exec::ExecIoMode::NonInteractive,
                    timeout_ms: 0,
                    max_stdout_bytes: 0,
                    max_stderr_bytes: 0,
                    snapshot_roots: Vec::new(),
                    sandbox_mode: desk_agent_protocol::exec::ExecSandboxMode::Unrestricted,
                    run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
                }),
            },
            reason: Some("operator promoted a agent suggestion".to_string()),
        })
        .unwrap();
        SignalingModel::new(
            request_id,
            SignalingType::PreviewExecution,
            Some("browser-1".to_string()),
            to.map(str::to_string),
            Some(data),
            None,
        )
    }

    #[test]
    fn read_evidence_capabilities_are_the_nine_reads() {
        let caps = read_evidence_capabilities();
        assert_eq!(caps.len(), 9);
        assert!(caps.contains(&Capability::SystemInfo));
        assert!(caps.contains(&Capability::ScreenCaptureCurrent));
        // No exec capability leaks into the read-evidence set.
        assert!(!caps.contains(&Capability::ShellExecConfirmed));
    }

    #[test]
    fn single_account_decision_grants_broadly_and_follows_the_command_switch() {
        let (scope, _, _) = single_account_decision(false);
        assert!(scope.granted.contains(&Capability::SystemInfo));
        assert!(!scope.granted.contains(&Capability::ShellExecReadonly));
        assert!(!scope.granted.contains(&Capability::ShellExecConfirmed));
        let (scope, grants, max_risk) = single_account_decision(true);
        assert!(scope.granted.contains(&Capability::SystemInfo));
        assert!(scope.granted.contains(&Capability::ShellExecReadonly));
        assert!(scope.granted.contains(&Capability::ShellExecConfirmed));
        assert_eq!(scope.policy_name.as_deref(), Some("single-account"));
        assert!(grants.contains(&AI_AGENT_GRANT.to_string()));
        assert!(grants.contains(&AI_AI_AGENT_GRANT.to_string()));
        assert_eq!(max_risk, RiskLevel::Critical);
    }

    #[test]
    fn actor_user_id_only_for_cookie_auth() {
        // A cookie control end resolves to its (single-account) user id.
        let cookie = AuthContext::cookie(SINGLE_ACCOUNT_USER_ID, RemoteDeskTypeEnum::Browser);
        assert_eq!(actor_user_id(&cookie), Some(SINGLE_ACCOUNT_USER_ID));
        // A token (node) connection is never a valid actor.
        let token = AuthContext::token_auth(SINGLE_ACCOUNT_USER_ID, 1, RemoteDeskTypeEnum::Server);
        assert_eq!(actor_user_id(&token), None);
        // An anonymous connection is never a valid actor.
        let anon = AuthContext::anonymous(RemoteDeskTypeEnum::Browser);
        assert_eq!(actor_user_id(&anon), None);
    }

    #[test]
    fn target_resolves_only_for_token_server_with_client_id() {
        // A token-auth Server with a client id resolves to that audience.
        assert_eq!(
            resolve_target_audience(
                AuthKind::TokenAuth,
                RemoteDeskTypeEnum::Server,
                Some("client-abc"),
            )
            .map_err(|r| r.message),
            Ok("client-abc".to_string())
        );
        // A cookie browser claiming to be a target is rejected — a control end can
        // never be addressed as a device.
        assert!(
            resolve_target_audience(
                AuthKind::CookieAuth,
                RemoteDeskTypeEnum::Browser,
                Some("client-abc"),
            )
            .is_err()
        );
        // A token Server without a client id has no audience to bind to.
        assert!(
            resolve_target_audience(AuthKind::TokenAuth, RemoteDeskTypeEnum::Server, None).is_err()
        );
        // A token connection self-reporting Browser is not a device either.
        assert!(
            resolve_target_audience(
                AuthKind::TokenAuth,
                RemoteDeskTypeEnum::Browser,
                Some("client-abc"),
            )
            .is_err()
        );
    }

    #[test]
    fn wrapper_stamps_server_resolved_identity_and_binding() {
        let model = agent_model("req-1", Some("edge-1"));
        let (scope, grants, max_risk) = single_account_decision(false);
        let frame = match build_wrapper_outcome(
            &model,
            scope,
            grants,
            max_risk,
            SINGLE_ACCOUNT_USER_ID,
            "client-abc".to_string(),
            "signal".to_string(),
            "2999-01-01T00:00:00Z".to_string(),
        ) {
            ControlFrameOutcome::Forward(frame) => frame,
            _ => panic!("expected a wrapped Forward outcome"),
        };
        // The relay frame keeps the routing identity of the original.
        assert_eq!(frame.request_id, "req-1");
        assert_eq!(frame.to_connection_id.as_deref(), Some("edge-1"));
        // The stamped block carries server-resolved fields the control end cannot
        // self-report: the single-account actor, the target audience binding, and
        // the request-id replay binding.
        let wrapper: AuthorizedControlPayload<AiAgentAsk> =
            serde_json::from_value(frame.get_raw_data().clone().unwrap()).unwrap();
        assert_eq!(wrapper.authz.actor.user_id, Some(SINGLE_ACCOUNT_USER_ID));
        assert_eq!(wrapper.authz.device.device_id, None);
        assert_eq!(wrapper.authz.audience, "client-abc");
        assert_eq!(wrapper.authz.request_id, "req-1");
        assert_eq!(wrapper.authz.issuer, "signal");
        // The inner payload is preserved verbatim (control end carries no trusted
        // field; the question survives the round-trip).
        assert_eq!(wrapper.inner.question, "why slow?");
        // The block validates against the target audience + frame request id.
        assert!(
            wrapper
                .authz
                .validate("req-1", "client-abc", "2026-01-01T00:00:00Z")
                .is_ok()
        );
        // ...and is rejected against a different device audience (no replay /
        // misroute).
        assert!(
            wrapper
                .authz
                .validate("req-1", "other-device", "2026-01-01T00:00:00Z")
                .is_err()
        );
    }

    #[test]
    fn confirm_exec_frame_is_wrapped_for_relay() {
        // The operator-promoted agent exec frame (ConfirmExec) is wrapped by the
        // central brain exactly like AgentRequest: the inner ConfirmExecData
        // survives verbatim (command + cwd preserved) and the stamped block binds
        // to the resolved audience + request id so the edge can validate it.
        use desk_agent_protocol::exec::ConfirmExecData;
        use desk_agent_protocol::{ExecTarget, OperationInput};
        let model = confirm_exec_model("req-9", Some("edge-1"));
        let (scope, grants, max_risk) = single_account_decision(true);
        // The single-account PDP grants the confirmed-exec capability, so the relay
        // is authorized to carry an exec frame at all.
        assert!(scope.granted.contains(&Capability::ShellExecConfirmed));
        let frame = match build_wrapper_outcome(
            &model,
            scope,
            grants,
            max_risk,
            SINGLE_ACCOUNT_USER_ID,
            "edge-1".to_string(),
            "signal".to_string(),
            "2999-01-01T00:00:00Z".to_string(),
        ) {
            ControlFrameOutcome::Forward(frame) => frame,
            _ => panic!("expected a wrapped Forward outcome"),
        };
        assert_eq!(frame.signaling_type, SignalingType::PreviewExecution);
        assert_eq!(frame.request_id, "req-9");
        assert_eq!(frame.to_connection_id.as_deref(), Some("edge-1"));
        let wrapper: AuthorizedControlPayload<ConfirmExecData> =
            serde_json::from_value(frame.get_raw_data().clone().unwrap()).unwrap();
        assert_eq!(wrapper.authz.actor.user_id, Some(SINGLE_ACCOUNT_USER_ID));
        assert_eq!(wrapper.authz.audience, "edge-1");
        assert_eq!(wrapper.authz.request_id, "req-9");
        // The exact command and working directory the operator chose ride through
        // unchanged; the edge re-classifies them server-side.
        match wrapper.inner.operation.input {
            OperationInput::Exec(exec) => {
                assert_eq!(exec.command, "systemctl status nginx");
                assert_eq!(exec.cwd.as_deref(), Some("/srv"));
                assert!(matches!(exec.target, ExecTarget::Shell { shell } if shell == "bash"));
            }
            _ => panic!("expected an exec operation"),
        }
        assert!(
            wrapper
                .authz
                .validate("req-9", "edge-1", "2026-01-01T00:00:00Z")
                .is_ok()
        );
    }

    #[test]
    fn an_operator_command_cannot_name_snapshot_roots() {
        use desk_agent_protocol::OperationInput;
        use desk_agent_protocol::exec::{ConfirmExecData, ExecSnapshotRoot};
        let plain = confirm_exec_model("req-roots", Some("edge-1"));
        let mut data: ConfirmExecData = plain.get_data().unwrap();
        let OperationInput::Exec(input) = &mut data.operation.input else {
            panic!("expected an exec operation")
        };
        input.snapshot_roots = vec![ExecSnapshotRoot::Cwd {
            path: "/srv".into(),
        }];
        let rooted = SignalingModel::new(
            "req-roots",
            SignalingType::PreviewExecution,
            Some("browser-1".to_string()),
            Some("edge-1".to_string()),
            Some(serde_json::to_value(data).unwrap()),
            None,
        );
        let wrap = |model: &SignalingModel| {
            let (scope, grants, max_risk) = single_account_decision(true);
            build_wrapper_outcome(
                model,
                scope,
                grants,
                max_risk,
                SINGLE_ACCOUNT_USER_ID,
                "edge-1".to_string(),
                "signal".to_string(),
                "2999-01-01T00:00:00Z".to_string(),
            )
        };
        assert!(matches!(
            wrap(&rooted),
            ControlFrameOutcome::Reject { code, message }
                if code == DeskErrorCode::INVALID_PARAMS
                    && message == "an operator command cannot carry snapshot roots"
        ));
        assert!(matches!(wrap(&plain), ControlFrameOutcome::Forward(_)));
    }

    #[test]
    fn an_operator_command_cannot_request_a_sandbox_mode() {
        use desk_agent_protocol::OperationInput;
        use desk_agent_protocol::exec::{ConfirmExecData, ExecSandboxMode};
        let plain = confirm_exec_model("req-sandbox", Some("edge-1"));
        let mut data: ConfirmExecData = plain.get_data().unwrap();
        let OperationInput::Exec(input) = &mut data.operation.input else {
            panic!("expected an exec operation")
        };
        input.sandbox_mode = ExecSandboxMode::Sandboxed;
        let sandboxed = SignalingModel::new(
            "req-sandbox",
            SignalingType::PreviewExecution,
            Some("browser-1".to_string()),
            Some("edge-1".to_string()),
            Some(serde_json::to_value(data).unwrap()),
            None,
        );
        let wrap = |model: &SignalingModel| {
            let (scope, grants, max_risk) = single_account_decision(true);
            build_wrapper_outcome(
                model,
                scope,
                grants,
                max_risk,
                SINGLE_ACCOUNT_USER_ID,
                "edge-1".to_string(),
                "signal".to_string(),
                "2999-01-01T00:00:00Z".to_string(),
            )
        };
        assert!(matches!(
            wrap(&sandboxed),
            ControlFrameOutcome::Reject { code, message }
                if code == DeskErrorCode::INVALID_PARAMS
                    && message == "an operator command cannot request a sandbox mode"
        ));
        assert!(matches!(wrap(&plain), ControlFrameOutcome::Forward(_)));
    }

    #[test]
    fn wrapper_fails_closed_without_payload() {
        // A frame with no payload cannot be wrapped (nothing to authorize).
        let model = SignalingModel::new(
            "req-1",
            SignalingType::InvokeAgentCapability,
            Some("browser-1".to_string()),
            Some("edge-1".to_string()),
            None,
            None,
        );
        let (scope, grants, max_risk) = single_account_decision(false);
        let outcome = build_wrapper_outcome(
            &model,
            scope,
            grants,
            max_risk,
            SINGLE_ACCOUNT_USER_ID,
            "client-abc".to_string(),
            "signal".to_string(),
            "2999-01-01T00:00:00Z".to_string(),
        );
        assert!(matches!(
            outcome,
            ControlFrameOutcome::Reject {
                code: DeskErrorCode::INVALID_PARAMS,
                ..
            }
        ));
    }

    #[test]
    fn single_account_owner_can_only_observe_with_computer_use() {
        let (scope, _, _) = single_account_decision(false);
        assert!(scope.granted.contains(&Capability::DesktopSessionInspect));
        assert!(scope.granted.contains(&Capability::DesktopUiInspect));
        assert!(scope.granted.contains(&Capability::OfficeDocumentInspect));
        assert!(
            !scope
                .granted
                .contains(&Capability::DesktopUiActionConfirmed)
        );
        assert!(
            !scope
                .granted
                .contains(&Capability::DesktopInputFallbackConfirmed)
        );
    }

    mod owner_gate {
        use super::*;
        use actix_web::{FromRequest, body::MessageBody, test::TestRequest};
        use desk_signal_facade::model::peer::{PeerInfo, SignalingPeer};
        use desk_signal_facade::service::is_control_authorizer_frame;
        use std::pin::Pin;
        use std::sync::{Arc, Mutex};

        const AI_FRAMES: [SignalingType; 20] = [
            SignalingType::InvokeAgentCapability,
            SignalingType::AskTerminalAiAgent,
            SignalingType::CancelTerminalAiAgent,
            SignalingType::GenerateTerminalCompletions,
            SignalingType::PreviewExecution,
            SignalingType::ControlExecution,
            SignalingType::ResolveExecution,
            SignalingType::DispatchComputerAction,
            SignalingType::StageComputerActionPayload,
            SignalingType::CancelComputerAction,
            SignalingType::QueryComputerActionState,
            SignalingType::AskAiAgent,
            SignalingType::CancelAiAgent,
            SignalingType::GetAiAgentCapabilities,
            SignalingType::UpdateAiAgentContext,
            SignalingType::UpdateAiAgentObjectContext,
            SignalingType::SelectAiAgentSession,
            SignalingType::RequestDocumentPreviewPage,
            SignalingType::ManageScheduledTasks,
            SignalingType::ManageFileRecovery,
        ];

        #[derive(Default)]
        struct Locked {
            calls: Mutex<usize>,
        }

        impl RemoteAccessAdmissionAuthorizer for Locked {
            fn authorize<'a>(
                &'a self,
                _source: &'a ConnectionState,
                _connections: &'a SharedConnectionMap,
                _model: &'a SignalingModel,
            ) -> Pin<Box<dyn std::future::Future<Output = RemoteAccessAdmissionOutcome> + Send + 'a>>
            {
                Box::pin(async move {
                    *self.calls.lock().unwrap() += 1;
                    RemoteAccessAdmissionOutcome::Reject {
                        code: DeskErrorCode::REMOTE_ACCESS_LOCKED,
                        message: "Remote access is locked by the host".into(),
                    }
                })
            }
        }

        async fn actor(
            map: &web::Data<SharedConnectionMap>,
            auth_context: AuthContext,
        ) -> (actix_web::body::BoxBody, ConnectionState) {
            let req = TestRequest::get()
                .insert_header(("upgrade", "websocket"))
                .insert_header(("connection", "upgrade"))
                .insert_header(("sec-websocket-version", "13"))
                .insert_header(("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="))
                .to_http_request();
            let payload = web::Payload::from_request(&req, &mut actix_web::dev::Payload::None)
                .await
                .unwrap();
            let (response, session, _) = actix_ws::handle(&req, payload).unwrap();
            let (client_id, model) = SignalingPeer {
                version_info: None,
                peer: PeerInfo {
                    remote_desk_type: RemoteDeskTypeEnum::Browser,
                    operation_system: Default::default(),
                    display_name: None,
                },
                server: None,
            }
            .into_connection_model("controller".into(), None);
            let state = ConnectionState {
                lifecycle: Default::default(),
                client_id,
                model: model.into(),
                session: Arc::new(tokio::sync::RwLock::new(session)),
                terminal_connection_ids: Default::default(),
                request_callback_map: Default::default(),
                device_code: None,
                auth_context,
            };
            map.write().await.insert("controller".into(), state.clone());
            (response.into_body(), state)
        }

        async fn next_text(body: &mut actix_web::body::BoxBody) -> Option<String> {
            let bytes = tokio::time::timeout(
                std::time::Duration::from_millis(200),
                futures_util::future::poll_fn(|cx| Pin::new(&mut *body).poll_next(cx)),
            )
            .await
            .ok()??
            .ok()?;
            let offset = match bytes[1] & 0x7f {
                126 => 4,
                127 => 10,
                _ => 2,
            };
            Some(String::from_utf8(bytes[offset..].to_vec()).unwrap())
        }

        async fn authorizer(map: &web::Data<SharedConnectionMap>) -> SignalControlAuthorizer {
            let db = crate::config::test_support::Database::connect("sqlite::memory:")
                .await
                .unwrap();
            // The AI Agent switch is off: an owner-gate refusal must win over it.
            SignalControlAuthorizer::new(
                db,
                map.clone(),
                Arc::new(crate::ai_agent_gate::AiAgentGate::new(
                    desk_agent_protocol::ai_agent::AiAgentSettings {
                        revision: 1,
                        enabled: false,
                    },
                )),
            )
        }

        fn frame(signaling_type: SignalingType) -> SignalingModel {
            SignalingModel::new(
                "code-session-request",
                signaling_type,
                None,
                Some("host".into()),
                Some(serde_json::json!({})),
                None,
            )
        }

        #[actix_web::test]
        async fn an_access_code_session_gets_a_permission_error_for_every_ai_frame() {
            let map = web::Data::new(SharedConnectionMap::new());
            let (mut body, actor) = actor(&map, AuthContext::code_session("principal")).await;
            let authorizer = authorizer(&map).await;
            let locked = Locked::default();
            for signaling_type in AI_FRAMES {
                assert!(is_control_authorizer_frame(signaling_type));
                let model = frame(signaling_type);
                match authorizer
                    .authorize(&actor, &map, &model, Some(&locked))
                    .await
                {
                    ControlFrameOutcome::Reject { code, message } => {
                        assert_eq!(code, DeskErrorCode::PERMISSION_ERROR, "{signaling_type:?}");
                        assert_eq!(message, NOT_PERMITTED);
                    }
                    // Requests with a typed failure payload are answered
                    // directly with that payload.
                    ControlFrameOutcome::Handled => {
                        let reply = next_text(&mut body).await.unwrap();
                        let reply_model: SignalingModel = serde_json::from_str(&reply).unwrap();
                        assert_eq!(reply_model.request_id, "code-session-request");
                        assert_eq!(
                            Some(reply_model.signaling_type),
                            desk_signal_facade::service::response_type_for_request(signaling_type)
                        );
                        assert!(reply.contains(NOT_PERMITTED), "{signaling_type:?}: {reply}");
                        assert!(!reply.contains("disabled"), "{signaling_type:?}: {reply}");
                    }
                    ControlFrameOutcome::Forward(_) => {
                        panic!("{signaling_type:?} was forwarded for a code session")
                    }
                }
            }
            // The lock state is never consulted for a non-owner.
            assert_eq!(*locked.calls.lock().unwrap(), 0);
        }

        #[actix_web::test]
        async fn the_owner_is_still_bound_by_the_device_lock() {
            let map = web::Data::new(SharedConnectionMap::new());
            let (_body, actor) = actor(
                &map,
                AuthContext::cookie(SINGLE_ACCOUNT_USER_ID, RemoteDeskTypeEnum::Browser),
            )
            .await;
            let authorizer = authorizer(&map).await;
            let locked = Locked::default();
            for signaling_type in [
                SignalingType::PreviewExecution,
                SignalingType::ResolveExecution,
                SignalingType::ControlExecution,
            ] {
                assert!(matches!(
                    authorizer
                        .authorize(&actor, &map, &frame(signaling_type), Some(&locked))
                        .await,
                    ControlFrameOutcome::Reject { code, .. }
                        if code == DeskErrorCode::REMOTE_ACCESS_LOCKED
                ));
            }
            assert_eq!(*locked.calls.lock().unwrap(), 3);
            // Without a lock admission the owner's resolve relays to the host.
            assert!(matches!(
                authorizer
                    .authorize(&actor, &map, &frame(SignalingType::ResolveExecution), None)
                    .await,
                ControlFrameOutcome::Forward(_)
            ));
        }

        async fn secret_rows(db: &DatabaseConnection) -> usize {
            use sea_orm::EntityTrait;
            desk_agent_data_store::entity::agent_secret::Entity::find()
                .all(db)
                .await
                .unwrap()
                .len()
        }

        fn ask_frame(data: serde_json::Value) -> SignalingModel {
            SignalingModel::new(
                "secret-ask",
                SignalingType::AskAiAgent,
                None,
                None,
                Some(data),
                None,
            )
        }

        #[actix_web::test]
        async fn the_ask_entry_converts_secrets_only_after_the_raw_size_check() {
            let map = web::Data::new(SharedConnectionMap::new());
            let (mut body, actor) = actor(
                &map,
                AuthContext::cookie(SINGLE_ACCOUNT_USER_ID, RemoteDeskTypeEnum::Browser),
            )
            .await;
            let authorizer = authorizer(&map).await;
            crate::db::initialize_schema(&authorizer.db).await.unwrap();
            let limit = crate::agent_data_config::policy(&authorizer.db)
                .await
                .limits
                .conversation
                .question_bytes as usize;
            let key = format!("sk-proj-{}", "Z9".repeat(400));
            let ask = |question: String, inputs: Vec<&str>| {
                serde_json::json!({
                    "question": question,
                    "client_message_id": format!("message-{}", question.len()),
                    "intent":{"kind":"queue"}, "client_timezone": "UTC",
                    "conversation_id": "secret-conversation",
                    "secret_inputs": inputs,
                })
            };
            let mut refused = async |data: serde_json::Value| {
                assert!(matches!(
                    authorizer
                        .start_ai_agent_turn(&actor, &ask_frame(data), SINGLE_ACCOUNT_USER_ID, None)
                        .await,
                    ControlFrameOutcome::Handled
                ));
                next_text(&mut body).await.unwrap()
            };
            // A decode error never repeats the payload.
            let reply = refused(serde_json::json!({
                "question": "q", "client_message_id": "m", "intent":{"kind":"queue"}, "client_timezone": "UTC",
                "secret_inputs": "sk-private-value",
            }))
            .await;
            assert!(!reply.contains("sk-private-value"), "{reply}");
            // Too long as typed, even though the conversion would shorten it.
            let raw = format!("{} {key}", "a".repeat(limit - 100));
            assert!(raw.len() > limit);
            let reply = refused(ask(raw, vec![])).await;
            assert!(reply.contains("byte limit"), "{reply}");
            // Within the limit as typed, too long once converted.
            let markers = (1..=16)
                .map(|n| format!("<secret:in{n}>"))
                .collect::<Vec<_>>()
                .join(" ");
            let raw = format!("{} {markers}", "a".repeat(limit - markers.len() - 1));
            assert!(raw.len() <= limit);
            let values: Vec<String> = (1..=16).map(|n| format!("value-{n}")).collect();
            let reply = refused(ask(raw, values.iter().map(String::as_str).collect())).await;
            assert!(reply.contains("byte limit"), "{reply}");
            // An unreferenced inserted value is refused without echo.
            let reply = refused(ask("plain question".into(), vec!["lonely-secret-value"])).await;
            assert!(!reply.contains("lonely-secret-value"), "{reply}");
            assert_eq!(secret_rows(&authorizer.db).await, 0);
            // An accepted input stores its secrets before the turn starts.
            assert!(matches!(
                authorizer
                    .start_ai_agent_turn(
                        &actor,
                        &ask_frame(ask(format!("use {key} and <secret:in1>"), vec!["pa ss"])),
                        SINGLE_ACCOUNT_USER_ID,
                        None,
                    )
                    .await,
                ControlFrameOutcome::Handled
            ));
            assert_eq!(secret_rows(&authorizer.db).await, 2);
        }
    }

    #[test]
    fn total_switch_blocks_only_new_agent_work_at_the_control_gate() {
        assert!(starts_ai_agent_work(SignalingType::AskAiAgent));
        assert!(starts_ai_agent_work(SignalingType::GetAiAgentCapabilities));
        assert!(starts_ai_agent_work(SignalingType::UpdateAiAgentContext));
        assert!(starts_ai_agent_work(
            SignalingType::UpdateAiAgentObjectContext
        ));
        assert!(starts_ai_agent_work(SignalingType::SelectAiAgentSession));
        assert!(!starts_ai_agent_work(SignalingType::CancelAiAgent));
        assert!(!starts_ai_agent_work(SignalingType::ControlExecution));
    }
}
