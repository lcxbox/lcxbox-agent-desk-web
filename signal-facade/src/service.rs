pub mod computer_turn;
pub mod file_recovery;
pub mod lease_heartbeat;
pub mod model_metrics;
pub mod schedule_management;
pub mod staged_computer_payload;
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use actix_web::web;
use actix_ws::{AggregatedMessage, AggregatedMessageStream, Session};
use bytes::Bytes;
use bytestring::ByteString;
use desk_utils::error::DeskErrorCode;
use futures_util::StreamExt;
use serde_json;
use tokio::{runtime::Handle, sync::RwLock};

use crate::{
    error::DeskSignalFacadeError,
    model::{
        connection::{
            ConnectionModel, ConnectionState, ConnectionsFetchedData, FetchConnectionsScope,
            SharedConnectionMap,
        },
        peer::SignalingPeer,
        signal::{
            ForwardSignalingSender, LcxboxRTCIceServer, RemoteAccessInitializedData,
            RemoteDeskTypeEnum, RequestRemoteModel, SignalingModel, SignalingType, SignalingUser,
            TurnProvider, TurnRemoteSessionPeerRequest, TurnRemoteSessionRequest,
        },
    },
};

/// TTL (seconds) for the REST TURN credential injected into a forwarded
/// REQUEST_REMOTE. 24h comfortably covers a single desk session; a longer
/// session re-issues a fresh credential when the host reconnects.
const REQUEST_REMOTE_TURN_TTL_SECS: u64 = 86_400;

/// Build the TURN REST ICE server to inject into a forwarded REQUEST_REMOTE,
/// keyed on the **recipient** (`to_connection_id`) so the desk server/host — not
/// the requesting browser — receives usable credentials. Returns `None` when
/// there is no recipient or the provider cannot issue a credential. Pure (no
/// I/O), so it is unit-testable without a WebSocket session.
async fn build_request_remote_ice(
    model: &SignalingModel,
    controller_connection_id: &str,
    actor_user_id: i32,
    turn: Option<&Arc<dyn TurnProvider>>,
    ttl_secs: u64,
) -> Option<LcxboxRTCIceServer> {
    let request =
        build_remote_session_request(model, controller_connection_id, actor_user_id, ttl_secs)?;
    turn?.get_remote_session_ice_servers(&request).await
}

fn build_remote_session_request(
    model: &SignalingModel,
    controller_connection_id: &str,
    actor_user_id: i32,
    ttl_secs: u64,
) -> Option<TurnRemoteSessionRequest> {
    Some(TurnRemoteSessionRequest {
        request_id: model.request_id.clone(),
        controller_connection_id: controller_connection_id.to_string(),
        host_connection_id: model.to_connection_id.clone()?,
        actor_user_id,
        org_id: model
            .get_data_with_default::<RequestRemoteModel>()
            .ok()?
            .org_id,
        ttl_secs,
    })
}

fn build_remote_session_peer_request(
    model: &SignalingModel,
    host_connection_id: &str,
    legacy_credential: Option<String>,
    ttl_secs: u64,
) -> Option<TurnRemoteSessionPeerRequest> {
    Some(TurnRemoteSessionPeerRequest {
        request_id: model.request_id.clone(),
        controller_connection_id: model.to_connection_id.clone()?,
        host_connection_id: host_connection_id.to_string(),
        legacy_credential,
        ttl_secs,
    })
}

/// Rebuild a `RequestRemoteAccess` after optionally injecting recipient TURN data.
/// Keeping this seam separate makes every browser-supplied admission field part
/// of the regression surface instead of relying on an authorizer to preserve it.
fn rebuild_request_remote_with_ice(
    model: &SignalingModel,
    ice_server: Option<LcxboxRTCIceServer>,
) -> Result<SignalingModel, DeskSignalFacadeError> {
    let Some(ice_server) = ice_server else {
        return Ok(model.clone());
    };
    let raw = model.get_raw_data().clone().unwrap_or_default();
    let data = if let Ok(mut wrapped) = serde_json::from_value::<
        crate::model::request_remote_authz::AuthorizedRequestRemote,
    >(raw.clone())
    {
        let mut inner: RequestRemoteModel = serde_json::from_value(wrapped.inner)?;
        inner.ice_servers.push(ice_server);
        wrapped.inner = serde_json::to_value(inner)?;
        serde_json::to_value(wrapped)?
    } else {
        let mut inner: RequestRemoteModel = serde_json::from_value(raw)?;
        inner.ice_servers.push(ice_server);
        serde_json::to_value(inner)?
    };
    Ok(SignalingModel::new(
        model.request_id.as_str(),
        model.signaling_type,
        model.from_connection_id.clone(),
        model.to_connection_id.clone(),
        Some(data),
        model.response_state.clone(),
    ))
}

/// Add recipient TURN credentials to a successful remote-access initialization.
/// Business failures deliberately carry no success payload and must pass through
/// unchanged so the controller can act on their typed `response_state`.
///
/// Validates the contract via `RemoteAccessInitializedData` first, then appends
/// `ice_servers` directly onto the raw `serde_json::Value` so unknown top-level
/// fields and unknown extension fields inside known objects survive losslessly.
fn rebuild_remote_access_initialized_with_ice(
    model: &SignalingModel,
    ice_server: Option<LcxboxRTCIceServer>,
) -> Result<SignalingModel, DeskSignalFacadeError> {
    if model
        .response_state
        .as_ref()
        .is_some_and(|state| !state.is_success())
    {
        return Ok(model.clone());
    }

    let _ = model.get_data::<RemoteAccessInitializedData>()?;
    let mut raw = model.get_raw_data().clone().ok_or_else(|| {
        DeskSignalFacadeError::new_custom_error(
            DeskErrorCode::BLANK_SIGNALING_DATA,
            &format!("Data can't be none, signal type: {}", model.signaling_type),
        )
    })?;
    if let Some(ice_server) = ice_server
        && !ice_server.urls.is_empty()
    {
        let ice_servers = raw
            .as_object_mut()
            .and_then(|obj| obj.get_mut("ice_servers"))
            .and_then(serde_json::Value::as_array_mut)
            .ok_or_else(|| {
                DeskSignalFacadeError::new_custom_error(
                    DeskErrorCode::INVALID_PARAMS,
                    "RemoteAccessInitializedData missing ice_servers array",
                )
            })?;
        ice_servers.push(serde_json::to_value(ice_server)?);
    }
    Ok(SignalingModel::new(
        model.request_id.as_str(),
        model.signaling_type,
        model.from_connection_id.clone(),
        model.to_connection_id.clone(),
        Some(raw),
        model.response_state.clone(),
    ))
}

#[cfg(test)]
mod request_remote_ice_tests;

/// Owner-plane host-management signaling frames that only the host owner may
/// direct at a host: host system info / status and display-mode changes. They
/// have **no** worker-side `meet` gate, so the central forward path is their
/// authorization point — a capability-scoped code-session (routed as
/// `device_user`) can never originate one (see
/// [`ConnectionState::forward_to_peer`]). Session-scoped media tuning
/// (`ApplyRemoteSessionSettings` / `UpdateAdaptiveVideoQuality`) is deliberately
/// excluded — it is not host config.
pub(crate) fn is_owner_plane_management_frame(t: SignalingType) -> bool {
    matches!(
        t,
        SignalingType::GetSystemInfo | SignalingType::ChangeDisplaySettings
    )
}

/// Client-inbound frames a dedicated terminal socket accepts: a local
/// heartbeat (no target) and terminal input / resize addressed to the device
/// connection resolved at the terminal handshake. Everything else, including
/// every AI frame, is refused on that socket.
pub(crate) fn terminal_socket_accepts(model: &SignalingModel, target_connection_id: &str) -> bool {
    match model.signaling_type {
        SignalingType::SendHeartbeat => model.to_connection_id.is_none(),
        SignalingType::SendTerminalInput | SignalingType::ResizeTerminal => {
            model.to_connection_id.as_deref() == Some(target_connection_id)
        }
        _ => false,
    }
}

mod contracts;
pub use contracts::*;

mod routing;
pub use routing::*;

// ====== SignalingHandler ======

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageControl {
    Continue,
    Close,
}

/// Generic signaling handler. Usable by both signal server and manager.
pub struct SignalingHandler<U: SignalingUser> {
    pub connection_state: ConnectionState,
    pub connection_map: web::Data<SharedConnectionMap>,
    pub user: U,
    pub turn: Option<Arc<dyn TurnProvider>>,
    pub credential_policy: CredentialPolicy,
    /// Central policy decision point for the control-end AI frames. `Some` only in
    /// the manager (which wraps the frames with an authorization decision);
    /// `None` in the signal server, where the frames relay unwrapped.
    pub control_authorizer: Option<Arc<dyn ControlFrameAuthorizer>>,
    /// Capability-ceiling stamp seam for `RequestRemoteAccess` frames. `Some` in both
    /// the manager and the signal server (each stamps owner sessions with no
    /// ceiling and redeemed grants with their per-code ceiling, default-denying
    /// otherwise); `None` only where the host applies no central trust, in which
    /// case requests relay unstamped.
    pub request_remote_authorizer: Option<Arc<dyn RequestRemoteAuthorizer>>,
    /// Owner-plane management-frame gate. `Some` only in the manager (which
    /// default-denies owner-plane frames from a non-owner grant-holder); `None` in
    /// the signal server, where those frames relay through `forward_to_peer`'s own
    /// code-session denial unchanged.
    pub owner_plane_authorizer: Option<Arc<dyn OwnerPlaneAuthorizer>>,
    /// Audit persistence observer for inbound `AiAuditEvent` frames. `Some` only
    /// in the manager (which persists them); `None` elsewhere, where they are
    /// ignored.
    pub audit_observer: Option<Arc<dyn AuditObserver>>,
    /// Central-agent execution result consumer for inbound `EdgeExecResult`
    /// frames. Manager feeds its distributed execution ledger; OSS Signal feeds
    /// its single-node SQLite task ledger.
    pub edge_exec_observer: Option<Arc<dyn EdgeExecObserver>>,
    /// Volatile binary-frame relay used by exec PTY. When absent, binary frames
    /// fail closed; they are never treated as generic signaling payloads.
    pub binary_frame_observer: Option<Arc<dyn BinaryFrameObserver>>,
    /// Reconcile-reply consumer for an inbound `ExecStateReply` the central brain
    /// itself asked for. Both Manager and OSS Signal use it to recover a missed
    /// live result from the host's authoritative ledger.
    pub exec_state_reply_observer: Option<Arc<dyn ExecStateReplyObserver>>,
    /// Remote read-tool response consumer for inbound `RemoteToolResponse` frames.
    /// `Some` only in the manager (which feeds them into its remote-tool pending
    /// store); `None` elsewhere, where they are ignored.
    pub remote_tool_observer: Option<Arc<dyn RemoteToolObserver>>,
    /// Centrally-owned sealed Computer Use lifecycle consumer.
    pub computer_action_observer: Option<Arc<dyn ComputerActionObserver>>,
    pub file_recovery_observer: Option<Arc<dyn FileRecoveryObserver>>,
    /// Dynamic Computer Use readiness consumer. Manager persists a
    /// presence-fenced Redis snapshot; OSS Signal keeps a connection-scoped
    /// in-process snapshot.
    pub computer_use_readiness_observer: Option<Arc<dyn ComputerUseReadinessObserver>>,
    /// Host-internal desktop observation verification and revocation consumer.
    pub desktop_observation_observer: Option<Arc<dyn DesktopObservationObserver>>,
    /// Post-delivery lifecycle observer. Manager-only and wire-neutral.
    pub forward_lifecycle_observer: Option<Arc<dyn ForwardLifecycleObserver>>,
    /// Support-code minter for inbound `RequestSupportCode` frames. `Some` only in
    /// the manager (which mints a code for the requesting host's device and pushes
    /// it back); `None` elsewhere, where the frame is ignored.
    pub support_code_minter: Option<Arc<dyn SupportCodeMinter>>,
    pub remote_access_admission_authorizer: Option<Arc<dyn RemoteAccessAdmissionAuthorizer>>,
    pub host_remote_access_controller: Option<Arc<dyn HostRemoteAccessController>>,
    /// Host-provided scope-authorized connection listing. Unset handlers deny
    /// enumeration, including auxiliary terminal sockets.
    pub fetch_connections_resolver: Option<Arc<dyn FetchConnectionsResolver>>,
    /// Cross-instance relay for frames whose target connection this instance does
    /// not hold. `Some` only in the manager (which routes the frame to the owning
    /// instance via the connection-location registry); `None` in the signal server,
    /// where a local miss is a genuine "connection not found" (single instance).
    pub peer_relay: Option<Arc<dyn PeerFrameRelay>>,
    /// Device connection resolved at a dedicated terminal socket's handshake.
    /// `Some` marks this handler as a terminal socket: it then accepts only the
    /// frames allowed by [`terminal_socket_accepts`] and refuses the rest.
    pub terminal_target_connection_id: Option<String>,
}

impl<U: SignalingUser> Drop for SignalingHandler<U> {
    fn drop(&mut self) {
        self.connection_state.lifecycle.retire();
        if let Ok(handle) = Handle::try_current() {
            let state = self.connection_state.clone();
            let map = self.connection_map.clone();
            handle.spawn(async move {
                cleanup_connection(&state, &map).await;
            });
        }
    }
}

/// How often an idle signaling connection checks that its transport still
/// exists.
const TRANSPORT_PROBE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);

/// The next inbound frame, or `None` once the connection is gone.
///
/// actix-http drops a websocket's request payload without an end-of-stream
/// when the connection fails with an I/O error (for example a peer reset), so
/// the inbound stream can stay pending forever. The outbound session is closed
/// in that case, so a periodic ping that fails ends the stream instead.
async fn next_inbound_frame<S>(
    stream: &mut S,
    session: &RwLock<Session>,
    probe: &mut tokio::time::Interval,
) -> Option<S::Item>
where
    S: futures_util::Stream + Unpin,
{
    loop {
        tokio::select! {
            biased;
            msg = stream.next() => return msg,
            _ = probe.tick() => {
                let closed = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                    let mut session = session.read().await.clone();
                    session.ping(b"").await.is_err()
                })
                .await
                .unwrap_or(false);
                if closed {
                    log::info!("WS transport closed");
                    return None;
                }
            }
        }
    }
}

async fn close_connection(state: &ConnectionState) {
    // A backpressured or half-open old transport cannot delay a new publication.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        let session = state.session.read().await.clone();
        let _ = session.close(None).await;
    })
    .await;
}

async fn cleanup_connection(state: &ConnectionState, map: &SharedConnectionMap) {
    let Some(claim) = state.lifecycle.claim_cleanup() else {
        return;
    };
    state.lifecycle.retire();
    {
        let mut registry = map.write().await;
        if registry
            .get(&state.model.connection_id)
            .is_some_and(|current| Arc::ptr_eq(&current.lifecycle, &state.lifecycle))
        {
            registry.remove(&state.model.connection_id);
        }
    }
    state.request_callback_map.write().await.clear();
    let close = close_connection(state);
    let notify = async {
        if state.model.peer.remote_desk_type == RemoteDeskTypeEnum::Browser {
            broadcast_connection_removed_to_servers(&state.model.connection_id, map).await;
        }
    };
    tokio::join!(close, notify);
    claim.complete();
}

/// Fan a `SignalingType::ConnectionRemoved` notification out to every
/// `Server`-type connection currently in the map, identifying the
/// departed peer via `connection_id` (placed in the outgoing model's
/// `from_connection_id`). Failures per peer are logged at WARN — they
/// can't be propagated up because this runs detached from the drop
/// path.
///
/// Pulled out of `SignalingHandler::drop` so the broadcast stays
/// testable in isolation and the drop body itself doesn't grow more
/// async logic.
pub async fn broadcast_connection_removed_to_servers(
    connection_id: &str,
    connection_map: &SharedConnectionMap,
) {
    let server_states: Vec<ConnectionState> = {
        let map_guard = connection_map.read().await;
        map_guard
            .values()
            .filter(|s| s.model.peer.remote_desk_type == RemoteDeskTypeEnum::Server)
            .cloned()
            .collect()
    };

    if server_states.is_empty() {
        log::debug!(
            "ConnectionRemoved for {connection_id}: no Server peers in map, skipping broadcast"
        );
        return;
    }

    // Build the inert template once; `send_to_peer` rewrites the
    // `from`/`to` fields per recipient when serialising.
    let template = SignalingModel::new(
        &uuid::Uuid::new_v4().to_string(),
        SignalingType::ConnectionRemoved,
        None,
        None,
        None,
        None,
    );

    let fanout = server_states.into_iter().map(|state| {
        let template = &template;
        async move {
            if !matches!(
                tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    state.send_to_peer(connection_id, template),
                )
                .await,
                Ok(Ok(()))
            ) {
                log::warn!(
                    "ConnectionRemoved fan-out failed for {connection_id} → {}",
                    state.model.connection_id,
                );
            }
        }
    });
    futures_util::future::join_all(fanout).await;
}

impl<U: SignalingUser> SignalingHandler<U> {
    /// Initialize a new SignalingHandler.
    #[allow(clippy::too_many_arguments)]
    pub async fn init(
        connection_id: String,
        client: SignalingPeer,
        connection_map: web::Data<SharedConnectionMap>,
        ws_session: Session,
        user: U,
        ip: Option<String>,
        turn: Option<Arc<dyn TurnProvider>>,
        device_code: Option<String>,
        auth_context: crate::model::auth_context::AuthContext,
        credential_policy: CredentialPolicy,
        server_api_version: i32,
        public_device_id: Option<String>,
    ) -> Result<Self, DeskSignalFacadeError> {
        log::info!(
            "Init new SignalingContext, connection id: {}",
            connection_id
        );
        if client
            .version_info
            .as_ref()
            .is_some_and(|version| version.api_version > server_api_version)
        {
            log::warn!("Client API version is higher than server API version");
        }
        let (client_id, mut connection_model) =
            client.into_connection_model(connection_id.clone(), ip);

        if let Some(device_id) = public_device_id {
            connection_model.device_id = Some(device_id);
        }
        let connection_state = ConnectionState {
            lifecycle: Default::default(),
            client_id,
            model: (connection_model).into(),
            session: Arc::new(RwLock::new(ws_session)),
            terminal_connection_ids: Arc::new(RwLock::new(std::collections::HashSet::new())),
            request_callback_map: Arc::new(RwLock::new(std::collections::HashMap::new())),
            device_code,
            auth_context,
        };

        #[cfg(feature = "test-support")]
        let waiting = std::time::Instant::now();
        let retired = {
            let mut registry = connection_map.write().await;
            #[cfg(feature = "test-support")]
            let acquired = std::time::Instant::now();
            let retired = registry.insert(connection_id.clone(), connection_state.clone());
            drop(registry);
            #[cfg(feature = "test-support")]
            connection_map.record_publication(acquired.duration_since(waiting), acquired.elapsed());
            retired
        };
        if let Some(retired) = retired {
            let map = connection_map.clone();
            tokio::spawn(async move {
                cleanup_connection(&retired, &map).await;
            });
        }
        Ok(Self {
            connection_state,
            connection_map,
            user,
            turn,
            credential_policy,
            control_authorizer: None,
            request_remote_authorizer: None,
            owner_plane_authorizer: None,
            audit_observer: None,
            edge_exec_observer: None,
            binary_frame_observer: None,
            exec_state_reply_observer: None,
            remote_tool_observer: None,
            computer_action_observer: None,
            file_recovery_observer: None,
            computer_use_readiness_observer: None,
            desktop_observation_observer: None,
            forward_lifecycle_observer: None,
            support_code_minter: None,
            remote_access_admission_authorizer: None,
            host_remote_access_controller: None,
            fetch_connections_resolver: None,
            peer_relay: None,
            terminal_target_connection_id: None,
        })
    }

    /// Attach a central control-frame authorizer (the manager PDP). The signal
    /// server never calls this, leaving AI frames relayed unwrapped.
    pub fn with_control_authorizer(mut self, authorizer: Arc<dyn ControlFrameAuthorizer>) -> Self {
        self.control_authorizer = Some(authorizer);
        self
    }

    /// Attach the `RequestRemoteAccess` capability-ceiling stamp seam. The manager and
    /// the signal server both call this so every relayed `RequestRemoteAccess` carries a
    /// trusted stamp; a handler left without one relays requests unstamped.
    pub fn with_request_remote_authorizer(
        mut self,
        authorizer: Arc<dyn RequestRemoteAuthorizer>,
    ) -> Self {
        self.request_remote_authorizer = Some(authorizer);
        self
    }

    /// Attach the owner-plane management-frame gate (the manager owner check). The
    /// signal server never calls this, leaving those frames gated only by
    /// `forward_to_peer`'s code-session denial.
    pub fn with_owner_plane_authorizer(
        mut self,
        authorizer: Arc<dyn OwnerPlaneAuthorizer>,
    ) -> Self {
        self.owner_plane_authorizer = Some(authorizer);
        self
    }

    /// Attach an audit observer (the manager persistence sink). The signal
    /// server never calls this, so inbound audit frames are ignored there.
    pub fn with_audit_observer(mut self, observer: Arc<dyn AuditObserver>) -> Self {
        self.audit_observer = Some(observer);
        self
    }

    /// Attach a central-agent execution result consumer (the host's execution
    /// pending store). Without one, inbound `EdgeExecResult` frames are ignored.
    pub fn with_edge_exec_observer(mut self, observer: Arc<dyn EdgeExecObserver>) -> Self {
        self.edge_exec_observer = Some(observer);
        self
    }

    pub fn with_binary_frame_observer(mut self, observer: Arc<dyn BinaryFrameObserver>) -> Self {
        self.binary_frame_observer = Some(observer);
        self
    }

    /// Attach a reconcile-reply consumer (the manager's state-query pending
    /// store). The signal server never calls this, so an unrouted inbound
    /// `ExecStateReply` is ignored there.
    pub fn with_exec_state_reply_observer(
        mut self,
        observer: Arc<dyn ExecStateReplyObserver>,
    ) -> Self {
        self.exec_state_reply_observer = Some(observer);
        self
    }

    /// Attach a remote-tool response consumer (the manager's remote-tool pending
    /// store). The signal server never calls this, so inbound `RemoteToolResponse`
    /// frames are ignored there.
    pub fn with_remote_tool_observer(mut self, observer: Arc<dyn RemoteToolObserver>) -> Self {
        self.remote_tool_observer = Some(observer);
        self
    }

    pub fn with_file_recovery_observer(mut self, observer: Arc<dyn FileRecoveryObserver>) -> Self {
        self.file_recovery_observer = Some(observer);
        self
    }

    pub fn with_computer_action_observer(
        mut self,
        observer: Arc<dyn ComputerActionObserver>,
    ) -> Self {
        self.computer_action_observer = Some(observer);
        self
    }

    pub fn with_computer_use_readiness_observer(
        mut self,
        observer: Arc<dyn ComputerUseReadinessObserver>,
    ) -> Self {
        self.computer_use_readiness_observer = Some(observer);
        self
    }

    pub fn with_desktop_observation_observer(
        mut self,
        observer: Arc<dyn DesktopObservationObserver>,
    ) -> Self {
        self.desktop_observation_observer = Some(observer);
        self
    }

    pub fn with_forward_lifecycle_observer(
        mut self,
        observer: Arc<dyn ForwardLifecycleObserver>,
    ) -> Self {
        self.forward_lifecycle_observer = Some(observer);
        self
    }

    /// Attach a support-code minter (the manager). The signal server never calls
    /// this, so inbound `RequestSupportCode` frames are ignored there.
    pub fn with_support_code_minter(mut self, minter: Arc<dyn SupportCodeMinter>) -> Self {
        self.support_code_minter = Some(minter);
        self
    }

    pub fn with_remote_access_admission_authorizer(
        mut self,
        authorizer: Arc<dyn RemoteAccessAdmissionAuthorizer>,
    ) -> Self {
        self.remote_access_admission_authorizer = Some(authorizer);
        self
    }

    pub fn with_host_remote_access_controller(
        mut self,
        controller: Arc<dyn HostRemoteAccessController>,
    ) -> Self {
        self.host_remote_access_controller = Some(controller);
        self
    }

    /// Attach the host's scope-authorized connection resolver.
    pub fn with_fetch_connections_resolver(
        mut self,
        resolver: Arc<dyn FetchConnectionsResolver>,
    ) -> Self {
        self.fetch_connections_resolver = Some(resolver);
        self
    }

    /// Attach a cross-instance peer-frame relay (the manager's connection-location
    /// routed internal hop). The signal server never calls this, so a frame whose
    /// target connection is not held locally is a genuine "connection not found".
    pub fn with_peer_relay(mut self, relay: Arc<dyn PeerFrameRelay>) -> Self {
        self.peer_relay = Some(relay);
        self
    }

    /// Mark this handler as a dedicated terminal socket bound to the device
    /// connection resolved at its handshake. Client-inbound frames are then
    /// limited to a local heartbeat and terminal input / resize addressed to
    /// `target_connection_id`; every other frame, including all AI frames, is
    /// refused with a business error and never forwarded. Frames the host writes
    /// itself (start, close, output) do not pass through this check.
    pub fn with_terminal_target(mut self, target_connection_id: String) -> Self {
        self.connection_state
            .lifecycle
            .set_terminal_target_connection_id(Some(target_connection_id.clone()));
        self.terminal_target_connection_id = Some(target_connection_id);
        self
    }

    /// Refuse one inbound frame. A request is answered with its registered
    /// response type, its original `request_id` and `code`, so the sender settles
    /// its pending request; any other frame has no response and is dropped.
    async fn refuse_inbound(
        &self,
        model: &SignalingModel,
        code: DeskErrorCode,
        message: &str,
    ) -> Result<MessageControl, DeskSignalFacadeError> {
        let response_type = (contracts::signaling_role(model.signaling_type)
            == contracts::SignalingRole::Request)
            .then(|| contracts::response_type_for_request(model.signaling_type))
            .flatten();
        match response_type {
            Some(response_type) => {
                let reply = SignalingModel::error(
                    &model.request_id,
                    response_type,
                    None,
                    None,
                    code,
                    message,
                )?;
                self.connection_state
                    .send_response(model.to_connection_id.clone(), &reply)
                    .await?;
            }
            None => log::warn!(
                "Dropping refused {} from connection {}: error_code={}",
                model.signaling_type,
                self.connection_state.model.connection_id,
                code.code()
            ),
        }
        Ok(MessageControl::Continue)
    }

    /// Forward a signaling message to target peer
    pub async fn forward_to_peer(
        &self,
        signaling_model: &SignalingModel,
        ignore_connection_not_found: bool,
    ) -> Result<(), DeskSignalFacadeError> {
        self.connection_state.ensure_active()?;
        // Device user restriction logic
        if self.user.get_access() == Some("device_user")
            && let Some(target_connection) = self.user.get_target_connection_id()
        {
            let to_connection_id = signaling_model.check_and_get_to_connection_id()?;
            if to_connection_id != target_connection {
                return DeskSignalFacadeError::custom_error(
                    DeskErrorCode::SYSTEM_ERROR,
                    &format!(
                        "Permission denied: cannot send message to {}",
                        to_connection_id
                    ),
                );
            }
            // A capability-scoped code-session (a redeemed device / support code,
            // routed as `device_user`) is never the host owner. Refuse to forward
            // owner-plane host-management frames to it: host system info / status
            // and display-mode changes
            // have **no** worker-side `meet` gate, so the central is their sole
            // authorization point. door1 denies them for an *admitted* capped
            // session; blocking here also closes the pre-`RequestRemoteAccess` window,
            // where the host has no admission record yet and would otherwise pass
            // them. Session media tuning (`ApplyRemoteSessionSettings` /
            // `UpdateAdaptiveVideoQuality`) is
            // session-scoped, not host config, so it is intentionally not listed.
            if is_owner_plane_management_frame(signaling_model.signaling_type) {
                return DeskSignalFacadeError::custom_error(
                    DeskErrorCode::SYSTEM_ERROR,
                    &format!(
                        "Permission denied: a capability-scoped session cannot send {:?}",
                        signaling_model.signaling_type
                    ),
                );
            }
        }

        let pending_callback = {
            let mut callbacks = self.connection_state.request_callback_map.write().await;
            let has_same_request_id = callbacks.contains_key(&signaling_model.request_id);
            let pending = crate::model::connection::take_matching_request_callback(
                &mut callbacks,
                &signaling_model.request_id,
                signaling_model.signaling_type,
            );
            if pending.is_none() && has_same_request_id {
                log::warn!(
                    "Ignoring mismatched {} for pending request {}; callback remains active",
                    signaling_model.signaling_type,
                    signaling_model.request_id
                );
            }
            pending
        };
        if let Some(pending) = pending_callback {
            if !pending.send(signaling_model.clone()) {
                return Err(DeskSignalFacadeError::new_custom_error(
                    DeskErrorCode::SYSTEM_ERROR,
                    "Failed to send response to peer",
                ));
            }
            return Ok(());
        }
        // A response may outlive its callback or the browser it targets.
        match classify_unmatched_forward(signaling_model, ignore_connection_not_found) {
            UnmatchedForward::Drop => {
                log::debug!(
                    "Dropping {} response without a pending callback or a target",
                    signaling_model.signaling_type
                );
                Ok(())
            }
            // A request with no target is a real protocol error; reuse the shared
            // check to produce the canonical message.
            UnmatchedForward::MissingTarget => {
                signaling_model.check_and_get_to_connection_id().map(|_| ())
            }
            UnmatchedForward::Deliver {
                to,
                ignore_not_found,
            } => {
                let from_connection_id = self.connection_state.model.connection_id.clone();

                // Local fast path: the target connection is held by this instance.
                if deliver_to_local_peer(
                    &self.connection_map,
                    &from_connection_id,
                    to,
                    signaling_model,
                )
                .await?
                {
                    if let Some(observer) = &self.forward_lifecycle_observer {
                        observer
                            .on_delivered(&self.connection_state, signaling_model)
                            .await;
                    }
                    return Ok(());
                }

                // Not held locally: try the cross-instance relay, else honor the
                // ignore flag / surface SESSION_NOT_FOUND.
                let delivered = relay_or_not_found(
                    &self.peer_relay,
                    to,
                    &from_connection_id,
                    signaling_model,
                    ignore_not_found,
                )
                .await?;
                if delivered && let Some(observer) = &self.forward_lifecycle_observer {
                    observer
                        .on_delivered(&self.connection_state, signaling_model)
                        .await;
                }
                Ok(())
            }
        }
    }

    /// Handle incoming signaling message
    pub async fn handle_message(
        &mut self,
        text: ByteString,
    ) -> Result<MessageControl, DeskSignalFacadeError> {
        self.connection_state.ensure_active()?;
        log::debug!("Received signaling text: {} bytes", text.len());
        let signaling_model = serde_json::from_str::<SignalingModel>(&text)?;
        if let Some(target) = self.terminal_target_connection_id.as_deref()
            && !terminal_socket_accepts(&signaling_model, target)
        {
            return self
                .refuse_inbound(
                    &signaling_model,
                    DeskErrorCode::PERMISSION_ERROR,
                    "terminal connections carry only terminal input",
                )
                .await;
        }
        let is_browser =
            self.connection_state.model.peer.remote_desk_type == RemoteDeskTypeEnum::Browser;
        let role = contracts::signaling_role(signaling_model.signaling_type);
        if is_browser && role == contracts::SignalingRole::Response {
            return DeskSignalFacadeError::custom_error(
                DeskErrorCode::PERMISSION_ERROR,
                "browser connections cannot originate response-only signaling types",
            );
        }
        // Prevent browsers (CookieAuth and CodeSession alike) from spoofing
        // `response_state` on non-response frames to bypass request checks.
        if is_browser && signaling_model.response_state.is_some() {
            return self
                .refuse_inbound(
                    &signaling_model,
                    DeskErrorCode::PERMISSION_ERROR,
                    "browser connections cannot attach response_state to non-response frames",
                )
                .await;
        }
        // Frames routed to an installed control authorizer are lock-checked by
        // that authorizer after it decides ownership; every other frame keeps
        // the generic pre-check here.
        let lock_checked_by_authorizer = self.control_authorizer.is_some()
            && is_control_authorizer_frame(signaling_model.signaling_type);
        if !lock_checked_by_authorizer
            && role != contracts::SignalingRole::Response
            && remote_access_frame_requires_unlocked(signaling_model.signaling_type)
            && let Some(authorizer) = self.remote_access_admission_authorizer.clone()
        {
            match authorizer
                .authorize(
                    &self.connection_state,
                    &self.connection_map,
                    &signaling_model,
                )
                .await
            {
                RemoteAccessAdmissionOutcome::Allow => {}
                RemoteAccessAdmissionOutcome::Reject { code, message } => {
                    return self.refuse_inbound(&signaling_model, code, &message).await;
                }
            }
        }
        let mut control = MessageControl::Continue;
        match signaling_model.signaling_type {
            SignalingType::ScheduledTasksManaged => {
                return self
                    .refuse_inbound(
                        &signaling_model,
                        DeskErrorCode::PERMISSION_ERROR,
                        "task management responses may only originate from the central server",
                    )
                    .await;
            }
            SignalingType::SendHeartbeat => {
                let (response, should_close) = match &self.credential_policy {
                    CredentialPolicy::Plain => (
                        SignalingModel::success_response::<()>(
                            &signaling_model.request_id,
                            SignalingType::HeartbeatAcknowledged,
                            None,
                            Some(self.connection_state.model.connection_id.clone()),
                            None,
                        )?,
                        false,
                    ),
                    CredentialPolicy::ManagerToken(authorizer) => {
                        match authorizer
                            .authorize_heartbeat(&self.connection_state)
                            .await
                        {
                            CredentialHeartbeatOutcome::Proof(proof) => (
                                SignalingModel::success_response(
                                    &signaling_model.request_id,
                                    SignalingType::HeartbeatAcknowledged,
                                    None,
                                    Some(self.connection_state.model.connection_id.clone()),
                                    Some(&proof),
                                )?,
                                false,
                            ),
                            CredentialHeartbeatOutcome::TerminalRevoked(reason) => {
                                log::warn!(
                                    "Manager credential terminally revoked for connection {}: \
                                     {reason:?}",
                                    self.connection_state.model.connection_id
                                );
                                (
                                    SignalingModel::error(
                                        &signaling_model.request_id,
                                        SignalingType::HeartbeatAcknowledged,
                                        None,
                                        Some(
                                            self.connection_state.model.connection_id.clone(),
                                        ),
                                        DeskErrorCode::MANAGER_CREDENTIAL_REVOKED,
                                        "Manager credential is no longer valid",
                                    )?,
                                    true,
                                )
                            }
                            CredentialHeartbeatOutcome::Suspended(reason) => {
                                log::warn!(
                                    "Manager credential suspended for connection {}: {reason:?}",
                                    self.connection_state.model.connection_id
                                );
                                (
                                    SignalingModel::error(
                                        &signaling_model.request_id,
                                        SignalingType::HeartbeatAcknowledged,
                                        None,
                                        Some(
                                            self.connection_state.model.connection_id.clone(),
                                        ),
                                        DeskErrorCode::MANAGER_CREDENTIAL_SUSPENDED,
                                        "Manager credential is temporarily unavailable",
                                    )?,
                                    true,
                                )
                            }
                            CredentialHeartbeatOutcome::VersionRejected { message } => {
                                log::warn!(
                                    "Manager client version rejected on heartbeat for connection {}",
                                    self.connection_state.model.connection_id
                                );
                                (
                                    SignalingModel::error(
                                        &signaling_model.request_id,
                                        SignalingType::HeartbeatAcknowledged,
                                        None,
                                        Some(
                                            self.connection_state.model.connection_id.clone(),
                                        ),
                                        DeskErrorCode::CLIENT_VERSION_REJECTED,
                                        &message,
                                    )?,
                                    true,
                                )
                            }
                            CredentialHeartbeatOutcome::SnapshotStale
                            | CredentialHeartbeatOutcome::BackendUnavailable => (
                                SignalingModel::success_response::<()>(
                                    &signaling_model.request_id,
                                    SignalingType::HeartbeatAcknowledged,
                                    None,
                                    Some(
                                        self.connection_state.model.connection_id.clone(),
                                    ),
                                    None,
                                )?,
                                false,
                            ),
                        }
                    }
                };
                self.connection_state
                    .session
                    .write()
                    .await
                    .text(serde_json::to_string(&response)?)
                    .await?;
                if should_close {
                    control = MessageControl::Close;
                }
            }
            SignalingType::HeartbeatAcknowledged => {
                log::warn!(
                    "Received server-originated heartbeat response from client {}; dropping",
                    self.connection_state.model.connection_id
                );
            }
            SignalingType::FetchConnections => {
                let resolved = match &self.fetch_connections_resolver {
                    Some(resolver) => {
                        match signaling_model.get_data_with_default::<FetchConnectionsScope>() {
                            Ok(scope) => resolver.resolve(&self.connection_state, scope).await,
                            Err(_) => DeskSignalFacadeError::custom_error(
                                DeskErrorCode::INVALID_PARAMS,
                                "Invalid connection scope",
                            ),
                        }
                    }
                    None => DeskSignalFacadeError::custom_error(
                        DeskErrorCode::PERMISSION_ERROR,
                        "Connection listing is not permitted",
                    ),
                };
                let response = match resolved {
                    Ok(models) => {
                        let connection_list = ConnectionsFetchedData {
                            current_connection_id: self.connection_state.model.connection_id.clone(),
                            connection_map: models
                                .into_iter()
                                .map(|model| (model.connection_id.clone(), model))
                                .collect(),
                        };
                        SignalingModel::success_response(
                            &signaling_model.request_id,
                            SignalingType::ConnectionsFetched,
                            None,
                            None,
                            Some(&connection_list),
                        )?
                    }
                    Err(error) => {
                        let code = match error {
                            DeskSignalFacadeError::CustomError(error) => error.error_code,
                            _ => DeskErrorCode::SYSTEM_ERROR,
                        };
                        SignalingModel::error(
                            &signaling_model.request_id,
                            SignalingType::ConnectionsFetched,
                            None,
                            None,
                            code,
                            "Connection listing failed",
                        )?
                    }
                };
                self.connection_state.send_response(None, &response).await?;
            }
            SignalingType::ConnectionsFetched => {
                log::warn!(
                    "Received connection list signaling type: {}, it should not be received",
                    signaling_model.signaling_type
                );
            }
            SignalingType::ConnectionRemoved => {
                // ConnectionRemoved is server → peer only — emitted from
                // `SignalingHandler::drop` via
                // `broadcast_connection_removed_to_servers`. A client
                // sending it inbound is a protocol error; swallow with
                // a warning so daemon-side cleanup state can't be
                // forged.
                log::warn!(
                    "Received connection removed signaling type from client {}, ignoring",
                    self.connection_state.model.connection_id
                );
            }
            SignalingType::SendTerminalInput => {
                let from_connection_id = &self.connection_state.model.connection_id;
                if role != contracts::SignalingRole::Response
                    && !self
                        .connection_state
                        .terminal_connection_ids
                        .read()
                        .await
                        .contains(from_connection_id)
                {
                    return DeskSignalFacadeError::custom_error(
                        DeskErrorCode::SYSTEM_ERROR,
                        &format!(
                            "Connection {} is not a terminal, can not send data to terminal",
                            from_connection_id
                        ),
                    );
                }
                self.forward_to_peer(&signaling_model, false).await?;
            }
            SignalingType::ResizeTerminal => {
                let from_connection_id = &self.connection_state.model.connection_id;
                if role != contracts::SignalingRole::Response
                    && !self
                        .connection_state
                        .terminal_connection_ids
                        .read()
                        .await
                        .contains(from_connection_id)
                {
                    return DeskSignalFacadeError::custom_error(
                        DeskErrorCode::SYSTEM_ERROR,
                        &format!(
                            "Connection {} is not a terminal, can not resize terminal",
                            from_connection_id
                        ),
                    );
                }
                self.forward_to_peer(&signaling_model, false).await?;
            }

            SignalingType::TerminalOutputProduced | SignalingType::TerminalClosed => {
                self.forward_to_peer(&signaling_model, true).await?;
            }

            SignalingType::IceCandidate => {
                let fallback_ip = self
                    .connection_state
                    .model
                    .ip
                    .as_deref()
                    .and_then(parse_ip_from_peer_addr);
                if let Some(ip) = fallback_ip.map(|ip| {
                    if ip.is_ipv6() && ip.is_loopback() {
                        IpAddr::from([127, 0, 0, 1])
                    } else {
                        ip
                    }
                }) && let Some(rewritten) = rewrite_mdns_candidate_with_ip(&signaling_model, ip)
                {
                    self.forward_to_peer(&rewritten, false).await?;
                    return Ok(MessageControl::Continue);
                }
                self.forward_to_peer(&signaling_model, false).await?;
            }

            SignalingType::RequestRemoteAccess => {
                if self.connection_state.lifecycle.is_rejecting_new_sessions() {
                    return self
                        .refuse_inbound(
                            &signaling_model,
                            DeskErrorCode::CLIENT_VERSION_REJECTED,
                            "Client version is rejected",
                        )
                        .await;
                }
                // Stamp the trusted capability ceiling (owner → none / grant →
                // ceiling / neither → default-deny) before relaying. With no
                // authorizer the frame relays unstamped.
                let to_forward = if let Some(authorizer) = self.request_remote_authorizer.clone() {
                    match authorizer
                        .authorize(&self.connection_state, &self.connection_map, &signaling_model)
                        .await
                    {
                        RequestRemoteOutcome::Forward(m) => m,
                        RequestRemoteOutcome::Reject { code, message } => {
                            return self.refuse_inbound(&signaling_model, code, &message).await;
                        }
                    }
                } else {
                    signaling_model.clone()
                };
                // Only an authorized request may freeze a consumer and receive a
                // manager-issued credential. Failure degrades to P2P/STUN.
                let ice_server = build_request_remote_ice(
                    &signaling_model,
                    &self.connection_state.model.connection_id,
                    self.connection_state.auth_context.user_id.unwrap_or(0),
                    self.turn.as_ref(),
                    REQUEST_REMOTE_TURN_TTL_SECS,
                )
                .await;
                let to_forward = rebuild_request_remote_with_ice(&to_forward, ice_server)?;
                self.forward_to_peer(&to_forward, false).await?;
            }

            SignalingType::RemoteAccessInitialized => {
                // A typed business failure has no initialization payload. Forward
                // it before attempting success-only parsing/TURN injection so the
                // controller receives errors such as ACTION_NEED_RETRY instead of
                // a locally synthesized BLANK_SIGNALING_DATA failure.
                if signaling_model
                    .response_state
                    .as_ref()
                    .is_some_and(|state| !state.is_success())
                {
                    self.forward_to_peer(&signaling_model, false).await?;
                    return Ok(MessageControl::Continue);
                }

                let mut ice_server = None;
                if let Some(turn) = &self.turn
                    && let Some(peer_request) = build_remote_session_peer_request(
                        &signaling_model,
                        &self.connection_state.model.connection_id,
                        self.connection_state.client_id.clone(),
                        REQUEST_REMOTE_TURN_TTL_SECS,
                    )
                {
                    let candidate = turn
                        .get_remote_session_peer_ice_servers(&peer_request)
                        .await;
                    if candidate.as_ref().is_some_and(|ice| !ice.urls.is_empty()) {
                        ice_server = Some(candidate);
                    } else {
                        log::warn!(
                            "Skipping TURN ICE: no frozen session for request {}",
                            signaling_model.request_id
                        );
                    }
                }
                let new_signaling_model =
                    rebuild_remote_access_initialized_with_ice(&signaling_model, ice_server.flatten())?;
                self.forward_to_peer(&new_signaling_model, false).await?;
            }
            // Owner-plane device-management frames. These carry no capability
            // ceiling and are meaningful only for the target device's owner
            // (system info, virtual-display mode change). In the manager a
            // `CookieAuth` browser is owner or grant-holder depending on the
            // target, so the owner-plane authorizer default-denies any non-owner
            // (a capped grant-holder must never reach them) before relaying. The
            // signal server leaves the authorizer unset; its own code-session
            // denial in `forward_to_peer` (`is_owner_plane_management_frame`)
            // still applies, so its behaviour is unchanged. Kept in lock-step with
            // `is_owner_plane_management_frame`.
            SignalingType::GetSystemInfo | SignalingType::ChangeDisplaySettings => {
                if let Some(authorizer) = self.owner_plane_authorizer.clone() {
                    match authorizer
                        .authorize(
                            &self.connection_state,
                            &self.connection_map,
                            &signaling_model,
                        )
                        .await
                    {
                        OwnerPlaneOutcome::Allow => {}
                        OwnerPlaneOutcome::Reject { code, message } => {
                            return DeskSignalFacadeError::custom_error(code, &message);
                        }
                    }
                }
                self.forward_to_peer(&signaling_model, false).await?;
            }

            // Owner-plane responses are outbound-only and must pass the same
            // manager fence as their requests. The manager verifies the bound
            // host, expected response type, request id, and original browser;
            // the OSS signal keeps its existing direct relay behavior.
            SignalingType::SystemInfoRetrieved | SignalingType::DisplaySettingsChanged => {
                if let Some(authorizer) = self.owner_plane_authorizer.clone() {
                    match authorizer
                        .authorize(
                            &self.connection_state,
                            &self.connection_map,
                            &signaling_model,
                        )
                        .await
                    {
                        OwnerPlaneOutcome::Allow => {}
                        OwnerPlaneOutcome::Reject { code, message } => {
                            return DeskSignalFacadeError::custom_error(code, &message);
                        }
                    }
                }
                self.forward_to_peer(&signaling_model, false).await?;
            }

            // Forwarding types
            SignalingType::Offer
            | SignalingType::Answer
            | SignalingType::RequireControl
            | SignalingType::ControlAccepted
            | SignalingType::ControlDenied
            | SignalingType::ReleaseControl
            | SignalingType::ControlReleased
            | SignalingType::CloseRemoteSession
            | SignalingType::ApplyRemoteSessionSettings
            | SignalingType::RemoteSessionSettingsApplied
            | SignalingType::UpdateAdaptiveVideoQuality
            | SignalingType::SystemAudioCaptureStateChanged
            | SignalingType::ListFiles
            | SignalingType::FilesListed
            | SignalingType::DeleteFile
            | SignalingType::FileDeleted
            | SignalingType::CreateDirectory
            | SignalingType::DirectoryCreated
            | SignalingType::ListTerminalCommands
            | SignalingType::TerminalCommandsListed
            | SignalingType::SetPrivateScreenVisibility
            | SignalingType::PrivateScreenVisibilitySet
            | SignalingType::PrivateScreenStateChanged
            | SignalingType::TerminalStarted
            | SignalingType::AudioPlaybackFailed
            | SignalingType::MediaPipelineStateChanged
            | SignalingType::MediaCapabilitiesStateChanged
            | SignalingType::RetryMediaPipeline
            | SignalingType::MediaPipelineRetryCompleted
            | SignalingType::DesktopSwitching
            | SignalingType::DesktopReady
            // AI host → control-end responses are plain relayed types (no
            // authorization injection on the reply path).
            | SignalingType::AgentCapabilityCompleted
            | SignalingType::AiAgentProgressChanged
            | SignalingType::AiAgentUpdated
            | SignalingType::AiAgentCapabilitiesUpdated
            | SignalingType::AiAgentContextUpdated
            | SignalingType::AiAgentObjectContextUpdated
            | SignalingType::AiAgentSessionSelected
            | SignalingType::DocumentPreviewPageUpdated
            | SignalingType::TerminalCompletionsGenerated
            | SignalingType::ExecutionPreviewGenerated
            | SignalingType::ExecutionCompleted
            => {
                // Generic forwarding
                self.forward_to_peer(&signaling_model, false).await?;
            }

            // Browser-owned executions carry a browser target and relay there.
            // Centrally-owned edge executions intentionally carry no peer target:
            // their authoritative result is consumed by the central observer, so
            // lifecycle progress is advisory and must not be forwarded to `None`.
            SignalingType::ExecutionProgressUpdated => {
                if signaling_model.to_connection_id.is_some() {
                    self.forward_to_peer(&signaling_model, false).await?;
                } else {
                    log::trace!(
                        "Received central ExecLifecycle for {}, no peer relay needed",
                        signaling_model.request_id
                    );
                }
            }

            // A state reply answers either a browser's query or the manager's own
            // reconcile. A browser-initiated query carries the browser as the
            // reply's target, so it relays there; a reconcile the manager issued
            // has no peer target, and its answer is consumed here instead of being
            // forwarded to no one. The signal server has no reconcile consumer, so
            // an unrouted reply is simply dropped.
            SignalingType::ExecutionStateReported => {
                if signaling_model.to_connection_id.is_some() {
                    self.forward_to_peer(&signaling_model, false).await?;
                } else if let Some(observer) = self.exec_state_reply_observer.clone() {
                    observer
                        .on_exec_state_reply(&self.connection_state, &signaling_model)
                        .await;
                }
            }

            SignalingType::QueryComputerActionTurn => {
                // Host-only and never peer-relayed. The observer checks the
                // authenticated owner/device before reading persisted state.
                if signaling_model.to_connection_id.is_none()
                    && let Some(observer) = self.computer_action_observer.clone()
                {
                    observer.on_computer_action_lifecycle(&self.connection_state, &signaling_model).await;
                }
            }
            SignalingType::ComputerActionTurnStatus => {
                // A central-only response cannot be originated by a client.
            }
            SignalingType::ComputerActionStarted
            | SignalingType::ComputerActionCompleted
            | SignalingType::ComputerActionStateReported => {
                if signaling_model.to_connection_id.is_some() {
                    self.forward_to_peer(&signaling_model, false).await?;
                } else if let Some(observer) = self.computer_action_observer.clone() {
                    observer
                        .on_computer_action_lifecycle(
                            &self.connection_state,
                            &signaling_model,
                        )
                        .await;
                } else {
                    log::trace!(
                        "Received centrally-owned Computer Use lifecycle frame {}, no peer relay registered yet",
                        signaling_model.request_id
                    );
                }
            }
            SignalingType::ComputerActionPayloadStaged => {
                // Staged payload acks belong strictly to the central staging waiter.
                if signaling_model.to_connection_id.is_none() {
                    staged_computer_payload::global_hub()
                        .on_payload_staged(&self.connection_state, &signaling_model);
                }
            }

            SignalingType::InputSnapshotPrepared | SignalingType::InputSnapshotSealed | SignalingType::InputSnapshotQueried | SignalingType::FileRecoveryManaged => {
                // Recovery material is consumed only by an authenticated central waiter.
                // Never relay a device-provided destination to an arbitrary browser.
                if let Some(observer) = self.file_recovery_observer.clone() {
                    observer.on_file_recovery_reply(&self.connection_state, &signaling_model).await;
                }
            }
            SignalingType::ComputerUseReadinessUpdated => {
                if let Some(observer) = self.computer_use_readiness_observer.clone() {
                    observer
                        .on_computer_use_readiness(
                            &self.connection_state,
                            &signaling_model,
                        )
                        .await;
                }
            }
            SignalingType::VerifyDesktopObservation => {
                // Central host → daemon only (`ServerInternal`). A client sending
                // it inbound is a protocol error and is dropped fail closed.
                log::warn!(
                    "Received VerifyDesktopObservation from client {}, ignoring",
                    self.connection_state.model.connection_id
                );
            }
            SignalingType::InterruptDesktopActions => {
                log::warn!("Ignoring inbound central-only desktop interruption");
            }
            SignalingType::DesktopActionsInterrupted => {
                if let Some(observer) = self.desktop_observation_observer.clone() {
                    observer.on_desktop_actions_interrupted(&self.connection_state,&signaling_model).await;
                }
            }
            SignalingType::DisplayCollaborationAnnotation => {
                // Central host → daemon only. A client sending it inbound is a
                // protocol error and is dropped fail closed.
                log::warn!(
                    "Received DisplayCollaborationAnnotation from client {}, ignoring",
                    self.connection_state.model.connection_id
                );
            }
            SignalingType::DesktopObservationVerified => {
                if let Some(observer) = self.desktop_observation_observer.clone() {
                    observer
                        .on_desktop_observation_verified(
                            &self.connection_state,
                            &signaling_model,
                        )
                        .await;
                }
            }
            SignalingType::DesktopObservationStateChanged => {
                if let Some(observer) = self.desktop_observation_observer.clone() {
                    observer
                        .on_desktop_observation_state_changed(
                            &self.connection_state,
                            &signaling_model,
                        )
                        .await;
                }
            }
            SignalingType::CollaborationAnnotationDisplayed => {
                if let Some(observer) = self.desktop_observation_observer.clone() {
                    observer
                        .on_collaboration_annotation_displayed(
                            &self.connection_state,
                            &signaling_model,
                        )
                        .await;
                }
            }

            // AI audit event (host → manager only). Consumed by the manager's
            // audit observer for persistence; never relayed to a peer (it must
            // not re-enter the control-end broadcast lane). Ignored where no
            // observer is attached (the signal server).
            SignalingType::ReportAiAuditEvent => {
                if let Some(observer) = self.audit_observer.clone() {
                    observer
                        .on_audit_event(&self.connection_state, &signaling_model)
                        .await;
                }
            }

            // AI control-end → host request frames (`is_control_authorizer_frame`).
            // With a control authorizer installed they pass through the host's
            // central policy decision point, which checks ownership, then the
            // remote-access lock, then authorizes and wraps them in an
            // `AuthorizedControlPayload`; without one they relay unwrapped.
            //
            // `DiagnoseCancel` is included so the manager can run it centrally:
            // diagnosis is orchestrated on the manager (thin-edge model), so a
            // start-over/abort must cancel the manager's pending collection and
            // record the cancellation rather than be relayed to a host that has
            // no diagnose task. With no authorizer (signal server) it relays to
            // the host that is running the diagnosis, exactly like before.
            // `ResolveExec` is included so the manager can consume an agentic exec
            // approval centrally (it owns the durable work item). A host exec's
            // ResolveExec is relayed unwrapped by the authorizer (`Forward`); with no
            // authorizer (signal server) it relays plainly, exactly like before.
            SignalingType::InvokeAgentCapability
            | SignalingType::GenerateTerminalCompletions
            | SignalingType::PreviewExecution
            // `ExecControl` acts on a command that is already running, so it goes
            // through the authorizer rather than relaying: stopping someone else's
            // execution is a decision, and one that has to be recorded.
            | SignalingType::ControlExecution
            | SignalingType::ResolveExecution
            | SignalingType::DispatchComputerAction
            | SignalingType::CancelComputerAction
            | SignalingType::QueryComputerActionState
            | SignalingType::AskAiAgent
            | SignalingType::CancelAiAgent
            | SignalingType::GetAiAgentCapabilities
            | SignalingType::UpdateAiAgentContext
            | SignalingType::UpdateAiAgentObjectContext
            | SignalingType::SelectAiAgentSession
            | SignalingType::RequestDocumentPreviewPage
            | SignalingType::ManageScheduledTasks
            | SignalingType::PrepareInputSnapshot | SignalingType::SealInputSnapshot | SignalingType::QueryInputSnapshot | SignalingType::ManageFileRecovery
            | SignalingType::StageComputerActionPayload => {
                let to_forward = if let Some(authorizer) = self.control_authorizer.clone() {
                    match authorizer
                        .authorize(
                            &self.connection_state,
                            &self.connection_map,
                            &signaling_model,
                            self.remote_access_admission_authorizer.as_deref(),
                        )
                        .await
                    {
                        ControlFrameOutcome::Forward(m) => m,
                        ControlFrameOutcome::Reject { code, message } => {
                            return self.refuse_inbound(&signaling_model, code, &message).await;
                        }
                        // The authorizer ran the frame itself (manager-side
                        // orchestration); nothing is relayed to the host.
                        ControlFrameOutcome::Handled => return Ok(MessageControl::Continue),
                    }
                } else {
                    if signaling_model.signaling_type == SignalingType::ManageScheduledTasks {
                        return DeskSignalFacadeError::custom_error(
                            DeskErrorCode::FEATURE_UNAVAILABLE,
                            "central scheduler is unavailable",
                        );
                    }
                    signaling_model
                };
                self.forward_to_peer(&to_forward, false).await?;
            }

            SignalingType::SyncCommandTemplates => {
                // Manager → daemon only, originated server-side and written
                // directly to the desk-server's session. A client sending it
                // inbound to the signaling server is a protocol error; swallow
                // it so a control end cannot forge a template sync.
                log::warn!(
                    "Received command-template sync from client {}, ignoring",
                    self.connection_state.model.connection_id
                );
            }
            SignalingType::SyncCommandBlocklist => {
                // Manager → daemon only, originated server-side and written
                // directly to the desk-server's session. A client sending it
                // inbound to the signaling server is a protocol error; swallow
                // it so a control end cannot forge a blocklist sync.
                log::warn!(
                    "Received command-blocklist sync from client {}, ignoring",
                    self.connection_state.model.connection_id
                );
            }
            SignalingType::ExecuteEdgePlan => {
                // Central host → daemon only, originated server-side and written
                // directly to the desk-server's session (the central host is the PDP).
                // A client sending it inbound to the signaling server is a
                // protocol error; swallow it so a control end cannot forge a
                // sealed execution plan.
                log::warn!(
                    "Received edge-exec request from client {}, ignoring",
                    self.connection_state.model.connection_id
                );
            }
            SignalingType::InvokeRemoteTool => {
                // Manager owner instance → daemon only, written directly to the
                // desk-server's session. A client sending it inbound to the
                // signaling server is a protocol error; swallow it so a control end
                // cannot forge a remote tool invocation.
                log::warn!(
                    "Received remote-tool request from client {}, ignoring",
                    self.connection_state.model.connection_id
                );
            }
            SignalingType::RemoteToolOutputUpdated => {
                // Desk-server daemon → manager only. Consumed by the manager
                // remote-tool pending store; never relayed to a peer. Ignored where
                // no remote-tool consumer is attached (the signal server).
                if let Some(observer) = self.remote_tool_observer.clone() {
                    observer
                        .on_remote_tool_response(&self.connection_state, &signaling_model)
                        .await;
                }
            }
            SignalingType::EdgeExecutionCompleted => {
                // Desk-server daemon → central host only. Consumed by the central
                // execution pending store; never relayed to a peer (it must not
                // re-enter the control-end broadcast lane). Ignored where no
                // execution consumer is attached. The daemon writes the same
                // per-attempt id into the frame and the payload; a frame whose
                // ids disagree is dropped before it can settle a pending attempt.
                if let Some(observer) = self.edge_exec_observer.clone() {
                    let payload_request_id = signaling_model
                        .get_raw_data()
                        .as_ref()
                        .and_then(|data| data.get("request_id"))
                        .and_then(serde_json::Value::as_str);
                    if payload_request_id == Some(signaling_model.request_id.as_str()) {
                        observer
                            .on_edge_exec_result(&self.connection_state, &signaling_model)
                            .await;
                    } else {
                        log::warn!(
                            "Dropping edge-exec result from client {}: frame request_id does not match its payload",
                            self.connection_state.model.connection_id
                        );
                    }
                }
            }
            SignalingType::Error => {
                log::warn!("Received client error frame");
            }
            SignalingType::Unknown => {
                log::warn!("Received unknown signaling type");
            }
            SignalingType::StartTerminal | SignalingType::CloseTerminal => {
                // This not send by client, it is send by signal server, so it is not need to handle, and should not be received
                log::warn!(
                    "Received start/close terminal signaling type: {}, it should not be received",
                    signaling_model.signaling_type
                );
            }
            SignalingType::RequestSupportCode => {
                // Host (desk server) → central brain: mint a support code for the
                // requesting connection's device and push it back. Consumed by the
                // manager's minter; ignored where none is attached (a plain signal
                // never mints support codes).
                if let Some(minter) = self.support_code_minter.clone() {
                    minter
                        .on_request_support_code(&self.connection_state, &signaling_model)
                        .await;
                }
            }
            SignalingType::RevokeSupportCode => {
                // Host (desk server) → central brain: the local user ended support;
                // revoke the code so it can no longer be redeemed. Consumed by the
                // manager (which verifies ownership first); ignored elsewhere.
                if let Some(minter) = self.support_code_minter.clone() {
                    minter
                        .on_revoke_support_code(&self.connection_state, &signaling_model)
                        .await;
                }
            }
            SignalingType::UpdateRemoteAccessLock => {
                if let Some(controller) = self.host_remote_access_controller.clone() {
                    controller
                        .on_lock_request(&self.connection_state, &signaling_model)
                        .await;
                }
            }
            SignalingType::TerminateRemotePeer => {
                if let Some(controller) = self.host_remote_access_controller.clone() {
                    controller
                        .on_terminate_peer_request(&self.connection_state, &signaling_model)
                        .await;
                }
            }
            SignalingType::RemoteAccessLockUpdated
            | SignalingType::RemotePeerTerminationResolved => {
                log::warn!(
                    "Received server-originated remote-access ack from client {}; dropping",
                    self.connection_state.model.connection_id
                );
            }
            SignalingType::SupportCodeIssued => {
                // Manager → host only (the issued support code, pushed over the
                // host's regular `Server` upstream). It is server-originated, so a
                // connection sending it inbound is misbehaving; drop it.
                log::warn!(
                    "Received SupportCodeIssued from a client; it is server-originated and must \
                     not be sent inbound — dropping"
                );
            }
            SignalingType::RevokeAccessGrant => {
                // Manager → host only (a grant-session teardown pushed after a
                // dial-code regeneration). It is server-originated, so a connection
                // sending it inbound is misbehaving; drop it.
                log::warn!(
                    "Received RevokeAccessGrant from a client; it is server-originated and must \
                     not be sent inbound — dropping"
                );
            }
            SignalingType::UpdateAiAgentSettings => {
                log::warn!(
                    "Received UpdateAiAgentSettings from a client; it is server-originated \
                     and must not be sent inbound — dropping"
                );
            }
        }
        Ok(control)
    }

    pub async fn binary(&mut self, bin: Bytes) -> Result<(), DeskSignalFacadeError> {
        self.connection_state.ensure_active()?;
        let Some(observer) = self.binary_frame_observer.clone() else {
            return DeskSignalFacadeError::custom_error(
                DeskErrorCode::INVALID_PARAMS,
                "binary signaling frames are not enabled on this connection",
            );
        };
        observer.on_binary_frame(&self.connection_state, bin).await
    }

    pub async fn ping(&mut self, bin: Bytes) -> Result<(), DeskSignalFacadeError> {
        self.connection_state
            .session
            .write()
            .await
            .pong(&bin)
            .await?;
        Ok(())
    }

    pub async fn do_handle_signaling(
        &mut self,
        stream: AggregatedMessageStream,
    ) -> Result<(), DeskSignalFacadeError> {
        let result = self.handle_stream(stream).await;
        cleanup_connection(&self.connection_state, &self.connection_map).await;
        result
    }

    async fn handle_stream(
        &mut self,
        mut stream: AggregatedMessageStream,
    ) -> Result<(), DeskSignalFacadeError> {
        let lifecycle = self.connection_state.lifecycle.clone();
        let session = self.connection_state.session.clone();
        let mut probe = tokio::time::interval_at(
            tokio::time::Instant::now() + TRANSPORT_PROBE_INTERVAL,
            TRANSPORT_PROBE_INTERVAL,
        );
        probe.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let msg = tokio::select! {
                biased;
                () = lifecycle.retired() => break,
                msg = next_inbound_frame(&mut stream, &session, &mut probe) => match msg {
                    Some(msg) => msg,
                    None => break,
                },
            };
            if lifecycle.is_retired() {
                break;
            }

            match msg {
                Ok(AggregatedMessage::Text(text)) => {
                    // echo text message
                    match self.handle_message(text).await {
                        Ok(MessageControl::Continue) => {}
                        Ok(MessageControl::Close) => {
                            close_connection(&self.connection_state).await;
                            break;
                        }
                        Err(error) => {
                            // Only the code: messages can quote raw frames,
                            // which signaling logs must not carry.
                            let code = match &error {
                                DeskSignalFacadeError::CustomError(error) => {
                                    error.error_code.code()
                                }
                                _ => DeskErrorCode::SYSTEM_ERROR.code(),
                            };
                            log::error!("Error handling signaling message: error_code={code}");
                        }
                    }
                }

                Ok(AggregatedMessage::Binary(bin)) => {
                    if self.binary(bin).await.is_err() {
                        log::error!("Error handling binary message");
                        close_connection(&self.connection_state).await;
                        break;
                    }
                }

                Ok(AggregatedMessage::Ping(msg)) => {
                    // respond to PING frame with PONG frame
                    self.ping(msg).await?;
                }
                Ok(AggregatedMessage::Pong(_)) => {
                    // ignore PONG frames
                }
                Ok(AggregatedMessage::Close(_)) => {
                    log::info!("WS close frame received");
                    break;
                }
                Err(_) => {
                    log::error!("WS transport error");
                    break;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

pub mod approval_trace;
