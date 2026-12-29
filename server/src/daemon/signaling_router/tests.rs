use super::*;
use crate::daemon::upstreams::TestUpstream;

/// Route one already decoded frame from the test socket. The connection loop
/// performs the browser claim before calling the router in production.
async fn route_from_test_link(
    model: &SignalingModel,
    ctx: &RouterContext,
) -> Result<(), RouterError> {
    if let Some(browser) = &model.from_connection_id {
        ctx.upstreams.claim(browser, "test-center");
    }
    super::route(model, ctx).await
}

mod computer_action;

const TEST_CONNECTION_EPOCH: &str = "test-connection-epoch";

/// Keep virtual-display test cases focused on their mode inputs while
/// serializing the terminal wire shape (which always carries an epoch).
#[derive(Debug, Clone, serde::Deserialize)]
struct ChangeDisplaySettingsPayload {
    width: u32,
    height: u32,
    refresh_hz: u32,
    auto: bool,
}

impl serde::Serialize for ChangeDisplaySettingsPayload {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        desk_signal_facade::model::virtual_display::ChangeDisplaySettingsCommand::Virtual {
            connection_epoch: TEST_CONNECTION_EPOCH.to_string(),
            width: self.width,
            height: self.height,
            refresh_hz: self.refresh_hz,
            auto: self.auto,
        }
        .serialize(serializer)
    }
}

pub(super) async fn make_ctx() -> RouterContext {
    let mut initial_settings = crate::model::settings::Settings::default();
    // Most router tests exercise the capability beneath the product gate. Tests
    // for the gate itself explicitly turn this back off.
    initial_settings.ai_agent.enabled = true;
    let shared = crate::model::settings::SharedSettings::from(initial_settings);
    let settings = web::Data::new(shared);
    let settings_coordinator = Arc::new(
        crate::model::settings_coordinator::SettingsCoordinator::from_settings(
            settings.clone().into_inner(),
        )
        .await,
    );
    let pc_registry = PcRegistry::new();
    let upstreams = pc_registry.upstreams.clone();
    let (worker_mgr, _) = WorkerManager::new(settings.clone(), pc_registry.clone());
    #[cfg(target_os = "linux")]
    worker_mgr.set_wayland_portal_snapshot(desk_wayland_portal::PortalSnapshot {
        phase: desk_wayland_portal::PortalPhase::Ready,
        capabilities: desk_wayland_portal::PortalCapabilities {
            screen_ready: true,
            input_ready: true,
        },
        availability: desk_wayland_portal::PortalAvailability::default(),
        target: Some(desk_wayland_portal::AuthorizationTarget::ScreenAndInput),
        operation_id: None,
        generation: 1,
        restore_token_persisted: false,
        requires_local_action: false,
        reason_code: None,
        reason: None,
    });
    let host_control_hub = Arc::new(HostControlHub::new_local());
    host_control_hub
        .remote_access_gate()
        .initialize_from_store(crate::daemon::remote_access::RemoteAccessState::unlocked(1));
    RouterContext {
        exec_capacity: Arc::new(crate::daemon::exec_capacity::ExecCapacity::new()),
        exec_output_reads: Default::default(),
        upstreams,
        connection_tx: None,
        exec_ledger: Arc::new(
            crate::daemon::exec_ledger::ExecLedger::open_in_memory()
                .await
                .expect("in-memory ledger"),
        ),
        pc_registry,
        admission_origin: crate::daemon::pc_manager::AdmissionOrigin::Local,
        peer_server_api_version: None,
        file_recovery_authority: None,
        manager_credential_link: None,
        exec_pty_link: None,
        receives_secrets: false,
        settings,
        settings_coordinator: Arc::clone(&settings_coordinator),
        policy: crate::model::policy_access::PolicyAccess::authoritative(Arc::clone(
            &settings_coordinator,
        )),
        host_control_hub,
        worker_mgr,
        virtual_display: None,
        physical_display: Arc::new(
            crate::daemon::physical_display::PhysicalDisplaySupervisor::new(),
        ),
        remote_read: None,
        exec_supported: false,
        exec_approvals: Arc::new(crate::daemon::exec_approval::PendingApprovalStore::new()),
        command_templates: Arc::new(crate::daemon::command_templates::CommandTemplateCache::new()),
        command_blocklist: Arc::new(crate::daemon::command_blocklist::CommandBlocklistCache::new()),
        audit: Arc::new(crate::worker::agent::audit_sink::LogAuditSink),
        inbound_authz: None,
        // The proxy forwards every `RequestRemoteAccess` with a validated stamp;
        // router tests default to the owner's.
        inbound_request_remote_authz: Some(owner_stamp()),
        inbound_start_terminal_authz: None,
        edge_exec_pending: Default::default(),
        support_link_state: Arc::new(crate::daemon::support_link_state::SupportLinkState::new()),
    }
}

/// An owner capability stamp: no ceiling, no grant.
fn owner_stamp() -> desk_signal_facade::model::request_remote_authz::RequestRemoteAuthz {
    desk_signal_facade::model::request_remote_authz::RequestRemoteAuthz {
        version: desk_signal_facade::model::request_remote_authz::REQUEST_REMOTE_AUTHZ_VERSION,
        access_ceiling: None,
        grant_session_id: None,
        generation: 0,
        actor: desk_signal_facade::model::request_remote_authz::ActorSummary::unknown(),
        request_id: "owner".to_string(),
        audience: "aud".to_string(),
        expires_at: None,
    }
}

async fn seed_test_desktop_pc(ctx: &RouterContext, connection_id: &str) {
    let request = desk_signal_facade::model::signal::RequestRemoteModel {
        session_target_id: None,
        requested_wayland_control_mode: Some("auto".to_string()),
        purpose: RemoteSessionPurpose::RemoteDesktop,
        ice_servers: vec![],
        grant_session_id: None,
        org_id: None,
    };
    let pc = ctx
        .pc_registry
        .create_for_request_remote(
            connection_id,
            &request,
            &crate::model::settings::Settings::default(),
        )
        .await
        .expect("seed test desktop PC");
    pc.write().await.connection_epoch = TEST_CONNECTION_EPOCH.to_string();
}

mod access_policy;
mod agent;
mod exec_background;
mod exec_confirm;
mod exec_edge;
mod exec_lifecycle;
mod exec_secrets;
mod remote_display;
mod routing;

use agent::{invoke_agent_capability_model, read_outcome};
use routing::{make_ctx_with_attached_supervisor, make_ctx_with_rx, read_response};
