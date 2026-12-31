//! Worker-lifetime Computer Use observation broker.
//!
//! The broker owns the interactive-session incarnation and opaque ObjectRef
//! store. Restarting a worker constructs a new broker, immediately invalidating
//! every prior reference. Typed actions re-resolve those references and run
//! only behind the writer lease, local ceiling, and exact-grant dispatch path.

mod application_catalog;
#[cfg(target_os = "linux")]
mod linux_input_control;
#[cfg(target_os = "linux")]
mod linux_output;
#[cfg(target_os = "linux")]
pub use linux_input_control::LinuxInputControlReceipt;
pub(crate) mod privacy_media;
mod ui_context;
mod ui_platform;
use desk_ipc_protocol::message::UiAncestorTuning;
use privacy_media::is_client_or_remote_jpeg_evidence;
mod ui_retirement;
mod ui_wait;
use crate::model::settings::SharedSettings;
use crate::user_home;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod docx;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod pptx;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod xlsx;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration as StdDuration, Instant as StdInstant};

use desk_agent_protocol::browser_control::{
    BrowserActionRequest, BrowserActionResult, BrowserAdapterRef, BrowserEngineKind,
    BrowserReadiness, BrowserReadinessReason,
};
use desk_agent_protocol::communication::{
    CommunicationDraftHandoff, OutlookNewComposeHandoffRequest,
};
use desk_agent_protocol::computer_use::{
    COMPUTER_USE_SCHEMA_VERSION, ComputerActionOutput, ComputerUseAdapterKind,
    ComputerUseAdapterRef, ComputerUseCapabilityReadiness, ComputerUseContextReference,
    ComputerUseReadiness, ComputerUseReadinessReason, DesktopSessionInspectOutput,
    DesktopSessionInspectParams, MAX_COMPUTER_USE_INSPECT_BYTES, MAX_COMPUTER_USE_INSPECT_NODES,
    ObjectKind, ObjectRef, RawInputAction, UiInspectOutput, UiInspectParams, UiNodeProjection,
    UiSemanticAction, UiWindowProjection,
};
#[cfg(target_os = "macos")]
use desk_agent_protocol::computer_use::{
    ComputerActionKind, LiveDocumentInspectOutput, LiveDocumentInspectParams,
    LiveDocumentProjection,
};
use desk_agent_protocol::exec::{ExecIdentity, ExecSandboxSupport};
use desk_agent_protocol::{
    AgentError, AgentErrorKind, Capability, OperationOutput, ReadContextOutput, ScreenCaptureParams,
};
#[cfg(target_os = "linux")]
use desk_diagnose_core::ai_agent::LINUX_ATSPI_ADAPTER_ID;
#[cfg(not(target_os = "macos"))]
use desk_diagnose_core::ai_agent::WINDOWS_RAW_INPUT_ADAPTER_ID;
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
use desk_diagnose_core::ai_agent::WINDOWS_UIA_ADAPTER_ID;
use desk_diagnose_core::ai_agent::{
    CURRENT_SCREEN_ADAPTER_ID, DESKTOP_SESSION_ADAPTER_ID, FILE_ARTIFACT_ADAPTER_ID,
    FILE_WORKSPACE_ADAPTER_ID, OUTLOOK_NEW_MAILTO_ADAPTER_VERSION, SPREADSHEET_FILE_ADAPTER_ID,
    SYSTEM_COMMAND_ADAPTER_ID, SYSTEM_DIAGNOSTICS_ADAPTER_ID, TERMINAL_OUTPUT_ADAPTER_ID,
    ai_agent_edge_adapter_registry, valid_raw_input_adapter_for_platform,
};
#[cfg(target_os = "macos")]
use desk_diagnose_core::ai_agent::{
    IWORK_ADAPTER_VERSION, MACOS_ACCESSIBILITY_ADAPTER_ID, MACOS_RAW_INPUT_ADAPTER_ID,
};

use crate::model::settings::ComputerUseSettings;

use super::browser_extension_bridge::{BrowserExtensionBridgeError, BrowserExtensionBroker};
use super::computer_use_writer::{
    InputPreemptionSource, WriterLeaseCoordinator, WriterLeaseRequest, WriterLeaseScope,
    WriterLeaseState,
};

// Raw input observations are short lived.
const RAW_INPUT_OBSERVATION_TTL_SECS: i64 = 300;
const READINESS_VALIDITY_SECS: i64 = 60;
const MAX_UI_INSPECT_DEPTH: u16 = 16;
const MAX_OBJECT_REFS: usize = 8_192;
#[cfg(any(test, target_os = "macos"))]
const MAX_FRONT_DOCUMENT_PLACEHOLDERS: usize = 64;
#[cfg(target_os = "macos")]
const MAX_RAW_INPUT_OBSERVATIONS: usize = 64;
const SCREEN_CAPTURE_MIN_INTERVAL: StdDuration = StdDuration::from_secs(2);

#[cfg(any(test, not(target_os = "linux")))]
fn screen_capture_readiness(
    observation_enabled: bool,
    platform_supported: bool,
    session_ready: bool,
    session_reason: Option<ComputerUseReadinessReason>,
    allow_screen: bool,
) -> (bool, Option<ComputerUseReadinessReason>) {
    // Independent window capture does not use the configured display. Validate
    // a display selection only when admitting an actual full-display request.
    let ready = observation_enabled && platform_supported && session_ready && allow_screen;
    let reason = (!ready).then_some(if !observation_enabled || !allow_screen {
        ComputerUseReadinessReason::DisabledByLocalCeiling
    } else if !platform_supported {
        ComputerUseReadinessReason::UnsupportedPlatform
    } else {
        session_reason.unwrap_or(ComputerUseReadinessReason::NoInteractiveSession)
    });
    (ready, reason)
}

#[cfg(test)]
thread_local! {
    static USER_DOCUMENT_ACCESSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Count each access to user documents on the calling thread.
#[cfg(all(test, target_os = "macos"))]
pub(crate) fn note_user_document_access() {
    USER_DOCUMENT_ACCESSES.with(|count| count.set(count.get() + 1));
}

#[cfg(test)]
pub(crate) fn user_document_accesses() -> usize {
    USER_DOCUMENT_ACCESSES.with(std::cell::Cell::get)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ResolvedObject {
    #[cfg(target_os = "linux")]
    WaylandOutput {
        observation_id: String,
    },
    LaunchTarget {
        identity: desk_agent_protocol::application_launch::ResolvedApplicationIdentity,
    },
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    ReadOnlyDocument,
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    ExcelBatch {
        source_file: ObjectRef,
        source_sha256: String,
        source_byte_len: u64,
        sheet_name: String,
        cell_address: String,
    },
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    WordBatch {
        source_file: ObjectRef,
        source_sha256: String,
        source_byte_len: u64,
    },
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    PowerPointBatch {
        source_file: ObjectRef,
        source_sha256: String,
        source_byte_len: u64,
        slide_number: i64,
    },
    DesktopSession {
        session_id: String,
    },
    Application {
        window_handle: isize,
        scoped_window_id: Option<u32>,
        process_id: u32,
        image_path: String,
        process_started_at: Option<u64>,
    },
    UiElement {
        process_id: u32,
        scoped_window_id: Option<u32>,
        image_path: String,
        fingerprint: String,
    },
    Window {
        process_id: u32,
        scoped_window_id: Option<u32>,
        image_path: String,
        fingerprint: String,
    },
    #[cfg(test)]
    Range {
        document_url_hash: String,
        address: String,
    },
    #[cfg(any(test, target_os = "macos"))]
    /// A live-document reference not yet bound to a document. Readiness
    /// issues it; the first approved read replaces it with the document it
    /// observed.
    FrontDocument {
        application: FrontDocumentApplication,
    },
    #[cfg(any(test, target_os = "macos"))]
    IworkNumbersCell {
        document_identity_sha256: String,
        sheet_name: String,
        table_name: String,
        cell_address: String,
        before_sha256: String,
    },
    #[cfg(any(test, target_os = "macos"))]
    IworkPagesDocument {
        document_identity_sha256: String,
        before_sha256: String,
    },
    #[cfg(target_os = "macos")]
    IworkKeynoteSlide {
        document_identity_sha256: String,
        slide_number: i64,
        title_before_sha256: String,
        notes_before_sha256: String,
    },
}

impl ResolvedObject {
    fn is_front_document(&self) -> bool {
        #[cfg(any(test, target_os = "macos"))]
        {
            matches!(self, Self::FrontDocument { .. })
        }
        #[cfg(not(any(test, target_os = "macos")))]
        {
            false
        }
    }
}

#[cfg(any(test, target_os = "macos"))]
/// The application whose document a placeholder reference stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FrontDocumentApplication {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Numbers,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Pages,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Keynote,
}

struct DocumentPlaceholders {
    numbers: (Option<ObjectRef>, Option<ComputerUseReadinessReason>),
    pages: (Option<ObjectRef>, Option<ComputerUseReadinessReason>),
    keynote: (Option<ObjectRef>, Option<ComputerUseReadinessReason>),
}

#[derive(Clone)]
struct StoredObject {
    snapshot_id: String,
    object_kind: ObjectKind,
    incarnation: String,
    resolved: ResolvedObject,
}

impl StoredObject {
    fn is_file_observation(&self) -> bool {
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        return matches!(
            self.resolved,
            ResolvedObject::ReadOnlyDocument
                | ResolvedObject::ExcelBatch { .. }
                | ResolvedObject::WordBatch { .. }
                | ResolvedObject::PowerPointBatch { .. }
        );
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        false
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReadinessFingerprint {
    server_api_version: i32,
    os: String,
    interactive_user_home: Option<String>,
    interactive_session_incarnation: String,
    local_ceiling_revision: u64,
    exec_sandbox: ExecSandboxSupport,
    exec_identity: ExecIdentity,
    capabilities: Vec<ComputerUseCapabilityReadiness>,
    context_capabilities: Vec<Capability>,
    browser_adapter: Option<BrowserAdapterRef>,
}

#[derive(Debug, Clone)]
struct ReadinessRevisionState {
    fingerprint: ReadinessFingerprint,
    revision: u64,
}

#[derive(Default)]
struct ScreenCaptureGateState {
    in_flight: bool,
    last_started: Option<StdInstant>,
}

#[cfg(target_os = "macos")]
#[derive(Clone)]
struct RecordedRawInputObservation {
    display_ref: String,
    width: u32,
    height: u32,
    dpi_x: u32,
    dpi_y: u32,
    interactive_session_incarnation: String,
    input_epoch: u64,
    expires_at: jiff::Timestamp,
}

pub struct ComputerUseBroker {
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    document_slot: Arc<tokio::sync::Semaphore>,
    #[cfg(target_os = "linux")]
    wayland_frame: Mutex<Option<super::collectors::screen_capture::wayland::CachedFrame>>,
    #[cfg(target_os = "linux")]
    pub(crate) wayland_snapshot_service:
        Mutex<Option<Arc<super::collectors::screen_capture::wayland::service::Service>>>,
    #[cfg(target_os = "linux")]
    portal: Mutex<Option<Arc<desk_wayland_portal::WaylandPortalBroker>>>,
    #[cfg(target_os = "linux")]
    linux_desktop_identity: Mutex<Option<super::linux_desktop::DesktopIdentity>>,
    #[cfg(target_os = "linux")]
    pub(crate) linux_monitor_owner: Arc<super::linux_desktop::monitor_owner::MonitorOwner>,
    #[cfg(target_os = "linux")]
    portal_startup_restore: super::linux_desktop::portal_startup::PortalStartupRestore,
    #[cfg(target_os = "linux")]
    linux_input_control: Mutex<linux_input_control::Control>,
    application_catalog: Mutex<super::application_launch::catalog_store::ApplicationCatalogStore>,
    incarnation_nonce: String,
    worker_generation: AtomicU64,
    snapshot_counter: AtomicU64,
    readiness_revision: AtomicU64,
    readiness_revision_state: Mutex<Option<ReadinessRevisionState>>,
    readiness_changed: Arc<tokio::sync::Notify>,
    active_session_incarnation: Mutex<Option<String>>,
    screen_capture_gate: Mutex<ScreenCaptureGateState>,
    ui_wait: Arc<tokio::sync::Semaphore>,
    human_input_epoch: AtomicU64,
    /// Set only while the input-ownership monitor runs and observes input.
    input_ownership_ready: Arc<AtomicBool>,
    /// Opens the monitor's input window; installed by the session worker.
    input_window: Mutex<Option<super::input_monitor_control::InputWindow>>,
    #[cfg(any(windows, target_os = "linux"))]
    file_recovery_ready: AtomicBool,
    objects: Mutex<HashMap<String, StoredObject>>,
    #[cfg(target_os = "macos")]
    raw_input_observations: Mutex<HashMap<String, RecordedRawInputObservation>>,
    ui_identities: Mutex<HashMap<String, ResolvedObject>>,
    ui_identity_session: Mutex<Option<String>>,
    ui_identity_generation: AtomicU64,
    writer_lease: WriterLeaseCoordinator,
    browser_extension: Arc<BrowserExtensionBroker>,
    pub(crate) staged_payloads: Arc<super::staged_payload_store::StagedPayloadStore>,
}

pub(crate) struct SemanticActionResult {
    pub(crate) changed: bool,
    pub(crate) verified: bool,
    pub(crate) summary: String,
    pub(crate) output: Option<ComputerActionOutput>,
}

impl Default for ComputerUseBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl ComputerUseBroker {
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    pub(crate) fn try_document_slot(
        &self,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, AgentError> {
        self.document_slot.clone().try_acquire_owned().map_err(|_| {
            error(
                AgentErrorKind::HostAtCapacity,
                "Document processing is busy on this worker",
                true,
            )
        })
    }

    #[must_use]
    pub fn new() -> Self {
        let readiness_changed = Arc::new(tokio::sync::Notify::new());
        Self {
            #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
            document_slot: Arc::new(tokio::sync::Semaphore::new(1)),
            #[cfg(target_os = "linux")]
            wayland_frame: Mutex::new(None),
            #[cfg(target_os = "linux")]
            wayland_snapshot_service: Mutex::new(None),
            #[cfg(target_os = "linux")]
            portal: Mutex::new(None),
            #[cfg(target_os = "linux")]
            linux_desktop_identity: Mutex::new(None),
            #[cfg(target_os = "linux")]
            linux_monitor_owner: Arc::default(),
            #[cfg(target_os = "linux")]
            portal_startup_restore: Default::default(),
            #[cfg(target_os = "linux")]
            linux_input_control: Mutex::new(linux_input_control::Control::with_changes(
                readiness_changed.clone(),
            )),
            application_catalog: Mutex::new(Default::default()),
            incarnation_nonce: uuid::Uuid::new_v4().to_string(),
            worker_generation: AtomicU64::new(1),
            snapshot_counter: AtomicU64::new(0),
            readiness_revision: AtomicU64::new(first_readiness_revision_base()),
            readiness_revision_state: Mutex::new(None),
            readiness_changed,
            active_session_incarnation: Mutex::new(None),
            screen_capture_gate: Mutex::new(ScreenCaptureGateState::default()),
            ui_wait: Arc::new(tokio::sync::Semaphore::new(1)),
            human_input_epoch: AtomicU64::new(0),
            input_ownership_ready: Arc::new(AtomicBool::new(false)),
            input_window: Mutex::new(None),
            #[cfg(any(windows, target_os = "linux"))]
            file_recovery_ready: AtomicBool::new(false),
            objects: Mutex::new(HashMap::new()),
            #[cfg(target_os = "macos")]
            raw_input_observations: Mutex::new(HashMap::new()),
            ui_identities: Mutex::new(HashMap::new()),
            ui_identity_session: Mutex::new(None),
            ui_identity_generation: AtomicU64::new(0),
            writer_lease: WriterLeaseCoordinator::new(),
            browser_extension: Arc::new(BrowserExtensionBroker::default()),
            staged_payloads: Arc::new(super::staged_payload_store::StagedPayloadStore::default()),
        }
    }

    fn observe_desktop(&self) -> Result<ObservedDesktop, AgentError> {
        #[cfg(target_os = "linux")]
        {
            let identity = self.linux_desktop_identity().ok_or_else(|| {
                error(
                    AgentErrorKind::SessionUnavailable,
                    "Trusted GNOME session unavailable",
                    false,
                )
            })?;
            Ok(super::linux_desktop::desktop_observation(&identity))
        }
        #[cfg(not(target_os = "linux"))]
        observe_interactive_desktop()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn claim_portal_startup_restore(&self) -> bool {
        self.portal_startup_restore.claim()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn invalidate_linux_ui(&self) {
        self.ui_identity_generation.fetch_add(1, Ordering::SeqCst);
        self.writer_lease.preempt_accessibility();
        if let Ok(mut identities) = self.ui_identities.lock() {
            identities.clear();
        }
        if let Ok(mut objects) = self.objects.lock() {
            objects.retain(|_, entry| {
                !matches!(
                    entry.resolved,
                    ResolvedObject::UiElement { .. } | ResolvedObject::Window { .. }
                )
            });
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn clear_wayland_frame(&self) {
        if let Some(service) = self
            .wayland_snapshot_service
            .lock()
            .expect("Wayland snapshot service lock")
            .take()
        {
            service.stop();
        }
        let mut frame = self.wayland_frame.lock().expect("Wayland frame lock");
        *frame = None;
        self.objects
            .lock()
            .expect("object reference lock")
            .retain(|_, entry| !matches!(entry.resolved, ResolvedObject::WaylandOutput { .. }));
    }
    #[cfg(target_os = "linux")]
    pub(crate) fn set_portal(&self, portal: Option<Arc<desk_wayland_portal::WaylandPortalBroker>>) {
        *self.portal.lock().expect("Portal binding lock") = portal;
    }
    #[cfg(target_os = "linux")]
    pub(crate) fn portal(&self) -> Option<Arc<desk_wayland_portal::WaylandPortalBroker>> {
        self.portal.lock().ok()?.clone()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn set_linux_desktop_identity(
        &self,
        identity: Option<super::linux_desktop::DesktopIdentity>,
    ) {
        let Ok(mut current) = self.linux_desktop_identity.lock() else {
            return;
        };
        if *current == identity {
            return;
        }
        self.revoke_linux_input_control();
        self.clear_wayland_frame();
        self.browser_extension
            .set_linux_session_binding(identity.as_ref().map(|identity| identity.binding()));
        *current = identity;
        // Losing observation is itself a revocation; unlock never revives old
        // capabilities, even when logind reuses the same session object.
        self.ui_identity_generation.fetch_add(1, Ordering::SeqCst);
        self.worker_generation.fetch_add(1, Ordering::SeqCst);
        self.human_input_epoch.fetch_add(1, Ordering::SeqCst);
        self.writer_lease
            .preempt(InputPreemptionSource::SessionChanged);
        if let Ok(mut active) = self.active_session_incarnation.lock() {
            *active = None;
        }
        if let Ok(mut identities) = self.ui_identities.lock() {
            identities.clear();
        }
        if let Ok(mut objects) = self.objects.lock() {
            objects.clear();
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn linux_desktop_identity(&self) -> Option<super::linux_desktop::DesktopIdentity> {
        self.linux_desktop_identity.lock().ok()?.clone()
    }

    #[cfg(any(windows, target_os = "linux"))]
    pub(crate) fn set_file_recovery_ready(&self, ready: bool) {
        self.file_recovery_ready.store(ready, Ordering::SeqCst);
    }

    pub(crate) fn start_browser_extension_bridge(&self, device_id: String, os_session_id: String) {
        if let Err(error) = super::browser_extension_bridge::start_native_bridge(
            Arc::clone(&self.browser_extension),
            device_id,
            os_session_id,
        ) {
            self.browser_extension.note_startup_failure(error.kind());
            log::warn!(
                "Browser extension bridge unavailable: {error}; other worker capabilities remain available"
            );
        }
    }

    pub(crate) fn acquire_screen_capture_permit(
        self: &Arc<Self>,
        params: &ScreenCaptureParams,
        selected_display: &str,
    ) -> Result<ScreenCapturePermit, AgentError> {
        validate_screen_selection(params, selected_display)?;
        #[cfg(not(target_os = "linux"))]
        check_capture_foreground(params, || ensure_screen_capture_safe_checked(true))?;
        #[cfg(target_os = "linux")]
        if params.window.is_some() || self.linux_desktop_identity().is_none() {
            return Err(error(
                AgentErrorKind::UnsupportedCapability,
                "Linux capture requires an unlocked trusted Wayland output; window capture is unavailable",
                false,
            ));
        }
        let window_target = if let Some(window) = params.window.as_ref() {
            if window.object_kind != ObjectKind::Window {
                return Err(error(
                    AgentErrorKind::InvalidInput,
                    "window capture requires an edge-issued Window reference",
                    false,
                ));
            }
            let ResolvedObject::Window {
                process_id,
                scoped_window_id,
                image_path,
                fingerprint,
            } = self.resolve_ref(window)?
            else {
                return Err(error(
                    AgentErrorKind::InvalidInput,
                    "window capture reference resolved to an incompatible object",
                    false,
                ));
            };
            if screen_capture_application_blocked(&image_path) {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "the selected application is blocked from screen capture",
                    false,
                ));
            }
            Some(ui_platform::window_capture_target(
                process_id,
                &image_path,
                scoped_window_id,
                &fingerprint,
            )?)
        } else {
            None
        };
        let now = StdInstant::now();
        let mut gate = self.screen_capture_gate.lock().map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "screen capture admission state is unavailable",
                true,
            )
        })?;
        admit_screen_capture(&mut gate, now)?;
        drop(gate);
        Ok(ScreenCapturePermit {
            broker: Arc::clone(self),
            window_target,
            window_ref: params.window.clone(),
        })
    }

    pub(crate) fn set_input_ownership_ready(&self, ready: bool) {
        self.input_ownership_ready.store(ready, Ordering::SeqCst);
    }

    /// The flag the monitor control task sets after a start and clears before
    /// a stop; platform monitors clear it when their hook or tap dies.
    pub(crate) fn input_ownership_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.input_ownership_ready)
    }

    /// Install or remove the input window of the current session worker.
    pub(crate) fn install_input_window(
        &self,
        window: Option<super::input_monitor_control::InputWindow>,
    ) {
        *self
            .input_window
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = window;
    }

    pub(crate) fn input_window(&self) -> Option<super::input_monitor_control::InputWindow> {
        self.input_window
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Open the input window until `expires_at`, the expiry an approved read
    /// carries, and wait until the monitor runs or cannot start.
    pub(crate) async fn open_input_window(&self, expires_at: &str) -> Result<(), String> {
        let window = self
            .input_window()
            .ok_or_else(|| "this worker has no input monitor".to_string())?;
        let expires_at = desk_utils::datetime::parse_rfc3339(expires_at)
            .map_err(|_| "the read authorization expiry is malformed".to_string())?;
        window
            .open_until(super::input_monitor_control::deadline_from_expiry(
                expires_at,
                jiff::Timestamp::now(),
                tokio::time::Instant::now(),
            ))
            .await
    }

    /// A monitor that just started could not see input made before it.
    /// References whose validity depends on unobserved input are dropped as if
    /// a person had used the desktop; identity-checked ones are kept.
    pub(crate) fn note_monitor_started(&self) {
        self.note_user_input(InputPreemptionSource::LocalExternal, true);
    }

    pub(crate) fn input_ownership_is_ready(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self.linux_input_control_generation().is_some();
        #[cfg(not(target_os = "linux"))]
        self.input_ownership_ready.load(Ordering::SeqCst)
    }

    pub(crate) fn preflight_browser_action(
        &self,
        surface: &ObjectRef,
        request: &BrowserActionRequest,
    ) -> Result<(), BrowserExtensionBridgeError> {
        #[cfg(target_os = "linux")]
        if self.linux_desktop_identity().is_none() {
            return Err(BrowserExtensionBridgeError::Disconnected);
        }
        self.browser_extension.preflight(surface, request)
    }

    pub(crate) async fn execute_browser_action(
        self: &Arc<Self>,
        surface: &ObjectRef,
        request: &BrowserActionRequest,
        generation: &str,
    ) -> Result<BrowserActionResult, BrowserExtensionBridgeError> {
        #[cfg(target_os = "linux")]
        {
            let current = super::linux_desktop::resolve()
                .await
                .map_err(|_| BrowserExtensionBridgeError::Disconnected)?;
            if self.linux_desktop_identity().as_ref() != Some(&current) {
                self.set_linux_desktop_identity(None);
                return Err(BrowserExtensionBridgeError::StaleSurface);
            }
        }
        let broker = Arc::downgrade(self);
        let current_surface = surface.clone();
        let current_request = request.clone();
        let generation = generation.to_string();
        let guard = Arc::new(move || {
            broker.upgrade().is_some_and(|broker| {
                broker.require_writer_lease(&generation).is_ok()
                    && broker
                        .preflight_browser_action(&current_surface, &current_request)
                        .is_ok()
            })
        });
        self.browser_extension
            .execute_guarded(surface, request, guard)
            .await
    }

    fn selected_browser_state(&self) -> (Option<BrowserReadiness>, Option<ObjectRef>) {
        self.browser_extension.selected_state()
    }

    fn require_ui_application_verified(
        &self,
        target: &ObjectRef,
        application: &ObjectRef,
        preflight_cache: Option<&mut BatchPreflightCache>,
    ) -> Result<(), AgentError> {
        let ResolvedObject::Application {
            process_id: app_pid,
            scoped_window_id: app_scoped_window_id,
            image_path: app_path,
            process_started_at,
            ..
        } = self.resolve_ref(application)?
        else {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "approved application reference is invalid",
                false,
            ));
        };
        let ResolvedObject::UiElement {
            process_id,
            scoped_window_id: target_scoped_window_id,
            image_path,
            ..
        } = self.resolve_ref(target)?
        else {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "application-scoped action requires a UI element",
                false,
            ));
        };
        if process_id != app_pid
            || target_scoped_window_id != app_scoped_window_id
            || image_path != app_path
        {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "target control does not belong to the approved application",
                false,
            ));
        }
        let cache_key = (app_pid, app_scoped_window_id, app_path.clone());
        let current_start = if let Some(ref cache) = preflight_cache
            && let Some(cached) = cache.app_starts.get(&cache_key)
        {
            *cached
        } else {
            #[cfg(target_os = "macos")]
            let start = super::macos_accessibility_observer::application_by_pid_scoped(
                app_pid,
                app_scoped_window_id,
            )?
            .process_started_at;
            #[cfg(windows)]
            let start = super::windows_uia_observer::process_start(app_pid);
            #[cfg(target_os = "linux")]
            let start = super::linux_desktop::atspi::process_start(app_pid);
            #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
            let start: Option<u64> = None;
            if let Some(cache) = preflight_cache {
                cache.app_starts.insert(cache_key, start);
            }
            start
        };
        if process_started_at.is_none() || current_start != process_started_at {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "approved application process has restarted or is unavailable",
                false,
            ));
        }
        Ok(())
    }

    pub(crate) fn require_ui_application(
        &self,
        target: &ObjectRef,
        application: &ObjectRef,
    ) -> Result<(), AgentError> {
        self.require_ui_application_verified(target, application, None)
    }

    fn preflight_application_step_cached(
        &self,
        step: &desk_agent_protocol::computer_use::ComputerActionStep,
        ceiling: &ComputerUseSettings,
        mut cache: Option<&mut BatchPreflightCache>,
    ) -> Result<(), AgentError> {
        match &step.action {
            desk_agent_protocol::computer_use::ComputerActionKind::UiInApplication {
                application,
                action,
            } => {
                self.require_ui_application_verified(
                    &step.target,
                    application,
                    cache.as_deref_mut(),
                )?;
                self.preflight_ui_action(&step.target, action, ceiling)
            }
            desk_agent_protocol::computer_use::ComputerActionKind::BackgroundInput {
                application,
                input,
                geometry,
            } => self.preflight_background_input_cached(
                &step.target,
                application,
                input,
                geometry.as_ref(),
                ceiling,
                cache,
            ),
            _ => unreachable!("application batch checked by caller"),
        }
    }
    pub(crate) fn preflight_application_batch(
        &self,
        steps: &[desk_agent_protocol::computer_use::ComputerActionStep],
        ceiling: &ComputerUseSettings,
    ) -> Result<(), String> {
        if steps.is_empty() {
            return Err(super::application_batch::rejected(
                1,
                &error(
                    AgentErrorKind::InvalidInput,
                    "desktop action batch cannot be empty",
                    false,
                ),
                false,
            ));
        }
        let mut cache = BatchPreflightCache::default();
        for (index, step) in steps.iter().enumerate() {
            self.preflight_application_step_cached(step, ceiling, Some(&mut cache))
                .map_err(|error| super::application_batch::rejected(index + 1, &error, matches!(step.action,desk_agent_protocol::computer_use::ComputerActionKind::UiInApplication{..})))?;
        }
        Ok(())
    }

    fn resolve_ui_action_target(
        &self,
        target: &ObjectRef,
        action: &UiSemanticAction,
        ceiling: &ComputerUseSettings,
    ) -> Result<(u32, Option<u32>, String, String), AgentError> {
        if desk_diagnose_core::application_batch::requires_ui_check(action) {
            ensure_observation_enabled(ceiling)?;
        }
        if !ceiling.enabled || !ceiling.generic_semantic_ui {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "semantic desktop UI actions are disabled by the device-local ceiling",
                false,
            ));
        }
        let ResolvedObject::UiElement {
            process_id,
            scoped_window_id,
            image_path,
            fingerprint,
        } = self.resolve_ref(target)?
        else {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "semantic desktop UI action requires a UI element reference",
                false,
            ));
        };
        if !ceiling.application_allowed(&image_path) {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "the target application is not in the device-local Computer Use allowlist",
                false,
            ));
        }
        if !self.input_ownership_is_ready() {
            return Err(error(
                AgentErrorKind::SessionUnavailable,
                "semantic desktop UI actions require an active desktop input control",
                true,
            ));
        }
        Ok((process_id, scoped_window_id, image_path, fingerprint))
    }

    pub(crate) fn preflight_ui_action(
        &self,
        target: &ObjectRef,
        action: &UiSemanticAction,
        ceiling: &ComputerUseSettings,
    ) -> Result<(), AgentError> {
        let (process_id, scoped_window_id, image_path, fingerprint) =
            self.resolve_ui_action_target(target, action, ceiling)?;
        #[cfg(target_os = "macos")]
        return super::macos_accessibility_observer::preflight_action_scoped(
            process_id,
            &image_path,
            scoped_window_id,
            &fingerprint,
            action,
        );
        #[cfg(windows)]
        {
            let _ = scoped_window_id;
            super::windows_uia_observer::preflight_action(
                process_id,
                &image_path,
                &fingerprint,
                action,
            )
        }
        #[cfg(target_os = "linux")]
        {
            let _ = scoped_window_id;
            return super::linux_desktop::atspi::preflight_action(
                process_id,
                &image_path,
                &fingerprint,
                action,
            );
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        Err(error(
            AgentErrorKind::UnsupportedCapability,
            "semantic desktop UI actions are not enabled for this platform adapter",
            false,
        ))
    }

    pub(crate) fn execute_ui_action_with_effect(
        &self,
        target: &ObjectRef,
        action: &UiSemanticAction,
        ceiling: &ComputerUseSettings,
        budget: &mut super::ui_readback::ReadbackBudget,
    ) -> Result<Option<desk_diagnose_core::application_batch::UiCheckState>, (AgentError, bool)>
    {
        let (process_id, scoped_window_id, image_path, fingerprint) = self
            .resolve_ui_action_target(target, action, ceiling)
            .map_err(|error| (error, false))?;
        #[cfg(target_os = "macos")]
        {
            let result = super::macos_accessibility_observer::apply_action_scoped_with_effect(
                process_id,
                &image_path,
                scoped_window_id,
                &fingerprint,
                action,
                budget,
            )?;
            Ok(result.check)
        }
        #[cfg(windows)]
        {
            let _ = scoped_window_id;
            let result = super::windows_uia_observer::apply_action(
                process_id,
                &image_path,
                &fingerprint,
                action,
                budget,
            )?;
            Ok(result.check)
        }
        #[cfg(target_os = "linux")]
        {
            let _ = scoped_window_id;
            super::linux_desktop::atspi::preflight_action(
                process_id,
                &image_path,
                &fingerprint,
                action,
            )
            .map_err(|error| (error, false))?;
            let result = super::linux_desktop::atspi::apply_action(
                process_id,
                &image_path,
                &fingerprint,
                action,
                budget,
            )
            .map_err(|error| (error, true))?;
            Ok(result.check)
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        Err((
            error(
                AgentErrorKind::UnsupportedCapability,
                "semantic desktop UI actions are not enabled for this platform adapter",
                false,
            ),
            false,
        ))
    }

    #[cfg(target_os = "macos")]
    fn background_target(
        &self,
        window: &ObjectRef,
        application: &ObjectRef,
        input: &desk_agent_protocol::background_input::BackgroundInputAction,
        ceiling: &ComputerUseSettings,
        preflight_cache: Option<&mut BatchPreflightCache>,
    ) -> Result<super::macos_background_input::Target, AgentError> {
        if !ceiling.enabled || !ceiling.generic_semantic_ui {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "Application input is disabled on this device",
                false,
            ));
        }
        let ResolvedObject::Application {
            process_id,
            scoped_window_id: app_scoped_window_id,
            image_path,
            process_started_at,
            ..
        } = self.resolve_ref(application)?
        else {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "Background input requires an application ID",
                false,
            ));
        };
        if app_scoped_window_id.is_some() {
            return Err(error(
                AgentErrorKind::UnsupportedCapability,
                "Background input is unavailable for non-Regular scoped macOS windows",
                false,
            ));
        }
        let cache_key = (process_id, None, image_path.clone());
        let (current_start, cached_windows) = if let Some(cache) = preflight_cache {
            let started = if let Some(cached) = cache.app_starts.get(&cache_key) {
                *cached
            } else {
                let s = super::macos_accessibility_observer::application_by_pid_scoped(
                    process_id, None,
                )?
                .process_started_at;
                cache.app_starts.insert(cache_key, s);
                s
            };
            if cache.cg_windows.is_none() && input.locator().is_some() {
                cache.cg_windows =
                    Some(super::macos_accessibility_observer::onscreen_window_list()?);
            }
            (started, cache.cg_windows.as_deref())
        } else {
            (
                super::macos_accessibility_observer::application_by_pid_scoped(process_id, None)?
                    .process_started_at,
                None,
            )
        };
        if process_started_at.is_none()
            || current_start != process_started_at
            || !ceiling.application_allowed(&image_path)
        {
            return Err(error(
                AgentErrorKind::SessionUnavailable,
                "Application instance changed or is unavailable",
                false,
            ));
        }
        let ResolvedObject::Window {
            process_id: wp,
            scoped_window_id: win_scoped_window_id,
            image_path: wi,
            fingerprint,
        } = self.resolve_ref(window)?
        else {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "Background input requires a window ID",
                false,
            ));
        };
        if win_scoped_window_id.is_some() {
            return Err(error(
                AgentErrorKind::UnsupportedCapability,
                "Background input is unavailable for non-Regular scoped macOS windows",
                false,
            ));
        }
        if wp != process_id || wi != image_path {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "Window belongs to another application",
                false,
            ));
        }
        let element = if let Some((_, Some(element))) = input.locator() {
            let ResolvedObject::UiElement {
                process_id: ep,
                scoped_window_id: elem_scoped_window_id,
                image_path: ei,
                fingerprint,
            } = self.resolve_ref(element)?
            else {
                return Err(error(
                    AgentErrorKind::InvalidInput,
                    "Mouse element ID is invalid",
                    false,
                ));
            };
            if elem_scoped_window_id.is_some() {
                return Err(error(
                    AgentErrorKind::UnsupportedCapability,
                    "Background input is unavailable for non-Regular scoped macOS windows",
                    false,
                ));
            }
            if ep != process_id || ei != image_path {
                return Err(error(
                    AgentErrorKind::InvalidInput,
                    "Mouse element belongs to another application",
                    false,
                ));
            }
            Some(fingerprint)
        } else {
            None
        };
        super::macos_accessibility_observer::background_target_with_windows(
            process_id,
            image_path,
            process_started_at.expect("checked non-none"),
            fingerprint,
            element,
            input.locator().is_none(),
            cached_windows,
        )
    }

    pub(crate) fn preflight_background_input(
        &self,
        window: &ObjectRef,
        application: &ObjectRef,
        input: &desk_agent_protocol::background_input::BackgroundInputAction,
        geometry: Option<&desk_agent_protocol::background_input::WindowInputGeometry>,
        ceiling: &ComputerUseSettings,
    ) -> Result<(), AgentError> {
        self.preflight_background_input_cached(window, application, input, geometry, ceiling, None)
    }

    fn preflight_background_input_cached(
        &self,
        window: &ObjectRef,
        application: &ObjectRef,
        input: &desk_agent_protocol::background_input::BackgroundInputAction,
        geometry: Option<&desk_agent_protocol::background_input::WindowInputGeometry>,
        ceiling: &ComputerUseSettings,
        preflight_cache: Option<&mut BatchPreflightCache>,
    ) -> Result<(), AgentError> {
        #[cfg(target_os = "macos")]
        {
            let target =
                self.background_target(window, application, input, ceiling, preflight_cache)?;
            super::macos_background_input::validate(&target, input, geometry)?;
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (
                window,
                application,
                input,
                geometry,
                ceiling,
                preflight_cache,
            );
            Err(error(
                AgentErrorKind::UnsupportedCapability,
                "Background input is available only on macOS",
                false,
            ))
        }
    }

    pub(crate) fn execute_background_input_with_effect(
        &self,
        window: &ObjectRef,
        application: &ObjectRef,
        input: &desk_agent_protocol::background_input::BackgroundInputAction,
        geometry: Option<&desk_agent_protocol::background_input::WindowInputGeometry>,
        ceiling: &ComputerUseSettings,
        generation: &str,
    ) -> Result<Option<serde_json::Value>, (AgentError, bool)> {
        #[cfg(target_os = "macos")]
        {
            let target = self
                .background_target(window, application, input, ceiling, None)
                .map_err(|e| (e, false))?;
            let (_count, last_scroll) =
                super::macos_background_input::apply_with_effect(&target, input, geometry, || {
                    self.require_writer_lease(generation).map(|_| ())
                })?;
            Ok(last_scroll)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (window, application, input, geometry, ceiling, generation);
            Err((
                error(
                    AgentErrorKind::UnsupportedCapability,
                    "Background input is available only on macOS",
                    false,
                ),
                false,
            ))
        }
    }

    pub(crate) fn preflight_raw_input(
        &self,
        target: &ObjectRef,
        action: &RawInputAction,
        adapter: &ComputerUseAdapterRef,
        ceiling: &ComputerUseSettings,
        selected_display: &str,
    ) -> Result<(), AgentError> {
        if !valid_raw_input_adapter_for_platform(std::env::consts::OS, adapter) {
            return Err(error(
                AgentErrorKind::UnsupportedCapability,
                "raw input adapter kind or version does not match this platform",
                false,
            ));
        }
        if !self.input_ownership_is_ready() {
            return Err(error(
                AgentErrorKind::SessionUnavailable,
                "raw input requires an active local-input ownership monitor",
                true,
            ));
        }
        if !ceiling.enabled || !ceiling.raw_input_fallback {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "raw input fallback is disabled by the independent device-local beta ceiling",
                false,
            ));
        }
        let ResolvedObject::Application {
            window_handle,
            scoped_window_id,
            process_id,
            image_path,
            process_started_at,
        } = self.resolve_ref(target)?
        else {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "raw input requires a fresh foreground application reference",
                false,
            ));
        };
        if !ceiling.application_allowed(&image_path) {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "the raw-input target application is not in the device-local allowlist",
                false,
            ));
        }
        if screen_capture_application_blocked(&image_path) {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "the selected application is blocked for raw input",
                false,
            ));
        }
        // Reject client-submitted or remote-JPEG observation identifiers on every
        // platform: only device-issued screen observations are valid evidence.
        if let Some(observation_id) = action.observation_id.as_deref() {
            if is_client_or_remote_jpeg_evidence(observation_id) {
                return Err(error(
                    AgentErrorKind::InvalidInput,
                    "client-submitted observation_id or remote JPEG cannot serve as raw-input device evidence",
                    false,
                ));
            }
            #[cfg(windows)]
            self.verify_raw_input_observation(observation_id, &action.screen)?;
        }
        #[cfg(windows)]
        {
            let _ = scoped_window_id;
            let process_started_at = process_started_at.ok_or_else(|| {
                error(
                    AgentErrorKind::InvalidInput,
                    "raw input requires a process-incarnation-bound application reference",
                    false,
                )
            })?;
            super::windows_raw_input::preflight(
                window_handle,
                process_id,
                process_started_at,
                selected_display,
                action,
            )?;
            Ok(())
        }
        #[cfg(target_os = "macos")]
        {
            let _ = (window_handle, process_id);
            if process_started_at.is_none() {
                return Err(error(
                    AgentErrorKind::InvalidInput,
                    "raw input requires a process-incarnation-bound application reference",
                    false,
                ));
            }
            if selected_display.trim().is_empty()
                || super::collectors::screen_capture::display::reference(selected_display)
                    != action.screen.display
            {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "raw input requires the exact current owner-selected display",
                    false,
                ));
            }
            if !crate::macos_permissions::accessibility_granted() {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "macOS Accessibility permission is required for raw input fallback",
                    false,
                ));
            }
            let observation_id = action.observation_id.as_deref().ok_or_else(|| {
                error(
                    AgentErrorKind::InvalidInput,
                    "macOS raw input requires a fresh full-display observation_id",
                    false,
                )
            })?;
            self.verify_raw_input_observation(observation_id, &action.screen)?;
            super::macos_raw_input::check_branch_supported_step(scoped_window_id, &action.step)?;
            Ok(())
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            let _ = (
                process_id,
                selected_display,
                action,
                window_handle,
                scoped_window_id,
                process_started_at,
            );
            Err(error(
                AgentErrorKind::UnsupportedCapability,
                "the raw-input beta adapter is not enabled on this platform",
                false,
            ))
        }
    }

    pub(crate) fn execute_raw_input(
        self: &Arc<Self>,
        target: &ObjectRef,
        action: &RawInputAction,
        adapter: &ComputerUseAdapterRef,
        ceiling: &ComputerUseSettings,
        selected_display: &str,
        generation: &str,
    ) -> Result<SemanticActionResult, AgentError> {
        self.preflight_raw_input(target, action, adapter, ceiling, selected_display)?;
        let ResolvedObject::Application {
            window_handle,
            scoped_window_id,
            process_id,
            image_path,
            process_started_at,
        } = self.resolve_ref(target)?
        else {
            unreachable!("preflight accepted only an application reference")
        };
        #[cfg(windows)]
        {
            let _ = (scoped_window_id, image_path);
            let process_started_at = process_started_at.expect("preflight required process start");
            let lease_broker = Arc::clone(self);
            let lease_gen = generation.to_owned();
            let summary = super::windows_raw_input::apply(
                window_handle,
                process_id,
                process_started_at,
                selected_display,
                action,
                move || lease_broker.require_writer_lease(&lease_gen).map(|_| ()),
            )?;
            Ok(SemanticActionResult {
                changed: true,
                verified: false,
                summary,
                output: None,
            })
        }
        #[cfg(target_os = "macos")]
        {
            let _ = window_handle;
            let process_started_at = process_started_at.expect("preflight required process start");
            let lease_broker = Arc::clone(self);
            let lease_gen = generation.to_owned();
            let summary = super::macos_raw_input::apply(
                process_id,
                &image_path,
                process_started_at,
                scoped_window_id,
                action,
                move || lease_broker.require_writer_lease(&lease_gen).map(|_| ()),
            )?;
            Ok(SemanticActionResult {
                changed: true,
                verified: false,
                summary,
                output: None,
            })
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            let _ = (
                process_id,
                selected_display,
                action,
                window_handle,
                scoped_window_id,
                image_path,
                process_started_at,
                generation,
            );
            Err(error(
                AgentErrorKind::UnsupportedCapability,
                "the raw-input beta adapter is not enabled on this platform",
                false,
            ))
        }
    }

    pub fn preflight_outlook_new_handoff(
        &self,
        application: &ObjectRef,
        request: &OutlookNewComposeHandoffRequest,
    ) -> Result<(), AgentError> {
        let ResolvedObject::Application { image_path, .. } = self.resolve_ref(application)? else {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "Outlook handoff target is not an application reference",
                false,
            ));
        };
        let handler = super::outlook_new_handoff::preflight(request)?;
        if !image_path.eq_ignore_ascii_case(&handler.executable_path) {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "the registered mailto handler changed after readiness was observed",
                false,
            ));
        }
        Ok(())
    }

    pub fn execute_outlook_new_handoff(
        &self,
        application: &ObjectRef,
        request: &OutlookNewComposeHandoffRequest,
    ) -> Result<CommunicationDraftHandoff, AgentError> {
        self.preflight_outlook_new_handoff(application, request)?;
        super::outlook_new_handoff::execute(request)
    }

    pub fn inspect_desktop_session(
        &self,
        params: &DesktopSessionInspectParams,
        ceiling: &ComputerUseSettings,
    ) -> Result<DesktopSessionInspectOutput, AgentError> {
        ensure_observation_enabled(ceiling)?;
        let observed = self.observe_desktop()?;
        let snapshot_id = self.next_snapshot_id();
        let incarnation = format!(
            "{}:{}",
            observed.session_id,
            self.current_incarnation_nonce()
        );
        let session = self.issue_ref(
            &snapshot_id,
            &incarnation,
            ObjectKind::DesktopSession,
            ResolvedObject::DesktopSession {
                session_id: observed.session_id,
            },
        )?;
        let active_application_name = observed
            .foreground_application
            .as_ref()
            .filter(|app| {
                params.include_active_application && ceiling.application_allowed(&app.image_path)
            })
            .and_then(|app| std::path::Path::new(&app.image_path).file_name())
            .map(|name| name.to_string_lossy().into_owned());
        let active_application = if params.include_active_application {
            observed
                .foreground_application
                .filter(|application| ceiling.application_allowed(&application.image_path))
                .map(|application| {
                    self.issue_ref(
                        &snapshot_id,
                        &incarnation,
                        ObjectKind::Application,
                        ResolvedObject::Application {
                            window_handle: application.window_handle,
                            scoped_window_id: application.scoped_window_id,
                            process_id: application.process_id,
                            image_path: application.image_path,
                            process_started_at: application.process_started_at,
                        },
                    )
                })
                .transpose()?
        } else {
            None
        };
        Ok(DesktopSessionInspectOutput {
            session,
            os: std::env::consts::OS.to_string(),
            active_application,
            active_application_name,
            displays: Vec::new(),
            display_list_error: None,
        })
    }

    /// Coalesced state changes supplement the periodic readiness refresh.
    pub(crate) async fn wait_for_readiness_change(&self) {
        self.readiness_changed.notified().await;
    }

    /// Ask the readiness task to refresh now. A burst coalesces into one
    /// refresh (`Notify` stores a single permit).
    pub(crate) fn notify_readiness_change(&self) {
        self.readiness_changed.notify_one();
    }

    pub(crate) fn list_applications(
        &self,
        mut params: desk_agent_protocol::application_launch::ListApplicationsRequest,
        ceiling: &ComputerUseSettings,
    ) -> Result<desk_agent_protocol::application_launch::ApplicationCatalogPage, AgentError> {
        ensure_observation_enabled(ceiling)?;
        params
            .normalize()
            .map_err(|message| error(AgentErrorKind::InvalidInput, message, false))?;
        #[cfg(windows)]
        let session = super::application_launch::windows_process::catalog_session_identity()
            .map_err(|_| {
                error(
                    AgentErrorKind::SessionUnavailable,
                    "application discovery requires an interactive user",
                    false,
                )
            })?;
        #[cfg(unix)]
        let host = super::application_launch::unix_catalog_host::current()
            .map_err(|message| error(AgentErrorKind::SessionUnavailable, message, false))?;
        #[cfg(unix)]
        let session = host.session_id.clone();
        let session = format!("{session}:{}", self.current_incarnation_nonce());
        let mut store = self.application_catalog.lock().map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "application catalog storage is unavailable",
                false,
            )
        })?;
        store
            .list(
                &self.incarnation_nonce,
                &session,
                jiff::Timestamp::now().as_millisecond().max(1) as u64,
                params,
                || {
                    #[cfg(windows)]
                    let mut collection = super::application_launch::catalog::windows::enumerate();
                    #[cfg(unix)]
                    let mut collection = host.enumerate();
                    if !ceiling.allowed_application_paths.is_empty() {
                        let before = collection.entries.len();
                        collection.entries.retain(|entry| {
                            entry
                                .target
                                .as_ref()
                                .is_some_and(|target| ceiling.application_allowed(&target.value))
                        });
                        if before != collection.entries.len() {
                            collection
                                .warn("The local application policy excludes some catalog entries");
                        }
                    }
                    Ok(collection)
                },
            )
            .map_err(|message| error(AgentErrorKind::InvalidInput, message, false))
    }

    #[must_use]
    pub fn readiness(
        &self,
        ceiling: &ComputerUseSettings,
        allow_screen: bool,
        display_selected: bool,
    ) -> ComputerUseReadiness {
        let edge_registry = ai_agent_edge_adapter_registry();
        let session_adapter_version = edge_registry
            .adapter(DESKTOP_SESSION_ADAPTER_ID)
            .expect("compiled desktop session adapter is registered")
            .adapter_version
            .clone();
        #[cfg(windows)]
        let ui_adapter = edge_registry
            .adapter(WINDOWS_UIA_ADAPTER_ID)
            .expect("compiled Windows UIA adapter is registered");
        #[cfg(target_os = "macos")]
        let ui_adapter = edge_registry
            .adapter(MACOS_ACCESSIBILITY_ADAPTER_ID)
            .expect("compiled macOS Accessibility adapter is registered");
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        let ui_adapter = edge_registry
            .adapter(WINDOWS_UIA_ADAPTER_ID)
            .expect("compiled fallback UI adapter is registered");
        #[cfg(target_os = "linux")]
        let ui_adapter = edge_registry
            .adapter(LINUX_ATSPI_ADAPTER_ID)
            .expect("compiled Linux AT-SPI adapter is registered");
        let ui_adapter_version = ui_adapter.adapter_version.clone();
        let file_adapter_version = edge_registry
            .adapter(FILE_WORKSPACE_ADAPTER_ID)
            .expect("compiled file workspace adapter is registered")
            .adapter_version
            .clone();
        let file_artifact_adapter_version = edge_registry
            .adapter(FILE_ARTIFACT_ADAPTER_ID)
            .expect("compiled file artifact adapter is registered")
            .adapter_version
            .clone();
        let spreadsheet_file_adapter_version = edge_registry
            .adapter(SPREADSHEET_FILE_ADAPTER_ID)
            .expect("compiled spreadsheet file adapter is registered")
            .adapter_version
            .clone();
        let terminal_adapter_version = edge_registry
            .adapter(TERMINAL_OUTPUT_ADAPTER_ID)
            .expect("compiled terminal output adapter is registered")
            .adapter_version
            .clone();
        let screen_adapter_version = edge_registry
            .adapter(CURRENT_SCREEN_ADAPTER_ID)
            .expect("compiled current screen adapter is registered")
            .adapter_version
            .clone();
        #[cfg(target_os = "macos")]
        let raw_input_adapter_kind = ComputerUseAdapterKind::MacosRawInput;
        #[cfg(not(target_os = "macos"))]
        let raw_input_adapter_kind = ComputerUseAdapterKind::WindowsRawInput;
        #[cfg(target_os = "macos")]
        let raw_input_adapter_id = MACOS_RAW_INPUT_ADAPTER_ID;
        #[cfg(not(target_os = "macos"))]
        let raw_input_adapter_id = WINDOWS_RAW_INPUT_ADAPTER_ID;
        let raw_input_adapter_version = edge_registry
            .adapter(raw_input_adapter_id)
            .expect("compiled raw-input adapter is registered")
            .adapter_version
            .clone();
        let system_diagnostics_adapter_version = edge_registry
            .adapter(SYSTEM_DIAGNOSTICS_ADAPTER_ID)
            .expect("compiled system diagnostics adapter is registered")
            .adapter_version
            .clone();
        let system_command_adapter_version = edge_registry
            .adapter(SYSTEM_COMMAND_ADAPTER_ID)
            .expect("compiled system command adapter is registered")
            .adapter_version
            .clone();
        let observed_at = jiff::Timestamp::now();
        let expires_at = observed_at + jiff::SignedDuration::from_secs(READINESS_VALIDITY_SECS);
        let observation = if ceiling.observation_enabled() {
            Some(self.observe_desktop())
        } else {
            None
        };
        let interactive_session_incarnation = observation
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .map(|desktop| {
                format!(
                    "{}:{}",
                    desktop.session_id,
                    self.current_incarnation_nonce()
                )
            })
            .unwrap_or_else(|| format!("unavailable:{}", self.current_incarnation_nonce()));
        #[cfg(target_os = "linux")]
        let interactive_session_incarnation = self
            .linux_desktop_identity()
            .map(|identity| {
                format!(
                    "{}:{}",
                    identity.binding(),
                    self.current_incarnation_nonce()
                )
            })
            .unwrap_or(interactive_session_incarnation);
        #[cfg(target_os = "linux")]
        self.update_active_session_incarnation(
            (ceiling.enabled && self.linux_desktop_identity().is_some())
                .then(|| interactive_session_incarnation.clone()),
        );
        #[cfg(not(target_os = "linux"))]
        self.update_active_session_incarnation(
            observation
                .as_ref()
                .is_some_and(|result| result.is_ok())
                .then(|| interactive_session_incarnation.clone()),
        );
        let core_diagnostics_supported =
            cfg!(any(windows, target_os = "linux", target_os = "macos"));
        let terminal_provider_supported = core_diagnostics_supported;
        let desktop_provider_supported =
            cfg!(any(windows, target_os = "macos", target_os = "linux"));
        let file_provider_supported = cfg!(any(windows, target_os = "linux", target_os = "macos"));
        let text_file_supported = cfg!(any(windows, target_os = "macos", target_os = "linux"));
        #[cfg(any(windows, target_os = "linux"))]
        let text_file_storage_ready = self.file_recovery_ready.load(Ordering::SeqCst);
        #[cfg(not(any(windows, target_os = "linux")))]
        let text_file_storage_ready = cfg!(target_os = "macos");
        // The file workspace is not Computer Use: like commands and file
        // reads it follows the agent switch, a directory approval and
        // per-operation approval, never the local Computer Use ceiling.
        let artifact_reason =
            (!file_provider_supported).then_some(ComputerUseReadinessReason::UnsupportedPlatform);
        let outlook_provider_supported = cfg!(windows);
        let browser_provider_supported =
            cfg!(any(windows, target_os = "macos", target_os = "linux"));
        let semantic_action_supported =
            cfg!(any(windows, target_os = "macos", target_os = "linux"));
        #[cfg(target_os = "linux")]
        let wayland_output_ready =
            self.wayland_output_ready(ceiling, allow_screen) && display_selected;
        #[cfg(not(target_os = "linux"))]
        let wayland_output_ready = false;
        let raw_input_supported = cfg!(any(windows, target_os = "macos"));
        #[cfg(target_os = "macos")]
        let macos_active_display_ready = super::macos_raw_input::has_active_display("");
        #[cfg(not(target_os = "macos"))]
        let macos_active_display_ready = true;
        #[cfg(target_os = "macos")]
        let macos_permissions = crate::macos_permissions::probe();
        #[cfg(not(target_os = "macos"))]
        let macos_accessibility_ready = true;
        #[cfg(target_os = "macos")]
        let macos_accessibility_ready = macos_permissions.accessibility;
        #[cfg(target_os = "macos")]
        let macos_input_permission_ready = macos_permissions.input_monitoring;
        #[cfg(not(target_os = "macos"))]
        let macos_input_permission_ready = false;
        // Windows and macOS start the monitor on demand, so readiness follows
        // what a start needs rather than whether the monitor runs now:
        // otherwise every start and stop would change the readiness revision
        // and void pending approvals and issued grants.
        #[cfg(target_os = "macos")]
        let input_ownership_ready = macos_input_permission_ready;
        #[cfg(windows)]
        let input_ownership_ready = true;
        #[cfg(not(any(windows, target_os = "macos")))]
        let input_ownership_ready = self.input_ownership_is_ready();
        let application_reason = application_readiness_reason(
            ceiling,
            observation
                .as_ref()
                .and_then(|result| result.as_ref().ok())
                .and_then(|desktop| desktop.foreground_application.as_ref())
                .map(|application| application.image_path.as_str()),
        );
        let (session_ready, session_reason) = if !ceiling.observation_enabled() {
            (
                false,
                Some(ComputerUseReadinessReason::DisabledByLocalCeiling),
            )
        } else if !desktop_provider_supported {
            (false, Some(ComputerUseReadinessReason::UnsupportedPlatform))
        } else if observation.as_ref().is_some_and(Result::is_ok) {
            (true, None)
        } else {
            (
                false,
                Some(ComputerUseReadinessReason::NoInteractiveSession),
            )
        };
        #[cfg(target_os = "macos")]
        let background_post_ready = super::macos_background_input::keyboard_ready();
        #[cfg(not(target_os = "macos"))]
        let background_post_ready = false;
        #[cfg(not(target_os = "linux"))]
        let ui_ready = session_ready && macos_accessibility_ready && application_reason.is_none();
        #[cfg(target_os = "linux")]
        let ui_ready = session_ready && super::linux_desktop::atspi::lifetime::ready();
        let documents =
            self.document_placeholders(ceiling, session_ready, &interactive_session_incarnation);
        let (numbers_ref, pages_ref, keynote_ref) =
            (documents.numbers.0, documents.pages.0, documents.keynote.0);
        #[cfg(target_os = "macos")]
        let (numbers_error, pages_error, keynote_error) =
            (documents.numbers.1, documents.pages.1, documents.keynote.1);
        #[cfg(target_os = "macos")]
        let iwork_reason = |ready: bool, failure: Option<ComputerUseReadinessReason>| {
            (!ready).then_some(
                if !ceiling.observation_enabled() || !ceiling.iwork_semantic {
                    ComputerUseReadinessReason::DisabledByLocalCeiling
                } else if !session_ready {
                    session_reason.unwrap_or(ComputerUseReadinessReason::NoInteractiveSession)
                } else {
                    failure.unwrap_or(ComputerUseReadinessReason::AdapterUnavailable)
                },
            )
        };
        #[cfg(not(target_os = "linux"))]
        let (screen_ready, screen_reason) = screen_capture_readiness(
            ceiling.observation_enabled(),
            desktop_provider_supported,
            session_ready,
            session_reason,
            allow_screen,
        );
        #[cfg(target_os = "macos")]
        let (screen_ready, screen_reason) = if screen_ready && !macos_permissions.screen_recording {
            (false, Some(ComputerUseReadinessReason::PermissionMissing))
        } else {
            (screen_ready, screen_reason)
        };
        #[cfg(target_os = "linux")]
        let (screen_ready, screen_reason) = {
            let ready = ceiling.observation_enabled()
                && allow_screen
                && display_selected
                && self.linux_desktop_identity().is_some()
                && self
                    .portal()
                    .and_then(|portal| portal.try_borrow_session(false).ok())
                    .is_some_and(|session| !session.closure_token().is_cancelled());
            (
                ready,
                (!ready).then_some(if !ceiling.observation_enabled() {
                    ComputerUseReadinessReason::DisabledByLocalCeiling
                } else if self.linux_desktop_identity().is_none() {
                    ComputerUseReadinessReason::NoInteractiveSession
                } else {
                    ComputerUseReadinessReason::PermissionMissing
                }),
            )
        };
        let (browser_readiness, browser_surface) = self.selected_browser_state();
        #[cfg(target_os = "linux")]
        let browser_session_ready = ceiling.enabled && self.linux_desktop_identity().is_some();
        #[cfg(not(target_os = "linux"))]
        let browser_session_ready = session_ready;
        let browser_ready = browser_provider_supported
            && browser_session_ready
            && ceiling.browser_semantic
            && browser_readiness
                .as_ref()
                .is_some_and(|readiness| readiness.connected)
            && browser_surface.is_some();
        let browser_reason = (!browser_ready).then_some(if !ceiling.browser_semantic {
            ComputerUseReadinessReason::DisabledByLocalCeiling
        } else if !browser_provider_supported {
            ComputerUseReadinessReason::UnsupportedPlatform
        } else if self.browser_extension.startup_failure().is_some() {
            ComputerUseReadinessReason::AdapterUnavailable
        } else if !browser_session_ready {
            ComputerUseReadinessReason::NoInteractiveSession
        } else {
            match browser_readiness
                .as_ref()
                .and_then(|readiness| readiness.reason)
            {
                Some(BrowserReadinessReason::HostPermissionMissing) => {
                    ComputerUseReadinessReason::PermissionMissing
                }
                _ => ComputerUseReadinessReason::AdapterUnavailable,
            }
        });
        let browser_adapter = browser_readiness
            .as_ref()
            .map(|readiness| ComputerUseAdapterRef {
                kind: match readiness.adapter.engine {
                    BrowserEngineKind::ChromeExtension => ComputerUseAdapterKind::BrowserExtension,
                },
                version: readiness.adapter.adapter_version.clone(),
            })
            .unwrap_or_else(|| ComputerUseAdapterRef {
                kind: ComputerUseAdapterKind::BrowserExtension,
                version: super::browser_extension_bridge::BROWSER_EXTENSION_VERSION.into(),
            });
        let outlook_handler = if outlook_provider_supported
            && session_ready
            && ceiling.communication_handoff_enabled()
        {
            super::outlook_new_handoff::probe_handler().ok()
        } else {
            None
        };
        let outlook_application_ref = outlook_handler.as_ref().and_then(|handler| {
            let snapshot_id = self.next_snapshot_id();
            self.issue_ref(
                &snapshot_id,
                &interactive_session_incarnation,
                ObjectKind::Application,
                ResolvedObject::Application {
                    window_handle: 0,
                    scoped_window_id: None,
                    process_id: 0,
                    image_path: handler.executable_path.clone(),
                    process_started_at: None,
                },
            )
            .ok()
        });
        let outlook_ready = outlook_application_ref.is_some();
        let outlook_reason =
            (!outlook_ready).then_some(if !ceiling.communication_handoff_enabled() {
                ComputerUseReadinessReason::DisabledByLocalCeiling
            } else if !outlook_provider_supported {
                ComputerUseReadinessReason::UnsupportedPlatform
            } else if !session_ready {
                session_reason.unwrap_or(ComputerUseReadinessReason::NoInteractiveSession)
            } else {
                ComputerUseReadinessReason::AdapterUnavailable
            });
        let outlook_adapter = ComputerUseAdapterRef {
            kind: ComputerUseAdapterKind::OutlookNewMailto,
            version: OUTLOOK_NEW_MAILTO_ADAPTER_VERSION.into(),
        };
        let adapter = ComputerUseAdapterRef {
            #[cfg(windows)]
            kind: ComputerUseAdapterKind::WindowsUia,
            #[cfg(target_os = "macos")]
            kind: ComputerUseAdapterKind::MacosAccessibility,
            #[cfg(target_os = "linux")]
            kind: ComputerUseAdapterKind::LinuxAtspi,
            #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
            kind: ComputerUseAdapterKind::WindowsUia,
            version: session_adapter_version,
        };
        let diagnostic_adapter = ComputerUseAdapterRef {
            kind: ComputerUseAdapterKind::SystemDiagnostics,
            version: system_diagnostics_adapter_version,
        };
        let diagnostic_reason = (!core_diagnostics_supported)
            .then_some(ComputerUseReadinessReason::UnsupportedPlatform);
        let service_status_ready =
            core_diagnostics_supported && super::collectors::service_status::ready();
        let service_status_reason =
            (!service_status_ready).then_some(if !core_diagnostics_supported {
                ComputerUseReadinessReason::UnsupportedPlatform
            } else {
                ComputerUseReadinessReason::AdapterUnavailable
            });
        let command_shells_available = !crate::exec_shells::available_exec_shells().is_empty();
        let command_ready = terminal_provider_supported && command_shells_available;
        let command_reason = (!command_ready).then_some(if !terminal_provider_supported {
            ComputerUseReadinessReason::UnsupportedPlatform
        } else {
            ComputerUseReadinessReason::AdapterUnavailable
        });
        let ui_session = observation
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .filter(|_| ui_ready)
            .and_then(|desktop| {
                self.issue_ref(
                    "",
                    &interactive_session_incarnation,
                    ObjectKind::DesktopSession,
                    ResolvedObject::DesktopSession {
                        session_id: desktop.session_id.clone(),
                    },
                )
                .ok()
            });
        let mut readiness = ComputerUseReadiness {
            schema_version: COMPUTER_USE_SCHEMA_VERSION,
            revision: 0,
            observed_at: desk_utils::datetime::rfc3339(observed_at),
            expires_at: desk_utils::datetime::rfc3339(expires_at),
            server_api_version: desk_server_version::SERVER_API_VERSION,
            os: std::env::consts::OS.into(),
            interactive_user_home: user_home::current(),
            interactive_session_incarnation,
            local_ceiling_revision: ceiling.revision,
            unattended_command_execution: false,
            unattended_desktop_actions: false,
            unattended_output_input: false,
            exec_sandbox: crate::worker::exec_sandbox::sandbox_support(),
            exec_identity: crate::worker::exec_sandbox::execution_identity(),
            capabilities: vec![
                ComputerUseCapabilityReadiness {
                    capability: Capability::SystemReadInfo,
                    adapter: diagnostic_adapter.clone(),
                    supported: core_diagnostics_supported,
                    ready: core_diagnostics_supported,
                    reason: diagnostic_reason,
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::SystemListProcesses,
                    adapter: diagnostic_adapter.clone(),
                    supported: core_diagnostics_supported,
                    ready: core_diagnostics_supported,
                    reason: diagnostic_reason,
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::SystemListNetworkPorts,
                    adapter: diagnostic_adapter.clone(),
                    supported: core_diagnostics_supported,
                    ready: core_diagnostics_supported,
                    reason: diagnostic_reason,
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::SystemListServices,
                    adapter: diagnostic_adapter.clone(),
                    supported: core_diagnostics_supported,
                    ready: service_status_ready,
                    reason: service_status_reason,
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::SystemListContainers,
                    adapter: diagnostic_adapter,
                    supported: core_diagnostics_supported,
                    ready: core_diagnostics_supported,
                    reason: diagnostic_reason,
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::CommandRunConfirmed,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::Terminal,
                        version: system_command_adapter_version,
                    },
                    supported: terminal_provider_supported,
                    ready: command_ready,
                    reason: command_reason,
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::DesktopInspectSession,
                    adapter: adapter.clone(),
                    supported: desktop_provider_supported,
                    ready: session_ready,
                    reason: session_reason,
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::AppLaunchConfirmed,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::NativeApplication,
                        version: desk_diagnose_core::application_launch::ADAPTER_VERSION.into(),
                    },
                    supported: cfg!(any(windows, target_os = "macos", target_os = "linux")),
                    ready: ceiling.enabled && application_catalog_host_available(),
                    reason: if !ceiling.enabled {
                        Some(ComputerUseReadinessReason::DisabledByLocalCeiling)
                    } else if !application_catalog_host_available() {
                        Some(ComputerUseReadinessReason::AdapterUnavailable)
                    } else {
                        None
                    },
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::AppList,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::NativeApplication,
                        version: desk_diagnose_core::ai_agent::APPLICATION_CATALOG_ADAPTER_VERSION
                            .into(),
                    },
                    supported: cfg!(any(windows, target_os = "macos", target_os = "linux")),
                    ready: ceiling.observation_enabled() && application_catalog_host_available(),
                    reason: if !ceiling.observation_enabled() {
                        Some(ComputerUseReadinessReason::DisabledByLocalCeiling)
                    } else if !application_catalog_host_available() {
                        Some(ComputerUseReadinessReason::AdapterUnavailable)
                    } else {
                        None
                    },
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::DesktopInspectUi,
                    adapter: ComputerUseAdapterRef {
                        kind: adapter.kind,
                        version: ui_adapter_version.clone(),
                    },
                    supported: desktop_provider_supported,
                    ready: ui_ready,
                    reason: (!ui_ready).then_some(if !ceiling.observation_enabled() {
                        ComputerUseReadinessReason::DisabledByLocalCeiling
                    } else if !macos_accessibility_ready {
                        ComputerUseReadinessReason::PermissionMissing
                    } else {
                        session_reason
                            .or(application_reason)
                            .unwrap_or(ComputerUseReadinessReason::AdapterUnavailable)
                    }),
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::DesktopRunUiActionsConfirmed,
                    adapter: ComputerUseAdapterRef {
                        kind: adapter.kind,
                        version: ui_adapter_version,
                    },
                    supported: semantic_action_supported,
                    ready: semantic_action_supported
                        && ui_ready
                        && input_ownership_ready
                        && ceiling.generic_semantic_ui,
                    reason: (!(semantic_action_supported
                        && ui_ready
                        && input_ownership_ready
                        && ceiling.generic_semantic_ui))
                        .then_some(if !semantic_action_supported {
                            ComputerUseReadinessReason::UnsupportedPlatform
                        } else if !ceiling.generic_semantic_ui {
                            ComputerUseReadinessReason::DisabledByLocalCeiling
                        } else if !macos_accessibility_ready
                            || cfg!(target_os = "macos") && !macos_input_permission_ready
                        {
                            ComputerUseReadinessReason::PermissionMissing
                        } else if !input_ownership_ready {
                            ComputerUseReadinessReason::AdapterUnavailable
                        } else {
                            session_reason
                                .or(application_reason)
                                .unwrap_or(ComputerUseReadinessReason::AdapterUnavailable)
                        }),
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::DesktopSendBackgroundInputConfirmed,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::MacosBackgroundInput,
                        version: "macos-background-input/v1".into(),
                    },
                    supported: cfg!(target_os = "macos"),
                    ready: cfg!(target_os = "macos")
                        && session_ready
                        && macos_accessibility_ready
                        && ceiling.generic_semantic_ui
                        && background_post_ready,
                    reason: if !cfg!(target_os = "macos") {
                        Some(ComputerUseReadinessReason::UnsupportedPlatform)
                    } else if !ceiling.generic_semantic_ui {
                        Some(ComputerUseReadinessReason::DisabledByLocalCeiling)
                    } else if !session_ready {
                        session_reason
                    } else if !macos_accessibility_ready || !background_post_ready {
                        Some(ComputerUseReadinessReason::PermissionMissing)
                    } else {
                        None
                    },
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::DesktopSendOutputInputConfirmed,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::LinuxWaylandOutput,
                        version: desk_diagnose_core::ai_agent::linux::OUTPUT_ADAPTER_VERSION.into(),
                    },
                    supported: cfg!(target_os = "linux"),
                    ready: wayland_output_ready,
                    reason: (!wayland_output_ready).then_some(if !cfg!(target_os = "linux") {
                        ComputerUseReadinessReason::UnsupportedPlatform
                    } else if !ceiling.observation_enabled() || !allow_screen {
                        ComputerUseReadinessReason::DisabledByLocalCeiling
                    } else if !display_selected {
                        ComputerUseReadinessReason::NoDisplaySelected
                    } else {
                        ComputerUseReadinessReason::AdapterUnavailable
                    }),
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::DesktopSendRawInputConfirmed,
                    adapter: ComputerUseAdapterRef {
                        kind: raw_input_adapter_kind,
                        version: raw_input_adapter_version,
                    },
                    supported: raw_input_supported,
                    ready: raw_input_supported
                        && session_ready
                        && application_reason.is_none()
                        && macos_accessibility_ready
                        && input_ownership_ready
                        && display_selected
                        && macos_active_display_ready
                        && ceiling.enabled
                        && ceiling.raw_input_fallback,
                    reason: (!(raw_input_supported
                        && session_ready
                        && application_reason.is_none()
                        && macos_accessibility_ready
                        && input_ownership_ready
                        && display_selected
                        && macos_active_display_ready
                        && ceiling.enabled
                        && ceiling.raw_input_fallback))
                        .then_some(if !raw_input_supported {
                            ComputerUseReadinessReason::UnsupportedPlatform
                        } else if !ceiling.enabled || !ceiling.raw_input_fallback {
                            ComputerUseReadinessReason::DisabledByLocalCeiling
                        } else if !display_selected || !macos_active_display_ready {
                            ComputerUseReadinessReason::NoDisplaySelected
                        } else if !macos_accessibility_ready
                            || (cfg!(target_os = "macos") && !macos_input_permission_ready)
                        {
                            ComputerUseReadinessReason::PermissionMissing
                        } else if !input_ownership_ready {
                            ComputerUseReadinessReason::AdapterUnavailable
                        } else {
                            session_reason
                                .or(application_reason)
                                .unwrap_or(ComputerUseReadinessReason::NoInteractiveSession)
                        }),
                },
                #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
                xlsx::readiness(ceiling, session_ready, session_reason),
                #[cfg(target_os = "macos")]
                ComputerUseCapabilityReadiness {
                    capability: Capability::SpreadsheetInspectLive,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::IworkNumbers,
                        version: IWORK_ADAPTER_VERSION.into(),
                    },
                    supported: true,
                    ready: numbers_ref.is_some(),
                    reason: iwork_reason(numbers_ref.is_some(), numbers_error),
                },
                #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
                xlsx::mutation_readiness(ceiling, session_ready, session_reason),
                #[cfg(target_os = "macos")]
                ComputerUseCapabilityReadiness {
                    capability: Capability::SpreadsheetUpdateLiveConfirmed,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::IworkNumbers,
                        version: IWORK_ADAPTER_VERSION.into(),
                    },
                    supported: true,
                    ready: numbers_ref.is_some(),
                    reason: iwork_reason(numbers_ref.is_some(), numbers_error),
                },
                #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
                docx::readiness(ceiling, session_ready, session_reason),
                #[cfg(target_os = "macos")]
                ComputerUseCapabilityReadiness {
                    capability: Capability::DocumentInspectLive,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::IworkPages,
                        version: IWORK_ADAPTER_VERSION.into(),
                    },
                    supported: true,
                    ready: pages_ref.is_some(),
                    reason: iwork_reason(pages_ref.is_some(), pages_error),
                },
                #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
                docx::mutation_readiness(ceiling, session_ready, session_reason),
                #[cfg(target_os = "macos")]
                ComputerUseCapabilityReadiness {
                    capability: Capability::DocumentReplaceLiveBodyConfirmed,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::IworkPages,
                        version: IWORK_ADAPTER_VERSION.into(),
                    },
                    supported: true,
                    ready: pages_ref.is_some(),
                    reason: iwork_reason(pages_ref.is_some(), pages_error),
                },
                #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
                pptx::readiness(ceiling, session_ready, session_reason),
                #[cfg(target_os = "macos")]
                ComputerUseCapabilityReadiness {
                    capability: Capability::PresentationInspectLive,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::IworkKeynote,
                        version: IWORK_ADAPTER_VERSION.into(),
                    },
                    supported: true,
                    ready: keynote_ref.is_some(),
                    reason: iwork_reason(keynote_ref.is_some(), keynote_error),
                },
                #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
                pptx::mutation_readiness(ceiling, session_ready, session_reason),
                #[cfg(target_os = "macos")]
                ComputerUseCapabilityReadiness {
                    capability: Capability::PresentationUpdateLiveConfirmed,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::IworkKeynote,
                        version: IWORK_ADAPTER_VERSION.into(),
                    },
                    supported: true,
                    ready: keynote_ref.is_some(),
                    reason: iwork_reason(keynote_ref.is_some(), keynote_error),
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::FileList,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::FileSystem,
                        version: file_adapter_version.clone(),
                    },
                    supported: file_provider_supported,
                    ready: file_provider_supported,
                    reason: (!file_provider_supported)
                        .then_some(ComputerUseReadinessReason::UnsupportedPlatform),
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::FileReadText,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::FileSystem,
                        version: file_adapter_version,
                    },
                    supported: file_provider_supported,
                    ready: file_provider_supported,
                    reason: (!file_provider_supported)
                        .then_some(ComputerUseReadinessReason::UnsupportedPlatform),
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::DocumentPreview,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::DocumentConversion,
                        version: desk_diagnose_core::ai_agent::DOCUMENT_CONVERSION_ADAPTER_VERSION
                            .into(),
                    },
                    supported: file_provider_supported,
                    ready: file_provider_supported,
                    reason: (!file_provider_supported)
                        .then_some(ComputerUseReadinessReason::UnsupportedPlatform),
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::DocumentConvertConfirmed,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::DocumentConversion,
                        version: desk_diagnose_core::ai_agent::DOCUMENT_CONVERSION_ADAPTER_VERSION
                            .into(),
                    },
                    supported: file_provider_supported,
                    ready: file_provider_supported,
                    reason: artifact_reason,
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::SpreadsheetInspectFiles,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::FileSystem,
                        version: spreadsheet_file_adapter_version.clone(),
                    },
                    supported: file_provider_supported,
                    ready: file_provider_supported,
                    reason: (!file_provider_supported)
                        .then_some(ComputerUseReadinessReason::UnsupportedPlatform),
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::SpreadsheetPreviewMerge,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::FileSystem,
                        version: spreadsheet_file_adapter_version.clone(),
                    },
                    supported: file_provider_supported,
                    ready: file_provider_supported,
                    reason: (!file_provider_supported)
                        .then_some(ComputerUseReadinessReason::UnsupportedPlatform),
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::SpreadsheetCreateFileConfirmed,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::FileSystem,
                        version: spreadsheet_file_adapter_version.clone(),
                    },
                    supported: file_provider_supported,
                    ready: file_provider_supported,
                    reason: artifact_reason,
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::DocumentCreateReportConfirmed,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::FileSystem,
                        version: spreadsheet_file_adapter_version,
                    },
                    supported: file_provider_supported,
                    ready: file_provider_supported,
                    reason: artifact_reason,
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::FileUpdateTextConfirmed,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::FileSystem,
                        version: desk_diagnose_core::ai_agent::TEXT_FILE_ADAPTER_VERSION.into(),
                    },
                    supported: text_file_supported,
                    ready: text_file_supported && text_file_storage_ready,
                    reason: if !text_file_supported {
                        Some(ComputerUseReadinessReason::UnsupportedPlatform)
                    } else if !text_file_storage_ready {
                        Some(ComputerUseReadinessReason::AdapterUnavailable)
                    } else {
                        artifact_reason
                    },
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::FileDeleteTextConfirmed,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::FileSystem,
                        version: desk_diagnose_core::ai_agent::TEXT_FILE_ADAPTER_VERSION.into(),
                    },
                    supported: text_file_supported,
                    ready: text_file_supported && text_file_storage_ready,
                    reason: if !text_file_supported {
                        Some(ComputerUseReadinessReason::UnsupportedPlatform)
                    } else if !text_file_storage_ready {
                        Some(ComputerUseReadinessReason::AdapterUnavailable)
                    } else {
                        artifact_reason
                    },
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::FileCreateTextConfirmed,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::FileSystem,
                        version: file_artifact_adapter_version.clone(),
                    },
                    supported: file_provider_supported,
                    ready: file_provider_supported,
                    reason: artifact_reason,
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::DirectoryCreateConfirmed,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::FileSystem,
                        version: file_artifact_adapter_version.clone(),
                    },
                    supported: file_provider_supported
                        && cfg!(any(target_os = "macos", target_os = "linux", windows)),
                    ready: file_provider_supported
                        && cfg!(any(target_os = "macos", target_os = "linux", windows)),
                    reason: artifact_reason,
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::SkillMaterializeBundleConfirmed,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::FileSystem,
                        version: file_artifact_adapter_version.clone(),
                    },
                    supported: file_provider_supported,
                    ready: file_provider_supported,
                    reason: artifact_reason,
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::DraftCreateLocalConfirmed,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::FileSystem,
                        version: file_artifact_adapter_version,
                    },
                    supported: file_provider_supported,
                    ready: file_provider_supported,
                    reason: artifact_reason,
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::DraftPrepareEmailConfirmed,
                    adapter: outlook_adapter,
                    supported: outlook_provider_supported,
                    ready: outlook_ready,
                    reason: outlook_reason,
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::TerminalReadOutput,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::Terminal,
                        version: terminal_adapter_version,
                    },
                    supported: terminal_provider_supported,
                    ready: terminal_provider_supported,
                    reason: (!terminal_provider_supported)
                        .then_some(ComputerUseReadinessReason::UnsupportedPlatform),
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::DesktopCaptureScreen,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::ScreenCapture,
                        version: screen_adapter_version,
                    },
                    supported: desktop_provider_supported,
                    ready: screen_ready,
                    reason: screen_reason,
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::BrowserObserve,
                    adapter: browser_adapter.clone(),
                    supported: browser_provider_supported,
                    ready: browser_ready,
                    reason: browser_reason,
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::BrowserNavigateConfirmed,
                    adapter: browser_adapter.clone(),
                    supported: browser_provider_supported,
                    ready: browser_ready,
                    reason: browser_reason,
                },
                ComputerUseCapabilityReadiness {
                    capability: Capability::BrowserInputConfirmed,
                    adapter: browser_adapter.clone(),
                    supported: browser_provider_supported,
                    ready: browser_ready,
                    reason: browser_reason,
                },
            ],
            context_references: ui_session
                .into_iter()
                .map(|object_ref| ComputerUseContextReference {
                    capability: Capability::DesktopInspectUi,
                    object_ref,
                })
                .chain(numbers_ref.into_iter().flat_map(|object_ref| {
                    [
                        Capability::SpreadsheetInspectLive,
                        Capability::SpreadsheetUpdateLiveConfirmed,
                    ]
                    .into_iter()
                    .map(move |capability| ComputerUseContextReference {
                        capability,
                        object_ref: object_ref.clone(),
                    })
                }))
                .chain(pages_ref.into_iter().flat_map(|object_ref| {
                    [
                        Capability::DocumentInspectLive,
                        Capability::DocumentReplaceLiveBodyConfirmed,
                    ]
                    .into_iter()
                    .map(move |capability| ComputerUseContextReference {
                        capability,
                        object_ref: object_ref.clone(),
                    })
                }))
                .chain(keynote_ref.into_iter().flat_map(|object_ref| {
                    [
                        Capability::PresentationInspectLive,
                        Capability::PresentationUpdateLiveConfirmed,
                    ]
                    .into_iter()
                    .map(move |capability| ComputerUseContextReference {
                        capability,
                        object_ref: object_ref.clone(),
                    })
                }))
                .chain(browser_surface.into_iter().flat_map(|object_ref| {
                    [
                        Capability::BrowserObserve,
                        Capability::BrowserNavigateConfirmed,
                        Capability::BrowserInputConfirmed,
                    ]
                    .into_iter()
                    .map(move |capability| ComputerUseContextReference {
                        capability,
                        object_ref: object_ref.clone(),
                    })
                }))
                .chain(outlook_application_ref.into_iter().map(|object_ref| {
                    ComputerUseContextReference {
                        capability: Capability::DraftPrepareEmailConfirmed,
                        object_ref,
                    }
                }))
                .collect(),
        };
        readiness.revision = self.stable_readiness_revision(&readiness);
        readiness
    }

    fn document_placeholders(
        &self,
        ceiling: &ComputerUseSettings,
        session_ready: bool,
        incarnation: &str,
    ) -> DocumentPlaceholders {
        #[cfg(not(target_os = "macos"))]
        let _ = (ceiling, session_ready, incarnation);
        #[cfg(target_os = "macos")]
        let placeholder = |application, object_kind| {
            let snapshot_id = self.next_snapshot_id();
            self.issue_ref(
                &snapshot_id,
                incarnation,
                object_kind,
                ResolvedObject::FrontDocument { application },
            )
        };
        #[cfg(target_os = "macos")]
        let iwork = |application, object_kind| {
            if !session_ready || !ceiling.iwork_semantic {
                return (None, None);
            }
            match super::macos_iwork_adapter::available(application).and_then(|()| {
                placeholder(front_document_application(application), object_kind)
                    .map_err(|_| ComputerUseReadinessReason::AdapterUnavailable)
            }) {
                Ok(reference) => (Some(reference), None),
                Err(reason) => (None, Some(reason)),
            }
        };
        #[cfg(target_os = "macos")]
        return DocumentPlaceholders {
            numbers: iwork(
                super::macos_iwork_adapter::IworkApplication::Numbers,
                ObjectKind::Range,
            ),
            pages: iwork(
                super::macos_iwork_adapter::IworkApplication::Pages,
                ObjectKind::Document,
            ),
            keynote: iwork(
                super::macos_iwork_adapter::IworkApplication::Keynote,
                ObjectKind::Slide,
            ),
        };
        #[cfg(not(target_os = "macos"))]
        DocumentPlaceholders {
            numbers: (None, None),
            pages: (None, None),
            keynote: (None, None),
        }
    }

    #[cfg(any(test, target_os = "macos"))]
    /// Resolve a document reference for an approved read. A placeholder is
    /// bound here, inside the read, to what `observe` finds; the same
    /// reference then keeps that document. Writes never bind: they use
    /// `resolve_ref`, which rejects an unread placeholder.
    pub(crate) fn resolve_front_document(
        &self,
        reference: &ObjectRef,
        observe: impl FnOnce(FrontDocumentApplication) -> Result<ResolvedObject, AgentError>,
    ) -> Result<ResolvedObject, AgentError> {
        let stored = self.resolve_stored(reference)?;
        let ResolvedObject::FrontDocument { application } = stored else {
            return Ok(stored);
        };
        let resolved = observe(application)?;
        let mut objects = self.objects.lock().map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "Computer Use object store is unavailable",
                true,
            )
        })?;
        let stored = objects
            .get_mut(&reference_storage_key(
                &reference.token,
                &reference.snapshot_id,
            ))
            .ok_or_else(|| {
                error(
                    AgentErrorKind::InvalidInput,
                    "the document reference is no longer available; select the document again",
                    false,
                )
            })?;
        match &stored.resolved {
            // Another read bound it first; keep that binding.
            ResolvedObject::FrontDocument { .. } => stored.resolved = resolved.clone(),
            bound => return Ok(bound.clone()),
        }
        Ok(resolved)
    }

    /// A readiness revision is a material-state fence, not a heartbeat
    /// sequence. Reusing it across equivalent reports lets a freshly approved
    /// grant survive timestamp refreshes while still invalidating immediately
    /// when the session incarnation, local ceiling, adapter readiness, or
    /// context-capability availability changes.
    fn stable_readiness_revision(&self, readiness: &ComputerUseReadiness) -> u64 {
        let fingerprint = ReadinessFingerprint {
            server_api_version: readiness.server_api_version,
            os: readiness.os.clone(),
            interactive_user_home: readiness.interactive_user_home.clone(),
            interactive_session_incarnation: readiness.interactive_session_incarnation.clone(),
            local_ceiling_revision: readiness.local_ceiling_revision,
            exec_sandbox: readiness.exec_sandbox,
            exec_identity: readiness.exec_identity,
            capabilities: readiness.capabilities.clone(),
            context_capabilities: readiness
                .context_references
                .iter()
                .map(|reference| reference.capability)
                .collect(),
            browser_adapter: self
                .selected_browser_state()
                .0
                .map(|readiness| readiness.adapter),
        };
        let mut state = self
            .readiness_revision_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(current) = state.as_ref()
            && current.fingerprint == fingerprint
        {
            return current.revision;
        }
        let revision = self.readiness_revision.fetch_add(1, Ordering::Relaxed) + 1;
        *state = Some(ReadinessRevisionState {
            fingerprint,
            revision,
        });
        revision
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn inspect_iwork(
        &self,
        application: super::macos_iwork_adapter::IworkApplication,
        params: &LiveDocumentInspectParams,
        ceiling: &ComputerUseSettings,
    ) -> Result<LiveDocumentInspectOutput, AgentError> {
        ensure_observation_enabled(ceiling)?;
        if !ceiling.iwork_semantic {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "iWork semantic observation is disabled in device-local settings",
                false,
            ));
        }
        if params.max_bytes < 1_024 || params.max_bytes > MAX_COMPUTER_USE_INSPECT_BYTES {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "iWork inspection byte bounds exceed the device ceiling",
                false,
            ));
        }
        let observed = super::macos_iwork_adapter::observe(application)?;
        let resolved = iwork_resolved_object(&observed);
        let batch_source = None;
        if let Some(expected) = &params.target
            && self.resolve_front_document(expected, |bound| {
                if bound == front_document_application(application) {
                    Ok(resolved.clone())
                } else {
                    Err(error(
                        AgentErrorKind::InvalidInput,
                        "the selected document belongs to another application",
                        false,
                    ))
                }
            })? != resolved
        {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "the iWork target changed during semantic observation",
                false,
            ));
        }
        let desktop = self.observe_desktop()?;
        let snapshot_id = self.next_snapshot_id();
        let incarnation = format!(
            "{}:{}",
            desktop.session_id,
            self.current_incarnation_nonce()
        );
        let (adapter_kind, projection) = match observed {
            super::macos_iwork_adapter::IworkObservation::Numbers {
                locator,
                value,
                formula,
                formatted_value,
            } => {
                let document = self.issue_ref(
                    &snapshot_id,
                    &incarnation,
                    ObjectKind::Document,
                    resolved.clone(),
                )?;
                let worksheet = self.issue_ref(
                    &snapshot_id,
                    &incarnation,
                    ObjectKind::Worksheet,
                    resolved.clone(),
                )?;
                let range =
                    self.issue_ref(&snapshot_id, &incarnation, ObjectKind::Range, resolved)?;
                (
                    ComputerUseAdapterKind::IworkNumbers,
                    LiveDocumentProjection::Spreadsheet {
                        document,
                        worksheet,
                        range,
                        sheet_name: locator.sheet_name,
                        table_name: locator.table_name,
                        address: locator.cell_address,
                        value,
                        formula,
                        formatted_value,
                    },
                )
            }
            super::macos_iwork_adapter::IworkObservation::Pages { locator, body_text } => {
                let document = self.issue_ref(
                    &snapshot_id,
                    &incarnation,
                    ObjectKind::Document,
                    resolved.clone(),
                )?;
                (
                    ComputerUseAdapterKind::IworkPages,
                    LiveDocumentProjection::Document {
                        document,
                        body_sha256: locator.before_sha256,
                        body_text,
                    },
                )
            }
            super::macos_iwork_adapter::IworkObservation::Keynote {
                locator,
                title,
                presenter_notes,
            } => {
                let presentation = self.issue_ref(
                    &snapshot_id,
                    &incarnation,
                    ObjectKind::Presentation,
                    resolved.clone(),
                )?;
                let slide =
                    self.issue_ref(&snapshot_id, &incarnation, ObjectKind::Slide, resolved)?;
                (
                    ComputerUseAdapterKind::IworkKeynote,
                    LiveDocumentProjection::Presentation {
                        presentation,
                        slide,
                        slide_number: locator.slide_number,
                        title,
                        presenter_notes,
                    },
                )
            }
        };
        let output = LiveDocumentInspectOutput {
            snapshot_id,
            adapter: ComputerUseAdapterRef {
                kind: adapter_kind,
                version: super::macos_iwork_adapter::IWORK_ADAPTER_VERSION.into(),
            },
            projection,
            batch_source,
        };
        let encoded_bytes = serde_json::to_vec(&output)
            .map_err(|_| {
                error(
                    AgentErrorKind::Internal,
                    "cannot encode iWork projection",
                    true,
                )
            })?
            .len();
        if encoded_bytes > params.max_bytes as usize {
            return Err(error(
                AgentErrorKind::OutputLimitExceeded,
                "the iWork semantic projection exceeds the requested byte budget",
                false,
            ));
        }
        Ok(output)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn preflight_iwork_action(
        &self,
        target: &ObjectRef,
        action: &ComputerActionKind,
        ceiling: &ComputerUseSettings,
    ) -> Result<(), AgentError> {
        if !ceiling.enabled || !ceiling.iwork_semantic {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "iWork semantic mutation is disabled by the host-local ceiling",
                false,
            ));
        }
        let resolved = self.resolve_ref(target)?;
        let compatible = matches!(
            (&resolved, action),
            (
                ResolvedObject::IworkNumbersCell { .. },
                ComputerActionKind::SpreadsheetLive(_)
            ) | (
                ResolvedObject::IworkPagesDocument { .. },
                ComputerActionKind::DocumentLive(_)
            ) | (
                ResolvedObject::IworkKeynoteSlide { .. },
                ComputerActionKind::PresentationLive(_)
            )
        );
        if !compatible {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "the iWork action does not match its typed object reference",
                false,
            ));
        }
        let formula_context = match (&resolved, action) {
            (
                ResolvedObject::IworkNumbersCell {
                    sheet_name,
                    cell_address,
                    ..
                },
                ComputerActionKind::SpreadsheetLive(
                    desk_agent_protocol::computer_use::SpreadsheetLivePatchAction::SetCellFormula {
                        formula,
                    },
                ),
            ) => Some((sheet_name, cell_address, formula)),
            _ => None,
        };
        if let Some((sheet_name, cell_address, formula)) = formula_context {
            desk_diagnose_core::spreadsheet_formula::validate_formula_patch(
                formula,
                cell_address,
                desk_diagnose_core::spreadsheet_formula::FORMULA_LOCALE_V1,
                std::slice::from_ref(sheet_name),
            )
            .map_err(|validation_error| {
                error(
                    AgentErrorKind::InvalidInput,
                    &validation_error.to_string(),
                    false,
                )
            })?;
        }
        Ok(())
    }

    /// `before_write` is checked immediately before each native live write,
    /// after the target was re-resolved and verified.
    #[cfg(target_os = "macos")]
    pub(crate) fn execute_iwork_action(
        &self,
        target: &ObjectRef,
        action: &ComputerActionKind,
        ceiling: &ComputerUseSettings,
        before_write: &(dyn Fn() -> Result<(), AgentError> + Sync),
    ) -> Result<SemanticActionResult, AgentError> {
        self.preflight_iwork_action(target, action, ceiling)?;
        let resolved = self.resolve_ref(target)?;
        let result = match (resolved, action) {
            (
                ResolvedObject::IworkNumbersCell {
                    document_identity_sha256,
                    sheet_name,
                    table_name,
                    cell_address,
                    before_sha256,
                },
                ComputerActionKind::SpreadsheetLive(action),
            ) => super::macos_iwork_adapter::apply_numbers(
                &super::macos_iwork_adapter::NumbersCellLocator {
                    document_identity_sha256,
                    sheet_name,
                    table_name,
                    cell_address,
                    before_sha256,
                },
                action,
                before_write,
            )?,
            (
                ResolvedObject::IworkPagesDocument {
                    document_identity_sha256,
                    before_sha256,
                },
                ComputerActionKind::DocumentLive(action),
            ) => super::macos_iwork_adapter::apply_pages(
                &super::macos_iwork_adapter::PagesDocumentLocator {
                    document_identity_sha256,
                    before_sha256,
                },
                action,
                before_write,
            )?,
            (
                ResolvedObject::IworkKeynoteSlide {
                    document_identity_sha256,
                    slide_number,
                    title_before_sha256,
                    notes_before_sha256,
                },
                ComputerActionKind::PresentationLive(action),
            ) => super::macos_iwork_adapter::apply_keynote(
                &super::macos_iwork_adapter::KeynoteSlideLocator {
                    document_identity_sha256,
                    slide_number,
                    title_before_sha256,
                    notes_before_sha256,
                },
                action,
                before_write,
            )?,
            _ => {
                return Err(error(
                    AgentErrorKind::InvalidInput,
                    "the iWork action target became incompatible",
                    false,
                ));
            }
        };
        Ok(SemanticActionResult {
            changed: result.changed,
            verified: result.verified,
            summary: result.summary,
            output: None,
        })
    }

    #[cfg(test)]
    pub fn inspect_desktop_ui(
        &self,
        params: &UiInspectParams,
        ceiling: &ComputerUseSettings,
    ) -> Result<UiInspectOutput, AgentError> {
        self.inspect_granted_ui(params, ceiling, None, UiAncestorTuning::default())
    }

    pub(super) fn inspect_granted_ui(
        &self,
        params: &UiInspectParams,
        ceiling: &ComputerUseSettings,
        grant: Option<(jiff::Timestamp, &SharedSettings)>,
        tuning: UiAncestorTuning,
    ) -> Result<UiInspectOutput, AgentError> {
        match self.inspect_ui_sample(params, ceiling, None, ui_matcher(params)?, grant, tuning)? {
            desk_agent_protocol::ReadContextOutput::DesktopUiInspect(output) => Ok(output),
            _ => unreachable!("single UI sample"),
        }
    }

    fn inspect_ui_sample(
        &self,
        params: &UiInspectParams,
        ceiling: &ComputerUseSettings,
        mut report: Option<desk_agent_protocol::computer_use::UiWaitReport>,
        matcher: UiMatcher,
        grant: Option<(jiff::Timestamp, &SharedSettings)>,
        tuning: UiAncestorTuning,
    ) -> Result<desk_agent_protocol::ReadContextOutput, AgentError> {
        use desk_agent_protocol::{ReadContextOutput, computer_use::UiWaitStatus};
        params
            .validate_selection()
            .map_err(|message| error(AgentErrorKind::InvalidInput, message, false))?;
        ensure_observation_enabled(ceiling)?;
        if params.max_depth == 0
            || params.max_depth > MAX_UI_INSPECT_DEPTH
            || params.max_nodes == 0
            || params.max_nodes > MAX_COMPUTER_USE_INSPECT_NODES
            || params.max_bytes == 0
            || params.max_bytes > MAX_COMPUTER_USE_INSPECT_BYTES
        {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "desktop UI inspection bounds exceed the device ceiling",
                false,
            ));
        }
        let stable_target = params
            .query
            .as_ref()
            .and_then(|q| q.element_id.as_deref())
            .map(|id| self.resolve_ui_identity(id))
            .transpose()?;
        let resolved_root = if let Some(root) = params.root.as_ref() {
            match root.object_kind {
                ObjectKind::DesktopSession
                | ObjectKind::Application
                | ObjectKind::Window
                | ObjectKind::UiElement => {}
                _ => {
                    return Err(error(
                        AgentErrorKind::InvalidInput,
                        "desktop UI inspection root has an incompatible object kind",
                        false,
                    ));
                }
            }
            if root.token.starts_with("scope-") && params.element_only && stable_target.is_none() {
                return Err(error(
                    AgentErrorKind::InvalidInput,
                    "Search within the container to identify a control before reading it directly",
                    false,
                ));
            }
            Some(self.resolve_inspection_root(root)?)
        } else {
            stable_target.clone()
        };

        let observed = self.observe_desktop()?;
        let finish = self.prepare_retirements(params, ceiling, &observed.session_id, grant);
        if let Some(ResolvedObject::DesktopSession { session_id }) = &resolved_root
            && *session_id == observed.session_id
        {
            if params.element_only {
                return Err(error(
                    AgentErrorKind::InvalidInput,
                    "select an Application or UI root before searching controls",
                    false,
                ));
            }
            let mut output =
                self.inspect_application_catalog(session_id, params, ceiling, matcher)?;
            finish(&mut output);
            return Ok(ReadContextOutput::DesktopUiInspect(output));
        }
        let selected_application = ui_platform::selected_application(resolved_root.as_ref())?;
        #[cfg(windows)]
        let foreground_identity = observed
            .foreground_application
            .as_ref()
            .and_then(|app| app.process_started_at.map(|start| (app.process_id, start)));
        let application = selected_application
            .or(observed.foreground_application)
            .ok_or_else(|| {
                error(
                    AgentErrorKind::SessionUnavailable,
                    "the interactive desktop has no foreground application",
                    true,
                )
            })?;
        if !ceiling.application_allowed(&application.image_path) {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "the selected application is not in the device-local Computer Use allowlist",
                false,
            ));
        }
        let selected_window = match &resolved_root {
            Some(ResolvedObject::Window { fingerprint, .. })
            | Some(ResolvedObject::UiElement { fingerprint, .. }) => Some(fingerprint.clone()),
            _ => None,
        };
        match resolved_root {
            Some(ResolvedObject::DesktopSession { session_id })
                if session_id == observed.session_id => {}
            Some(ResolvedObject::Application {
                window_handle,
                scoped_window_id,
                process_id,
                image_path,
                process_started_at,
            }) if window_handle == application.window_handle
                && scoped_window_id == application.scoped_window_id
                && process_id == application.process_id
                && path_eq(&image_path, &application.image_path)
                && process_started_at == application.process_started_at => {}
            Some(ResolvedObject::Window {
                process_id,
                scoped_window_id,
                image_path,
                ..
            })
            | Some(ResolvedObject::UiElement {
                process_id,
                scoped_window_id,
                image_path,
                ..
            }) if process_id == application.process_id
                && scoped_window_id == application.scoped_window_id
                && path_eq(&image_path, &application.image_path) => {}
            None => {}
            Some(_) => {
                return Err(error(
                    AgentErrorKind::InvalidInput,
                    "the UI inspection root is stale or does not match the selected application",
                    false,
                ));
            }
        }

        let mut native_params = params.clone();
        if let Some(ResolvedObject::UiElement { fingerprint, .. }) = &stable_target {
            native_params
                .query
                .as_mut()
                .expect("stable query")
                .element_id = Some(fingerprint.clone());
            if params.root.is_none() {
                native_params.element_only = true;
            }
        }
        if let Some(report) = &report {
            native_params.max_nodes -= report.visited_nodes;
            native_params.max_bytes -= report.read_bytes;
        }
        let (mut collected, adapter_kind, adapter_version) = ui_platform::collect(
            &application,
            &native_params,
            selected_window.as_deref(),
            matcher,
            tuning,
        )?;
        #[cfg(windows)]
        if let (Some(foreground), Some(start)) =
            (foreground_identity, application.process_started_at)
        {
            collected.application_state = Some(
                desk_agent_protocol::computer_use::ApplicationState::from_native_flags(
                    false,
                    foreground == (application.process_id, start),
                ),
            );
        }

        if let Some(usage) = report.as_mut() {
            ui_wait::record_sample(params, usage, &collected);
            if usage.status != UiWaitStatus::Matched {
                return Ok(ReadContextOutput::DesktopUiWaitUnmatched(usage.clone()));
            }
        }
        let collapsed = if params.overview
            && params.query.as_ref().is_none_or(|q| !q.has_filters())
            && !params.element_only
        {
            fold_ui_collections(&mut collected)
        } else {
            std::collections::HashMap::new()
        };

        ui_platform::validate_lifetime(&application)?;
        let snapshot_id = self.next_snapshot_id();
        let incarnation = format!(
            "{}:{}",
            observed.session_id,
            self.current_incarnation_nonce()
        );
        let application_ref = self.issue_ref(
            &snapshot_id,
            &incarnation,
            ObjectKind::Application,
            ResolvedObject::Application {
                window_handle: application.window_handle,
                scoped_window_id: application.scoped_window_id,
                process_id: application.process_id,
                image_path: application.image_path.clone(),
                process_started_at: application.process_started_at,
            },
        )?;
        let mut output = UiInspectOutput {
            retirements: vec![],
            application_token: Some(application_ref.token),
            wait: report,
            adapter: ComputerUseAdapterRef {
                kind: adapter_kind,
                version: adapter_version.into(),
            },
            nodes: Vec::with_capacity(collected.nodes.len()),
            application_state: None,
            focus_node: None,
            context_ancestors: Vec::new(),
            context_edges: Vec::new(),
            owner_selectable_windows: Vec::new(),
            truncated: collected.truncated,
        };
        let effective_max_bytes = ui_result_limit(params);
        let mut remaining =
            effective_max_bytes.saturating_sub(inspect_output_serialized_len(&output)?);
        let mut paths = Vec::with_capacity(collected.nodes.len());
        for mut node in collected.nodes {
            let window_projection = if ui_platform::is_window(&node) {
                let object_ref = self.issue_ref(
                    &snapshot_id,
                    &incarnation,
                    ObjectKind::Window,
                    ResolvedObject::Window {
                        process_id: application.process_id,
                        scoped_window_id: application.scoped_window_id,
                        image_path: application.image_path.clone(),
                        fingerprint: node.fingerprint.clone(),
                    },
                )?;
                Some(UiWindowProjection {
                    object_ref,
                    title: node.name.clone(),
                })
            } else {
                None
            };
            node.collapsed_children = node
                .collapsed_children
                .saturating_add(collapsed.get(&node.fingerprint).copied().unwrap_or(0));
            paths.push(ui_context::NodePath::take(&mut node, params.wait.is_none()));
            let projection =
                self.project_control(node, &application, &snapshot_id, &incarnation)?;
            if !push_observed_node(&mut output, &mut remaining, projection, window_projection)? {
                output.truncated = true;
                break;
            }
        }
        let oversized = inspect_output_serialized_len(&output)? > effective_max_bytes;
        if let Some(mut wait) = output.wait.clone()
            && (output.truncated || oversized || output.nodes.is_empty())
        {
            wait.status = UiWaitStatus::Indeterminate;
            return Ok(ReadContextOutput::DesktopUiWaitUnmatched(wait));
        }
        if oversized
            || ((params.element_only || stable_target.is_some())
                && output.truncated
                && output.nodes.is_empty())
        {
            return Err(error(
                AgentErrorKind::OutputLimitExceeded,
                "the desktop UI budget is too small for the observation or selected control; increase max_bytes within the authorized limit",
                false,
            ));
        }
        finish(&mut output);
        if params.wait.is_none() {
            let context = ui_context::ObservationContext {
                params: &native_params,
                application: &application,
                incarnation: &incarnation,
                byte_limit: effective_max_bytes,
                tuning,
                root: selected_window.as_deref(),
            };
            paths.truncate(output.nodes.len());
            self.attach_ui_context(
                &mut output,
                paths,
                collected.focus_node,
                collected.application_state,
                context,
            );
        }
        if application_ref.snapshot_id != self.identity_snapshot() {
            return Err(error(
                AgentErrorKind::SessionUnavailable,
                "UI identity changed during inspection",
                true,
            ));
        }
        Ok(ReadContextOutput::DesktopUiInspect(output))
    }

    /// Browser or local-human input preempts writers and invalidates snapshots before
    /// the input is injected. The read-only paired Office document identity is
    /// retained: an Office read resolves it and independently rechecks the current
    /// bridge document hash, while discarding it here creates a readiness-cache
    /// race immediately after the owner opens or uses the task pane. A later
    /// mutation still cannot reuse Worksheet, Range, or coordinate snapshots.
    /// Native semantic UI identities survive input but are relocated and checked
    /// against the live Accessibility tree before each action. AI adapter input will use a
    /// separate marked path when mutation is implemented.
    pub fn note_browser_input(&self) {
        self.note_user_input(InputPreemptionSource::Browser, false);
    }

    pub fn note_external_input(&self) {
        self.note_user_input(InputPreemptionSource::LocalExternal, false);
    }

    /// Record an `Escape` key press. On double-`Esc` within the E-Stop window,
    /// trips the atomic stop flag before taking any lock and cancels eligible
    /// collaboration leases.
    pub fn note_escape_press(&self, now_ms: u64) -> bool {
        let stopped = self.writer_lease.note_escape_press(now_ms);
        if stopped {
            self.human_input_epoch.fetch_add(1, Ordering::SeqCst);
        }
        stopped
    }

    /// Pause AI collaboration without locking the device or altering policy.
    pub fn pause_ai(&self) -> u64 {
        let generation = self.writer_lease.pause_ai();
        self.human_input_epoch.fetch_add(1, Ordering::SeqCst);
        generation
    }

    /// Resume AI collaboration on a fresh generation (old work stays dead).
    pub fn resume_ai(&self) -> u64 {
        self.writer_lease.resume_ai()
    }

    /// Trigger atomic emergency stop immediately (mutex-free flag flip first).
    pub fn trigger_emergency_stop(&self) -> u64 {
        let generation = self.writer_lease.trigger_emergency_stop();
        self.human_input_epoch.fetch_add(1, Ordering::SeqCst);
        generation
    }

    /// Whether AI pause or emergency stop currently blocks collaboration input.
    #[must_use]
    pub fn is_collaboration_halted(&self) -> bool {
        let flags = self.writer_lease.control_flags();
        flags.is_emergency_stopped() || flags.is_ai_paused()
    }

    pub fn acquire_writer_lease(
        &self,
        request: WriterLeaseRequest,
    ) -> Result<WriterLeaseState, AgentError> {
        self.acquire_desktop_writer(request, None)
    }

    pub(crate) fn acquire_desktop_writer(
        &self,
        request: WriterLeaseRequest,
        desktop: Option<desk_agent_protocol::desktop_assistance::DesktopActionBinding>,
    ) -> Result<WriterLeaseState, AgentError> {
        if request.scope == WriterLeaseScope::FileWorker {
            self.validate_file_worker_incarnation(&request.interactive_session_incarnation)?;
            return self.writer_lease.acquire_desktop(
                request,
                self.human_input_epoch.load(Ordering::SeqCst),
                desktop,
            );
        }
        let active_incarnation = self
            .active_session_incarnation
            .lock()
            .map_err(|_| {
                error(
                    AgentErrorKind::Internal,
                    "Computer Use active session state is unavailable",
                    true,
                )
            })?
            .clone();
        if active_incarnation.as_deref() != Some(request.interactive_session_incarnation.as_str()) {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "Computer Use writer lease targets a stale interactive session incarnation",
                false,
            ));
        }
        self.writer_lease.acquire_desktop(
            request,
            self.human_input_epoch.load(Ordering::SeqCst),
            desktop,
        )
    }

    pub fn require_writer_lease(
        &self,
        execution_generation: &str,
    ) -> Result<WriterLeaseState, AgentError> {
        let state = self.writer_lease.require_active(
            execution_generation,
            self.human_input_epoch.load(Ordering::SeqCst),
        )?;
        if state.request.scope == WriterLeaseScope::FileWorker {
            self.validate_file_worker_incarnation(&state.request.interactive_session_incarnation)?;
            return Ok(state);
        }
        let active_incarnation = self
            .active_session_incarnation
            .lock()
            .map_err(|_| {
                error(
                    AgentErrorKind::Internal,
                    "Computer Use active session state is unavailable",
                    true,
                )
            })?
            .clone();
        if active_incarnation.as_deref()
            != Some(state.request.interactive_session_incarnation.as_str())
        {
            return Err(error(
                AgentErrorKind::Cancelled,
                "Computer Use writer lease was fenced by an interactive session change",
                false,
            ));
        }
        Ok(state)
    }

    fn validate_file_worker_incarnation(&self, incarnation: &str) -> Result<(), AgentError> {
        // File actions have no foreground UI dependency. The server-issued
        // readiness incarnation still binds them to this exact worker, while
        // the shared coordinator enforces single-writer, expiry and preemption.
        if incarnation.split_once(':').map(|(_, nonce)| nonce)
            != Some(self.current_incarnation_nonce().as_str())
        {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "file writer lease targets a stale worker incarnation",
                false,
            ));
        }
        Ok(())
    }

    /// The publishing phase can no longer be cancelled. Report this to the
    /// controller rather than claiming every matching action stopped.
    pub(crate) fn interrupt_desktop_writer(
        &self,
        fence: &crate::desktop_interrupt::DesktopFence,
    ) -> bool {
        let Some(state) = self.writer_lease.snapshot() else {
            return true;
        };
        if !state.desktop.as_ref().is_some_and(|b| fence.revoked(b)) {
            return true;
        }
        let request = state.request;
        let cancel = desk_agent_protocol::computer_use::ComputerActionCancel {
            work_id: request.work_id,
            action_request_id: request.action_request_id,
            execution_generation: request.execution_generation,
            reason: "desktop execution revoked".into(),
        };
        self.cancel_writer_lease(&cancel, &request.approved_actor_id)
            || self
                .writer_lease
                .snapshot()
                .is_none_or(|s| s.request.execution_generation != cancel.execution_generation)
    }

    pub fn cancel_writer_lease(
        &self,
        cancel: &desk_agent_protocol::computer_use::ComputerActionCancel,
        approved_actor_id: &str,
    ) -> bool {
        let cancelled = self.writer_lease.cancel(cancel, approved_actor_id);
        #[cfg(target_os = "linux")]
        if cancelled {
            self.cancel_linux_input_action(cancel, approved_actor_id);
        }
        cancelled
    }

    pub fn release_writer_lease(&self, execution_generation: &str) -> bool {
        let released = self.writer_lease.release(execution_generation);
        #[cfg(target_os = "linux")]
        if released {
            self.clear_linux_input_action(execution_generation);
        }
        released
    }

    /// `keep_identity_checked` also keeps references that verify their own
    /// identity before use: the registered mail handler, which a handoff
    /// re-resolves and compares, and Windows file batches, which recheck their
    /// source hash and length before publishing. It is set when a monitor
    /// starts, where no input was actually seen.
    fn note_user_input(&self, source: InputPreemptionSource, keep_identity_checked: bool) {
        self.human_input_epoch.fetch_add(1, Ordering::SeqCst);
        self.writer_lease.preempt(source);
        if let Ok(mut objects) = self.objects.lock() {
            let before = objects.len();
            objects.retain(|_, object| {
                // An unread document placeholder holds no content.
                if matches!(&object.resolved, ResolvedObject::LaunchTarget { .. })
                    || object.resolved.is_front_document()
                {
                    return true;
                }
                if keep_identity_checked
                    && matches!(
                        &object.resolved,
                        ResolvedObject::Application {
                            process_id: 0,
                            process_started_at: None,
                            ..
                        }
                    )
                {
                    return true;
                }
                if object.is_file_observation() {
                    return true;
                }
                // Native semantic targets are process-bound identities, not coordinates.
                // Approval clicks must not erase them. Native preflight and execution
                // both relocate the fingerprint and validate the supported action.
                // Writer leases are still preempted above on every human input.
                #[cfg(any(windows, target_os = "macos"))]
                if matches!(
                    &object.resolved,
                    ResolvedObject::UiElement { .. } | ResolvedObject::Window { .. }
                ) {
                    return true;
                }
                // Native application/session selectors are read identities, not
                // UI snapshots. Clicking the picker must not invalidate them.
                // Session changes and expiry still invalidate every selector.
                #[cfg(any(windows, target_os = "macos"))]
                if matches!(
                    &object.resolved,
                    ResolvedObject::DesktopSession { .. }
                        | ResolvedObject::Application {
                            process_started_at: Some(_),
                            ..
                        }
                ) {
                    return true;
                }
                false
            });
            log::debug!(
                "[computer-use-ref] user input source={source:?} epoch={} retained={} removed={}",
                self.human_input_epoch.load(Ordering::SeqCst),
                objects.len(),
                before.saturating_sub(objects.len()),
            );
        }
    }

    fn update_active_session_incarnation(&self, next: Option<String>) {
        let mut identity_changed = false;
        // An unavailable observation (including revoked access) fences live
        // operations but does not establish that native elements were destroyed.
        if let Some(next) = next.as_ref()
            && let Ok(mut known) = self.ui_identity_session.lock()
        {
            if known.as_ref().is_some_and(|previous| previous != next) {
                identity_changed = true;
                self.ui_identity_generation.fetch_add(1, Ordering::SeqCst);
                if let Ok(mut identities) = self.ui_identities.lock() {
                    identities.clear();
                }
            }
            *known = Some(next.clone());
        }
        let changed_from_live = if let Ok(mut active) = self.active_session_incarnation.lock() {
            let changed =
                identity_changed || (active.is_some() && next.is_some() && *active != next);
            *active = next;
            changed
        } else {
            return;
        };
        if !changed_from_live {
            return;
        }
        self.human_input_epoch.fetch_add(1, Ordering::SeqCst);
        self.writer_lease
            .preempt(InputPreemptionSource::SessionChanged);
        if let Ok(mut objects) = self.objects.lock() {
            objects.retain(|_, object| object.is_file_observation());
        }
        #[cfg(target_os = "macos")]
        if let Ok(mut obs) = self.raw_input_observations.lock() {
            obs.clear();
        }
    }

    /// Advance the worker incarnation while preserving the shared broker handle
    /// used by portable daemon-side reads. Every prior ObjectRef becomes invalid
    /// before a replacement in-process worker starts.
    pub(crate) fn reset_worker_incarnation(&self) {
        self.browser_extension.reset_worker_incarnation();
        #[cfg(target_os = "linux")]
        let _desktop_publication = self.fence_wayland_worker_reset();
        self.set_input_ownership_ready(false);
        if let Ok(mut active) = self.active_session_incarnation.lock() {
            *active = None;
        }
        self.worker_generation.fetch_add(1, Ordering::SeqCst);
        self.snapshot_counter.store(0, Ordering::SeqCst);
        self.human_input_epoch.fetch_add(1, Ordering::SeqCst);
        self.writer_lease
            .preempt(InputPreemptionSource::SessionChanged);
        if let Ok(mut identities) = self.ui_identities.lock() {
            identities.clear();
        }
        if let Ok(mut objects) = self.objects.lock() {
            objects.clear();
        }
        #[cfg(target_os = "macos")]
        if let Ok(mut obs) = self.raw_input_observations.lock() {
            obs.clear();
        }
    }

    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    #[must_use]
    pub(crate) fn human_input_epoch(&self) -> u64 {
        self.human_input_epoch.load(Ordering::SeqCst)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn record_raw_input_observation(
        &self,
        start_epoch: u64,
        output: &mut desk_agent_protocol::ScreenCaptureOutput,
    ) {
        if self.human_input_epoch() != start_epoch {
            return;
        }
        let Ok(active_guard) = self.active_session_incarnation.lock() else {
            return;
        };
        let Some(incarnation) = active_guard.clone() else {
            return;
        };
        drop(active_guard);
        let Ok(mut store) = self.raw_input_observations.lock() else {
            return;
        };
        let now = jiff::Timestamp::now();
        store.retain(|_, entry| entry.expires_at > now);
        while store.len() >= MAX_RAW_INPUT_OBSERVATIONS {
            let Some(oldest_key) = store
                .iter()
                .min_by_key(|(_, entry)| entry.expires_at)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            store.remove(&oldest_key);
        }
        let observation_id = format!("obs-{}", uuid::Uuid::new_v4());
        let received_at_unix_ms = u64::try_from(now.as_millisecond()).unwrap_or(0);
        let expires_at = now + jiff::SignedDuration::from_secs(RAW_INPUT_OBSERVATION_TTL_SECS);
        store.insert(
            observation_id.clone(),
            RecordedRawInputObservation {
                display_ref: output.display.clone(),
                width: output.width,
                height: output.height,
                dpi_x: output.dpi_x,
                dpi_y: output.dpi_y,
                interactive_session_incarnation: incarnation,
                input_epoch: start_epoch,
                expires_at,
            },
        );
        output.frame_observation = Some(desk_agent_protocol::ScreenFrameObservation {
            observation_id,
            stream_generation: 0,
            received_at_unix_ms,
            receipt_age_ms: 0,
            source_timestamp_ns: None,
            freshness: desk_agent_protocol::ScreenFrameFreshness::Fresh,
            output_reference: None,
        });
    }

    #[cfg(any(windows, target_os = "macos"))]
    pub(crate) fn verify_raw_input_observation(
        &self,
        observation_id: &str,
        screen: &desk_agent_protocol::computer_use::RawInputScreenContext,
    ) -> Result<(), AgentError> {
        let current_epoch = self.human_input_epoch();
        let active_incarnation = self
            .active_session_incarnation
            .lock()
            .map_err(|_| {
                error(
                    AgentErrorKind::Internal,
                    "Computer Use active session state is unavailable",
                    true,
                )
            })?
            .clone();
        let mut store = self.raw_input_observations.lock().map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "Computer Use screen observation store is unavailable",
                true,
            )
        })?;
        let now = jiff::Timestamp::now();
        store.retain(|_, entry| entry.expires_at > now);
        let recorded = store.get(observation_id).ok_or_else(|| {
            error(
                AgentErrorKind::SessionUnavailable,
                "macOS raw input screen observation_id is missing or expired; capture a fresh screenshot",
                true,
            )
        })?;
        if recorded.input_epoch != current_epoch {
            return Err(error(
                AgentErrorKind::SessionUnavailable,
                "human input or session reset invalidated the macOS screen observation; capture a fresh screenshot",
                true,
            ));
        }
        if active_incarnation.as_deref() != Some(recorded.interactive_session_incarnation.as_str())
        {
            return Err(error(
                AgentErrorKind::SessionUnavailable,
                "interactive session incarnation changed after the screen observation",
                true,
            ));
        }
        if recorded.display_ref != screen.display
            || recorded.width != screen.width
            || recorded.height != screen.height
            || recorded.dpi_x != screen.dpi_x
            || recorded.dpi_y != screen.dpi_y
        {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "raw input screen geometry or display does not match the recorded observation_id",
                false,
            ));
        }
        Ok(())
    }

    fn register_ui_identity(&self, resolved: ResolvedObject) -> Result<String, AgentError> {
        use sha2::{Digest, Sha256};
        let ResolvedObject::UiElement {
            fingerprint,
            scoped_window_id,
            ..
        } = &resolved
        else {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "native UI identity required",
                false,
            ));
        };
        let identity_seed = if let Some(wid) = scoped_window_id {
            format!(
                "{}:{}:{fingerprint}:win:{wid}",
                self.current_incarnation_nonce(),
                self.ui_identity_generation.load(Ordering::SeqCst)
            )
        } else {
            format!(
                "{}:{}:{fingerprint}",
                self.current_incarnation_nonce(),
                self.ui_identity_generation.load(Ordering::SeqCst)
            )
        };
        let id = format!("ui-{:x}", Sha256::digest(identity_seed.as_bytes()));
        let mut identities = self.ui_identities.lock().map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "UI identity store unavailable",
                false,
            )
        })?;
        if !identities.contains_key(&id) && identities.len() >= MAX_OBJECT_REFS {
            drop(identities);
            #[cfg(target_os = "macos")]
            let retained = super::macos_accessibility_observer::retained_element_ids()?;
            #[cfg(windows)]
            let retained = super::windows_uia_observer::retained_element_ids()?;
            #[cfg(any(target_os = "macos", windows))]
            {
                identities = self.ui_identities.lock().map_err(|_| {
                    error(
                        AgentErrorKind::Internal,
                        "UI identity store unavailable",
                        false,
                    )
                })?;
                identities.retain(|_, target| matches!(target, ResolvedObject::UiElement { fingerprint, .. } if retained.contains(fingerprint)));
            }
            #[cfg(not(any(target_os = "macos", windows)))]
            {
                // Platforms without a native retained-ID table must not sweep
                // live identities against an empty set.
                identities = self.ui_identities.lock().map_err(|_| {
                    error(
                        AgentErrorKind::Internal,
                        "UI identity store unavailable",
                        false,
                    )
                })?;
            }
        }
        if !identities.contains_key(&id) && identities.len() >= MAX_OBJECT_REFS {
            return Err(error(
                AgentErrorKind::OutputLimitExceeded,
                "UI identity capacity reached; live IDs were preserved",
                false,
            ));
        }
        identities.insert(id.clone(), resolved);
        Ok(id)
    }

    pub(super) fn prune_disappeared_scoped_windows(
        &self,
        live_scoped_windows: &std::collections::HashSet<(u32, u32)>,
    ) {
        let keep = |resolved: &ResolvedObject| match resolved {
            ResolvedObject::Application {
                process_id,
                scoped_window_id: Some(wid),
                ..
            }
            | ResolvedObject::Window {
                process_id,
                scoped_window_id: Some(wid),
                ..
            }
            | ResolvedObject::UiElement {
                process_id,
                scoped_window_id: Some(wid),
                ..
            } => live_scoped_windows.contains(&(*process_id, *wid)),
            _ => true,
        };
        if let Ok(mut objects) = self.objects.lock() {
            objects.retain(|_, object| keep(&object.resolved));
        }
        if let Ok(mut identities) = self.ui_identities.lock() {
            identities.retain(|_, resolved| keep(resolved));
        }
    }

    fn resolve_ui_identity(&self, id: &str) -> Result<ResolvedObject, AgentError> {
        self.ui_identities.lock().map_err(|_| error(AgentErrorKind::Internal, "UI identity store unavailable", false))?
            .get(id).cloned().ok_or_else(|| error(AgentErrorKind::InvalidInput,
                "element_id is unknown to this worker or was invalidated; search for the element again. No full UI listing was performed.", false))
    }

    pub(crate) fn preflight_launch(
        &self,
        binding: &desk_agent_protocol::application_launch::LaunchApprovalBinding,
        ceiling: &ComputerUseSettings,
    ) -> Result<(), AgentError> {
        if !ceiling.enabled
            || (!ceiling.allowed_application_paths.is_empty()
                && (!ceiling.application_allowed(&binding.request().target.value)
                    || !ceiling.application_allowed(&binding.identity().canonical_target)))
        {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "Application launch is disabled by local policy",
                false,
            ));
        }
        let target = binding.target().ok_or_else(|| {
            error(
                AgentErrorKind::InvalidInput,
                "Missing native launch reference",
                false,
            )
        })?;
        self.validate_launch_target(target, binding.identity(), &binding.subject().session_id)
    }

    pub(crate) fn register_launch_target(
        &self,
        identity: desk_agent_protocol::application_launch::ResolvedApplicationIdentity,
    ) -> Result<desk_agent_protocol::application_launch::LaunchPreflightReceipt, AgentError> {
        let incarnation = format!("native:{}", self.current_incarnation_nonce());
        let target = self.issue_ref(
            &self.next_snapshot_id(),
            &incarnation,
            ObjectKind::ApplicationLaunchTarget,
            ResolvedObject::LaunchTarget {
                identity: identity.clone(),
            },
        )?;
        Ok(
            desk_agent_protocol::application_launch::LaunchPreflightReceipt {
                identity,
                target,
                interactive_session_incarnation: incarnation,
            },
        )
    }

    pub(crate) fn validate_launch_target(
        &self,
        reference: &ObjectRef,
        identity: &desk_agent_protocol::application_launch::ResolvedApplicationIdentity,
        incarnation: &str,
    ) -> Result<(), AgentError> {
        self.validate_file_worker_incarnation(incarnation)?;
        if reference.object_kind != ObjectKind::ApplicationLaunchTarget
            || self.resolve_ref(reference)?
                != (ResolvedObject::LaunchTarget {
                    identity: identity.clone(),
                })
        {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "Application launch target changed",
                false,
            ));
        }
        Ok(())
    }

    fn next_snapshot_id(&self) -> String {
        let sequence = self.snapshot_counter.fetch_add(1, Ordering::Relaxed) + 1;
        format!("{}:{sequence}", self.current_incarnation_nonce())
    }

    fn current_incarnation_nonce(&self) -> String {
        format!(
            "{}:{}",
            self.incarnation_nonce,
            self.worker_generation.load(Ordering::SeqCst)
        )
    }

    fn identity_snapshot(&self) -> String {
        format!(
            "{}:identity-{}",
            self.current_incarnation_nonce(),
            self.ui_identity_generation.load(Ordering::SeqCst)
        )
    }

    fn issue_ref(
        &self,
        snapshot_id: &str,
        incarnation: &str,
        object_kind: ObjectKind,
        resolved: ResolvedObject,
    ) -> Result<ObjectRef, AgentError> {
        let lifecycle = object_kind.is_lifecycle_bound();
        let stable_snapshot;
        let snapshot_id = if lifecycle {
            stable_snapshot = self.identity_snapshot();
            stable_snapshot.as_str()
        } else {
            snapshot_id
        };
        let token = if matches!(resolved, ResolvedObject::UiElement { .. }) {
            self.register_ui_identity(resolved.clone())?
        } else if lifecycle {
            use sha2::{Digest, Sha256};
            {
                let identity = match &resolved {
                    ResolvedObject::Application {
                        process_id,
                        scoped_window_id,
                        process_started_at,
                        image_path,
                        ..
                    } => {
                        if let Some(wid) = scoped_window_id {
                            format!(
                                "app:{process_id}:{process_started_at:?}:{image_path}:win:{wid}"
                            )
                        } else {
                            format!("app:{process_id}:{process_started_at:?}:{image_path}")
                        }
                    }
                    _ => format!("{resolved:?}"),
                };
                format!(
                    "object-{:x}",
                    Sha256::digest(format!("{snapshot_id}:{identity}").as_bytes())
                )
            }
        } else {
            uuid::Uuid::new_v4().to_string()
        };
        let mut objects = self.objects.lock().map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "Computer Use object store is unavailable",
                true,
            )
        })?;
        let object_ref = ObjectRef {
            token: token.clone(),
            snapshot_id: snapshot_id.to_string(),
            object_kind,
        };

        let key = reference_storage_key(&token, snapshot_id);
        #[cfg(any(test, target_os = "macos"))]
        if !objects.contains_key(&key) && resolved.is_front_document() {
            while objects
                .values()
                .filter(|object| object.resolved.is_front_document())
                .count()
                >= MAX_FRONT_DOCUMENT_PLACEHOLDERS
            {
                let Some(oldest_key) = objects
                    .iter()
                    .filter(|(_, object)| object.resolved.is_front_document())
                    .min_by_key(|(_, object)| {
                        object
                            .snapshot_id
                            .rsplit_once(':')
                            .and_then(|(_, sequence)| sequence.parse::<u64>().ok())
                            .unwrap_or(u64::MAX)
                    })
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                objects.remove(&oldest_key);
            }
        }
        if !objects.contains_key(&key) && objects.len() >= MAX_OBJECT_REFS {
            // A document observation can include multiple related targets.
            // Retire them together, never a partially issued snapshot.
            if let Some(oldest) = objects
                .values()
                .filter(|object| {
                    !object.object_kind.is_lifecycle_bound()
                        && !object.resolved.is_front_document()
                        && object.snapshot_id != snapshot_id
                })
                .min_by_key(|object| {
                    object
                        .snapshot_id
                        .rsplit_once(':')
                        .and_then(|(_, sequence)| sequence.parse::<u64>().ok())
                })
                .map(|object| object.snapshot_id.clone())
            {
                objects.retain(|_, object| object.snapshot_id != oldest);
            }
        }
        if !objects.contains_key(&key) && objects.len() >= MAX_OBJECT_REFS {
            drop(objects);
            #[cfg(target_os = "macos")]
            let retained = super::macos_accessibility_observer::retained_element_ids()?;
            #[cfg(windows)]
            let retained = super::windows_uia_observer::retained_element_ids()?;
            #[cfg(any(target_os = "macos", windows))]
            {
                objects = self.objects.lock().map_err(|_| {
                    error(
                        AgentErrorKind::Internal,
                        "Computer Use object store is unavailable",
                        false,
                    )
                })?;
                objects.retain(|_, object| match &object.resolved {
                    ResolvedObject::UiElement { fingerprint, .. } => retained.contains(fingerprint),
                    _ => true,
                });
            }
            #[cfg(not(any(target_os = "macos", windows)))]
            {
                // Platforms without a native retained-ID table must not sweep
                // live UI element refs against an empty set.
                objects = self.objects.lock().map_err(|_| {
                    error(
                        AgentErrorKind::Internal,
                        "Computer Use object store is unavailable",
                        false,
                    )
                })?;
            }
        }
        if !objects.contains_key(&key) && objects.len() >= MAX_OBJECT_REFS {
            return Err(error(
                AgentErrorKind::OutputLimitExceeded,
                "Computer Use object reference store reached its bounded capacity",
                true,
            ));
        }
        objects.insert(
            key,
            StoredObject {
                snapshot_id: snapshot_id.to_string(),
                object_kind,
                incarnation: incarnation.to_string(),
                resolved,
            },
        );
        log::debug!(
            "[computer-use-ref] issued snapshot={snapshot_id} kind={object_kind:?} store_size={}",
            objects.len(),
        );
        Ok(object_ref)
    }

    #[cfg(test)]
    pub(crate) fn issue_ref_for_tests(
        &self,
        object_kind: ObjectKind,
        resolved: ResolvedObject,
    ) -> ObjectRef {
        self.issue_ref(
            &self.next_snapshot_id(),
            "test-incarnation",
            object_kind,
            resolved,
        )
        .unwrap()
    }

    /// Mark an interactive session live and return its incarnation, as a
    /// readiness refresh does.
    #[cfg(test)]
    pub(crate) fn activate_session_for_tests(&self) -> String {
        let incarnation = format!("test-session:{}", self.current_incarnation_nonce());
        *self.active_session_incarnation.lock().unwrap() = Some(incarnation.clone());
        incarnation
    }

    pub(crate) fn resolve_ref(&self, object_ref: &ObjectRef) -> Result<ResolvedObject, AgentError> {
        if object_ref.token.starts_with("scope-") {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "Container references can only be used as UI inspection roots",
                false,
            ));
        }
        let resolved = self.resolve_stored(object_ref)?;
        if resolved.is_front_document() {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "read this document before changing it; the reference is bound to a document only by an approved read",
                false,
            ));
        }
        Ok(resolved)
    }

    fn resolve_stored(&self, object_ref: &ObjectRef) -> Result<ResolvedObject, AgentError> {
        let objects = self.objects.lock().map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "Computer Use object store is unavailable",
                true,
            )
        })?;
        let Some(stored) = objects.get(&reference_storage_key(
            &object_ref.token,
            &object_ref.snapshot_id,
        )) else {
            log::debug!(
                "[computer-use-ref] missing snapshot={} kind={:?} store_size={} epoch={}",
                object_ref.snapshot_id,
                object_ref.object_kind,
                objects.len(),
                self.human_input_epoch.load(Ordering::SeqCst),
            );
            return Err(error(
                AgentErrorKind::InvalidInput,
                "Computer Use object is no longer available in this worker. Read the desktop/UI again and use the returned ID. An old exact-input approval does not authorize a replacement ID; request authorization for the new target.",
                false,
            ));
        };
        if stored.snapshot_id != object_ref.snapshot_id
            || stored.object_kind != object_ref.object_kind
            || !object_ref
                .snapshot_id
                .starts_with(&self.current_incarnation_nonce())
            || stored.incarnation.is_empty()
        {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "Computer Use object reference does not belong to this worker incarnation",
                false,
            ));
        }
        Ok(stored.resolved.clone())
    }
}

pub(crate) struct ScreenCapturePermit {
    // Linux refuses window capture before issuing a permit, so the window
    // fields are only read on other platforms.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    window_ref: Option<ObjectRef>,
    broker: Arc<ComputerUseBroker>,
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    window_target: Option<super::collectors::screen_capture::WindowCaptureTarget>,
}

#[cfg(not(target_os = "linux"))]
impl ScreenCapturePermit {
    pub(crate) fn validate_window_after_capture(&self) -> Result<(), AgentError> {
        if let Some(reference) = &self.window_ref {
            let ResolvedObject::Window {
                process_id,
                scoped_window_id,
                image_path,
                fingerprint,
            } = self.broker.resolve_ref(reference)?
            else {
                return Err(error(
                    AgentErrorKind::InvalidInput,
                    "window capture target changed",
                    false,
                ));
            };
            if Some(ui_platform::window_capture_target_post_capture(
                process_id,
                &image_path,
                scoped_window_id,
                &fingerprint,
            )?) != self.window_target
            {
                return Err(error(
                    AgentErrorKind::SessionUnavailable,
                    "window changed during capture; refresh and retry",
                    true,
                ));
            }
        } else {
            #[cfg(target_os = "macos")]
            ensure_screen_capture_safe_checked(false)?;
        }
        Ok(())
    }

    pub(crate) fn window_target(
        &self,
    ) -> Option<super::collectors::screen_capture::WindowCaptureTarget> {
        self.window_target.clone()
    }

    /// Produce an isolated BGRA copy with sensitive window rects blacked out.
    ///
    /// Never mutates the encoder's shared `raw_bgra` slice. When `scan` is
    /// [`privacy_media::SensitiveScanOutcome::EnumerationUnavailable`], fails
    /// closed with `PermissionDenied` if `strict_blackout` is `true`, or
    /// returns a fully blacked-out isolated copy otherwise.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn redact_active_screenshot_bgra_isolated(
        &self,
        raw_bgra: &[u8],
        width: u32,
        height: u32,
        stride: u32,
        scan: &privacy_media::SensitiveScanOutcome,
        strict_blackout: bool,
    ) -> Result<Vec<u8>, AgentError> {
        privacy_media::blackout_sensitive_rects_isolated(
            raw_bgra,
            width,
            height,
            stride,
            scan,
            strict_blackout,
        )
    }

    /// Apply isolated privacy blackout to an encoded active PNG screenshot when
    /// the visible-window sensitivity scan is not `Clean`.
    ///
    /// Clean scans are a zero-copy no-op. Unavailable enumeration fails closed
    /// with `PermissionDenied` when `strict_blackout` is `true`, and blacks out
    /// an isolated replacement frame otherwise.
    pub(crate) fn apply_active_screenshot_blackout(
        &self,
        output: &mut desk_agent_protocol::ScreenCaptureOutput,
        scan: &privacy_media::SensitiveScanOutcome,
        strict_blackout: bool,
    ) -> Result<(), AgentError> {
        if matches!(scan, privacy_media::SensitiveScanOutcome::Clean) {
            return Ok(());
        }
        if matches!(
            scan,
            privacy_media::SensitiveScanOutcome::EnumerationUnavailable
        ) && strict_blackout
        {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "visible windows cannot be reliably enumerated; active screenshot denied",
                false,
            ));
        }
        let rgba = image::load_from_memory(&output.image)
            .map_err(|e| {
                error(
                    AgentErrorKind::Internal,
                    &format!("failed to decode screenshot for privacy blackout: {e}"),
                    false,
                )
            })?
            .to_rgba8();
        let (width, height) = rgba.dimensions();
        let stride = width.saturating_mul(4);
        let mut bgra = rgba.into_raw();
        for px in bgra.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
        let redacted_bgra = self.redact_active_screenshot_bgra_isolated(
            &bgra,
            width,
            height,
            stride,
            scan,
            strict_blackout,
        )?;
        let mut redacted_rgba = redacted_bgra;
        for px in redacted_rgba.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
        let img = image::RgbaImage::from_raw(width, height, redacted_rgba).ok_or_else(|| {
            error(
                AgentErrorKind::Internal,
                "failed to rebuild redacted screenshot buffer",
                false,
            )
        })?;
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .map_err(|e| {
                error(
                    AgentErrorKind::Internal,
                    &format!("failed to encode redacted screenshot PNG: {e}"),
                    false,
                )
            })?;
        output.image = png;
        output.width = width;
        output.height = height;
        Ok(())
    }
}

/// Evaluate visible-window sensitivity for an active full-display screenshot.
///
/// Platforms without reliable visible-window enumeration return
/// `EnumerationUnavailable` so callers can fail closed when strict blackout is
/// requested. Window-scoped captures already isolate their target window.
#[cfg(not(target_os = "linux"))]
pub(crate) fn active_screenshot_sensitivity_scan(
    is_window_capture: bool,
) -> privacy_media::SensitiveScanOutcome {
    if is_window_capture {
        return privacy_media::SensitiveScanOutcome::Clean;
    }
    #[cfg(target_os = "macos")]
    {
        match super::macos_accessibility_observer::has_visible_blocked_credential_window() {
            Ok(false) => privacy_media::SensitiveScanOutcome::Clean,
            Ok(true) | Err(_) => privacy_media::SensitiveScanOutcome::EnumerationUnavailable,
        }
    }
    #[cfg(windows)]
    {
        privacy_media::SensitiveScanOutcome::Clean
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        privacy_media::SensitiveScanOutcome::EnumerationUnavailable
    }
}

impl Drop for ScreenCapturePermit {
    fn drop(&mut self) {
        if let Ok(mut gate) = self.broker.screen_capture_gate.lock() {
            gate.in_flight = false;
        }
    }
}

fn validate_screen_selection(
    params: &ScreenCaptureParams,
    selected_display: &str,
) -> Result<(), AgentError> {
    if params.window.is_some() {
        return if params.display.is_some() {
            Err(error(
                AgentErrorKind::InvalidInput,
                "choose either a window or a display capture target, not both",
                false,
            ))
        } else {
            Ok(())
        };
    }
    let selected_display = selected_display.trim();
    if selected_display.is_empty() {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "screen capture requires a resolved display target",
            false,
        ));
    }
    if let Some(requested) = params.display.as_deref() {
        let requested = requested.trim();
        if requested.is_empty()
            || requested != super::collectors::screen_capture::display::reference(selected_display)
        {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "the requested display does not match the resolved capture target",
                false,
            ));
        }
    }
    Ok(())
}

fn admit_screen_capture(
    gate: &mut ScreenCaptureGateState,
    now: StdInstant,
) -> Result<(), AgentError> {
    if gate.in_flight {
        return Err(error(
            AgentErrorKind::HostAtCapacity,
            "another bounded screen capture is already in progress",
            true,
        ));
    }
    if gate
        .last_started
        .is_some_and(|started| now.duration_since(started) < SCREEN_CAPTURE_MIN_INTERVAL)
    {
        return Err(error(
            AgentErrorKind::HostAtCapacity,
            "screen capture frequency exceeds the device-local bounded rate",
            true,
        ));
    }
    gate.in_flight = true;
    gate.last_started = Some(now);
    Ok(())
}

// Window capture contains only the selected window, so unrelated foreground
// surfaces must not gate it. The window branch checks the selected application.
#[cfg(any(not(target_os = "linux"), test))]
fn check_capture_foreground(
    params: &ScreenCaptureParams,
    check: impl FnOnce() -> Result<(), AgentError>,
) -> Result<(), AgentError> {
    if params.window.is_none() {
        check()
    } else {
        Ok(())
    }
}

#[cfg(all(any(windows, target_os = "macos"), test))]
fn ensure_screen_capture_safe() -> Result<(), AgentError> {
    ensure_screen_capture_safe_checked(true)
}

#[cfg(not(target_os = "linux"))]
fn ensure_screen_capture_safe_checked(retry_invalid_element: bool) -> Result<(), AgentError> {
    #[cfg(target_os = "macos")]
    if super::macos_accessibility_observer::has_visible_blocked_credential_window()? {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "a blocked credential or lock window is visible on the macOS screen",
            false,
        ));
    }
    let observed = observe_interactive_desktop()?;
    let Some(application) = observed.foreground_application else {
        return Err(error(
            AgentErrorKind::SessionUnavailable,
            "screen capture requires a visible foreground application",
            true,
        ));
    };
    if screen_capture_application_blocked(&application.image_path) {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "the foreground application is blocked from screen capture",
            false,
        ));
    }
    #[cfg(windows)]
    {
        let _ = retry_invalid_element;
        // Incomplete UIA scans remain blocked, but must not be reported as confirmed
        // sensitive content. Only a complete negative scan permits capture.
        if super::windows_uia_observer::foreground_contains_protected_control(
            application.process_id,
            &application.image_path,
        )? {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "the foreground application contains a protected UI control",
                false,
            ));
        }
    }
    #[cfg(target_os = "macos")]
    if super::macos_accessibility_observer::foreground_contains_protected_control_with_retry(
        application.process_id,
        &application.image_path,
        retry_invalid_element,
    )? {
        return Err(error(
            AgentErrorKind::PermissionDenied,
            "the foreground application contains a protected UI control",
            false,
        ));
    }
    Ok(())
}

pub(super) fn screen_capture_application_blocked(image_path: &str) -> bool {
    let Some(name) = image_path
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
    else {
        return true;
    };
    [
        "consent.exe",
        "credentialuibroker.exe",
        "lockapp.exe",
        "logonui.exe",
        "1password.exe",
        "1password",
        "bitwarden.exe",
        "bitwarden",
        "keepass.exe",
        "keepassxc.exe",
        "keepassxc",
        "loginwindow",
        "securityagent",
        "screensaverengine",
        "coreautha",
    ]
    .iter()
    .any(|blocked| name.eq_ignore_ascii_case(blocked))
}

#[cfg(target_os = "macos")]
fn iwork_resolved_object(
    observed: &super::macos_iwork_adapter::IworkObservation,
) -> ResolvedObject {
    match observed {
        super::macos_iwork_adapter::IworkObservation::Numbers { locator, .. } => {
            iwork_numbers_resolved(locator)
        }
        super::macos_iwork_adapter::IworkObservation::Pages { locator, .. } => {
            iwork_pages_resolved(locator)
        }
        super::macos_iwork_adapter::IworkObservation::Keynote { locator, .. } => {
            iwork_keynote_resolved(locator)
        }
    }
}

#[cfg(target_os = "macos")]
fn front_document_application(
    application: super::macos_iwork_adapter::IworkApplication,
) -> FrontDocumentApplication {
    match application {
        super::macos_iwork_adapter::IworkApplication::Numbers => FrontDocumentApplication::Numbers,
        super::macos_iwork_adapter::IworkApplication::Pages => FrontDocumentApplication::Pages,
        super::macos_iwork_adapter::IworkApplication::Keynote => FrontDocumentApplication::Keynote,
    }
}

fn application_readiness_reason(
    ceiling: &ComputerUseSettings,
    foreground_path: Option<&str>,
) -> Option<ComputerUseReadinessReason> {
    match foreground_path {
        None => Some(ComputerUseReadinessReason::AdapterUnavailable),
        Some(path) if !ceiling.application_allowed(path) => {
            Some(ComputerUseReadinessReason::DisabledByLocalCeiling)
        }
        Some(_) => None,
    }
}

#[cfg(target_os = "macos")]
fn iwork_numbers_resolved(
    locator: &super::macos_iwork_adapter::NumbersCellLocator,
) -> ResolvedObject {
    ResolvedObject::IworkNumbersCell {
        document_identity_sha256: locator.document_identity_sha256.clone(),
        sheet_name: locator.sheet_name.clone(),
        table_name: locator.table_name.clone(),
        cell_address: locator.cell_address.clone(),
        before_sha256: locator.before_sha256.clone(),
    }
}

#[cfg(target_os = "macos")]
fn iwork_pages_resolved(
    locator: &super::macos_iwork_adapter::PagesDocumentLocator,
) -> ResolvedObject {
    ResolvedObject::IworkPagesDocument {
        document_identity_sha256: locator.document_identity_sha256.clone(),
        before_sha256: locator.before_sha256.clone(),
    }
}

#[cfg(target_os = "macos")]
fn iwork_keynote_resolved(
    locator: &super::macos_iwork_adapter::KeynoteSlideLocator,
) -> ResolvedObject {
    ResolvedObject::IworkKeynoteSlide {
        document_identity_sha256: locator.document_identity_sha256.clone(),
        slide_number: locator.slide_number,
        title_before_sha256: locator.title_before_sha256.clone(),
        notes_before_sha256: locator.notes_before_sha256.clone(),
    }
}

fn ensure_observation_enabled(ceiling: &ComputerUseSettings) -> Result<(), AgentError> {
    if ceiling.observation_enabled() {
        Ok(())
    } else {
        Err(error(
            AgentErrorKind::PermissionDenied,
            "Computer Use observation is disabled in device-local settings",
            false,
        ))
    }
}

fn application_catalog_host_available() -> bool {
    #[cfg(windows)]
    {
        super::application_launch::windows_process::catalog_session_identity().is_ok()
    }
    #[cfg(unix)]
    {
        super::application_launch::unix_catalog_host::current().is_ok()
    }
}

pub(super) struct ObservedDesktop {
    // logind IDs are opaque strings. Numeric platform IDs are converted only
    // after their native lookup; they are never parsed back by shared code.
    pub(super) session_id: String,
    pub(super) foreground_application: Option<ObservedApplication>,
}

#[derive(Default)]
struct BatchPreflightCache {
    app_starts: HashMap<(u32, Option<u32>, String), Option<u64>>,
    #[cfg(target_os = "macos")]
    cg_windows: Option<Vec<super::macos_accessibility_observer::OnscreenWindowInfo>>,
}

fn ui_result_limit(params: &UiInspectParams) -> usize {
    (params.max_bytes as usize).min(desk_diagnose_core::conversation_attachment::MAX_UI_JSON_BYTES)
}

fn encoded_ui_len(value: &impl serde::Serialize) -> Result<usize, AgentError> {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "failed to encode UI inspection output",
                true,
            )
        })
}

fn inspect_output_serialized_len(output: &UiInspectOutput) -> Result<usize, AgentError> {
    encoded_ui_len(&OperationOutput::ReadContext(
        ReadContextOutput::DesktopUiInspect(output.clone()),
    ))
}

/// `nodes` is always serialized, while `owner_selectable_windows` is omitted
/// when empty. Charge the field wrapper when inserting the first window
/// selector, and append a selector together with its node or neither of them.
fn push_observed_node(
    output: &mut UiInspectOutput,
    remaining: &mut usize,
    node: UiNodeProjection,
    window: Option<UiWindowProjection>,
) -> Result<bool, AgentError> {
    let mut added = encoded_ui_len(&node)? + usize::from(!output.nodes.is_empty());
    if let Some(window) = &window {
        added += encoded_ui_len(window)?
            + if output.owner_selectable_windows.is_empty() {
                r#","owner_selectable_windows":[]"#.len()
            } else {
                1
            };
    }
    if added > *remaining {
        return Ok(false);
    }
    *remaining -= added;
    output.nodes.push(node);
    if let Some(window) = window {
        output.owner_selectable_windows.push(window);
    }
    Ok(true)
}

pub(super) struct ObservedApplication {
    pub(super) window_handle: isize,
    pub(super) scoped_window_id: Option<u32>,
    pub(super) window_title: Option<String>,
    pub(super) process_id: u32,
    pub(super) image_path: String,
    pub(super) process_started_at: Option<u64>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub(super) struct CollectedUiNode {
    #[serde(skip)]
    pub(super) ancestors: Vec<super::ui_ancestors::Ancestor>,
    pub location: desk_agent_protocol::computer_use::UiNodeLocation,
    #[serde(skip)]
    pub window_fingerprint: Option<String>,
    #[serde(skip)]
    pub(super) is_collection: bool,
    #[serde(skip)]
    pub(super) collapsed_children: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) ancestor_path: Vec<String>,
    pub native_id: Option<String>,
    pub(super) parent_index: Option<u32>,
    pub(super) role: String,
    pub(super) name: Option<String>,
    pub(super) value: Option<String>,
    pub(super) is_protected: bool,
    pub(super) enabled: desk_agent_protocol::computer_use::UiEnabledState,
    pub(super) toggle_state: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) range: Option<desk_agent_protocol::computer_use::UiRangeValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) expansion: Option<desk_agent_protocol::computer_use::UiExpansionState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) focused: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) selected: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) text_selection: Option<desk_agent_protocol::computer_use::UiTextSelection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) editable: Option<bool>,
    pub(super) supported_actions: Vec<desk_agent_protocol::computer_use::UiSemanticActionKind>,
    pub(super) fingerprint: String,
}

pub(super) struct CollectedUiTree {
    pub(super) focus_node: Option<Box<CollectedUiNode>>,
    pub(super) application_state: Option<desk_agent_protocol::computer_use::ApplicationState>,
    pub(super) visited: u32,
    pub(super) read_bytes: u32,
    pub(super) nodes: Vec<CollectedUiNode>,
    pub(super) truncated: bool,
}

#[cfg(windows)]
fn observe_interactive_desktop() -> Result<ObservedDesktop, AgentError> {
    use std::mem::size_of;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_READOBJECTS, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
    };
    use windows::Win32::System::Threading::GetCurrentProcessId;

    let mut session_id = 0_u32;
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session_id) }.map_err(|_| {
        error(
            AgentErrorKind::SessionUnavailable,
            "cannot resolve the current Windows session",
            true,
        )
    })?;
    if session_id == 0 {
        return Err(error(
            AgentErrorKind::SessionUnavailable,
            "session 0 is not an interactive Computer Use target",
            false,
        ));
    }
    let desktop = unsafe { OpenInputDesktop(Default::default(), false, DESKTOP_READOBJECTS) }
        .map_err(|_| {
            error(
                AgentErrorKind::SessionUnavailable,
                "the Windows input desktop is unavailable",
                true,
            )
        })?;
    let mut buffer = vec![0_u16; 256];
    let mut needed = 0_u32;
    let desktop_name_result = unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(buffer.as_mut_ptr().cast()),
            (buffer.len() * size_of::<u16>()) as u32,
            Some(&mut needed),
        )
    };
    let close_result = unsafe { CloseDesktop(desktop) };
    desktop_name_result.map_err(|_| {
        error(
            AgentErrorKind::SessionUnavailable,
            "cannot identify the Windows input desktop",
            true,
        )
    })?;
    close_result.map_err(|_| {
        error(
            AgentErrorKind::Internal,
            "cannot close the Windows input desktop handle",
            true,
        )
    })?;
    let length = buffer
        .iter()
        .position(|value| *value == 0)
        .unwrap_or(buffer.len());
    let desktop_name = String::from_utf16_lossy(&buffer[..length]);
    if !desktop_name.eq_ignore_ascii_case("Default") {
        return Err(error(
            AgentErrorKind::SessionUnavailable,
            "secure or non-default Windows input desktop is not available to Computer Use",
            false,
        ));
    }

    let foreground_application = super::windows_uia_observer::resolve_foreground_application()
        .ok()
        .map(|application| ObservedApplication {
            window_handle: application.window_handle,
            scoped_window_id: None,
            window_title: None,
            process_id: application.process_id,
            image_path: application.image_path,
            process_started_at: Some(application.process_started_at),
        });
    Ok(ObservedDesktop {
        session_id: session_id.to_string(),
        foreground_application,
    })
}

#[cfg(target_os = "macos")]
fn observe_interactive_desktop() -> Result<ObservedDesktop, AgentError> {
    super::macos_accessibility_observer::observe_interactive_desktop()
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn observe_interactive_desktop() -> Result<ObservedDesktop, AgentError> {
    Err(error(
        AgentErrorKind::UnsupportedPlatform,
        "Computer Use desktop observation is currently available only on Windows",
        false,
    ))
}

fn error(kind: AgentErrorKind, message: &str, retryable: bool) -> AgentError {
    AgentError {
        kind,
        message: message.to_string(),
        retryable,
        safe_for_model: true,
        error_code: None,
    }
}

#[cfg(windows)]
fn path_eq(left: &str, right: &str) -> bool {
    left.replace('/', "\\")
        .eq_ignore_ascii_case(&right.replace('/', "\\"))
}

#[cfg(not(windows))]
fn path_eq(left: &str, right: &str) -> bool {
    left == right
}

pub(super) type UiMatcher =
    Option<std::sync::Arc<desk_diagnose_core::search_matcher::SearchMatcher>>;

pub(super) fn ui_matcher(params: &UiInspectParams) -> Result<UiMatcher, AgentError> {
    let Some(q) = &params.query else {
        return Ok(None);
    };
    desk_agent_protocol::validate_device_query(q.query.as_deref(), q.regex, q.case_sensitive)
        .map_err(|msg| error(AgentErrorKind::InvalidInput, msg, false))?;
    let allow_broad = params.wait.is_none()
        && (params.allow_unfiltered || q.element_id.is_some() || !q.roles.is_empty());
    Ok(desk_diagnose_core::search_matcher::SearchMatcher::device(
        q.query.as_deref(),
        q.regex,
        q.case_sensitive,
        allow_broad,
    )?
    .map(std::sync::Arc::new))
}

// A subtree root establishes the boundary. Only the requested identity
// ends an exact read, even when the target fails a separate role filter.
pub(super) fn ui_target_matches(
    in_scope: bool,
    query: Option<&desk_agent_protocol::computer_use::UiInspectQuery>,
    same_element: impl FnOnce(&str) -> bool,
) -> bool {
    in_scope
        && query
            .and_then(|q| q.element_id.as_deref())
            .is_none_or(same_element)
}

pub(super) fn ui_role_matches(node_role: &str, filter: &str) -> bool {
    let needle = filter.trim();
    if needle.is_empty() {
        return false;
    }
    node_role.eq_ignore_ascii_case(needle)
        || node_role.split('/').any(|segment| {
            segment.eq_ignore_ascii_case(needle)
                || segment
                    .strip_prefix("AX")
                    .is_some_and(|stripped| stripped.eq_ignore_ascii_case(needle))
        })
}

pub(super) fn ui_query_matches_fields(
    matcher: &UiMatcher,
    query: Option<&desk_agent_protocol::computer_use::UiInspectQuery>,
    role: &str,
    name: Option<&str>,
    native_id: Option<&str>,
    fingerprint: Option<&str>,
) -> bool {
    query.is_none_or(|q| {
        matcher
            .as_ref()
            .is_none_or(|m| m.ui_fields(name, native_id, role))
            && (q.roles.is_empty() || q.roles.iter().any(|filter| ui_role_matches(role, filter)))
            && q.element_id
                .as_ref()
                .is_none_or(|id| fingerprint == Some(id.as_str()))
    })
}

#[cfg(any(windows, test))]
pub(super) fn ui_query_matches(
    matcher: &UiMatcher,
    query: Option<&desk_agent_protocol::computer_use::UiInspectQuery>,
    node: &CollectedUiNode,
) -> bool {
    ui_query_matches_fields(
        matcher,
        query,
        &node.role,
        node.name.as_deref(),
        node.native_id.as_deref(),
        Some(node.fingerprint.as_str()),
    )
}

/// Collapse collection descendants while preserving stable native targets and
/// valid parent indices. Expanding the collection root reads its own subtree.
fn fold_ui_collections(tree: &mut CollectedUiTree) -> std::collections::HashMap<String, u32> {
    let mut collapsed = std::collections::HashMap::new();
    let mut parents = Vec::<Option<u32>>::new();
    let mut folded_under = Vec::<Option<String>>::new();
    let mut output = Vec::new();
    for (i, mut node) in std::mem::take(&mut tree.nodes).into_iter().enumerate() {
        let ancestor = node
            .parent_index
            .and_then(|p| folded_under.get(p as usize).cloned().flatten());
        if let Some(key) = ancestor {
            *collapsed.entry(key.clone()).or_insert(0) += 1 + node.collapsed_children;
            parents.push(None);
            folded_under.push(Some(key));
            continue;
        }
        let fold = i != 0 && node.is_collection;
        node.parent_index = node
            .parent_index
            .and_then(|p| parents.get(p as usize).copied().flatten());
        parents.push(Some(output.len() as u32));
        folded_under.push(fold.then(|| node.fingerprint.clone()));
        output.push(node);
    }
    tree.nodes = output;
    collapsed
}

fn reference_storage_key(token: &str, snapshot_id: &str) -> String {
    // Length-prefix the opaque token to avoid delimiter ambiguity.
    format!("{}:{token}{snapshot_id}", token.len())
}

/// Revisions of a replacement worker process continue above its
/// predecessor's. A ServiceDaemon keeps one signaling connection while its
/// session worker restarts, and the host rejects a revision that does not
/// advance on that connection, so a per-process counter starting at zero would
/// leave the device without readiness until it reconnects. Starting from the
/// wall clock in milliseconds keeps the fence monotonic: a process advances it
/// only on material changes, far fewer than the milliseconds between starts.
fn first_readiness_revision_base() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
mod document_binding_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn portable_worker_recycle_does_not_rearm_portal_startup_restore() {
        let broker = Arc::new(ComputerUseBroker::new());
        let claims: Vec<_> = (0..8)
            .map(|_| {
                let broker = broker.clone();
                std::thread::spawn(move || broker.claim_portal_startup_restore())
            })
            .collect();
        let restored = claims
            .into_iter()
            .map(|claim| claim.join().unwrap())
            .filter(|claimed| *claimed)
            .count();
        assert_eq!(restored, 1);
        for _ in 0..3 {
            broker.reset_worker_incarnation();
            assert!(!broker.claim_portal_startup_restore());
        }
        assert!(ComputerUseBroker::new().claim_portal_startup_restore());
    }

    #[test]
    fn desktop_references_preserve_distinct_opaque_session_ids() {
        let broker = ComputerUseBroker::new();
        let snapshot = broker.next_snapshot_id();
        let mut references = Vec::new();
        for id in ["c7", "7", "007", "graphical-session"] {
            let reference = broker
                .issue_ref(
                    &snapshot,
                    "test-incarnation",
                    ObjectKind::DesktopSession,
                    ResolvedObject::DesktopSession {
                        session_id: id.into(),
                    },
                )
                .unwrap();
            assert!(matches!(broker.resolve_ref(&reference).unwrap(),
                ResolvedObject::DesktopSession { session_id } if session_id == id));
            assert!(
                references
                    .iter()
                    .all(|previous: &ObjectRef| previous.token != reference.token)
            );
            references.push(reference);
        }
    }

    #[test]
    fn exact_target_stops_at_the_identity_even_if_filtered() {
        let query =
            serde_json::from_value(serde_json::json!({"element_id":"child","roles":["button"]}))
                .unwrap();
        let visits = [
            (false, "child", "button"),
            (true, "root", "button"),
            (true, "child", "text"),
            (true, "other", "button"),
        ];
        let found = visits
            .into_iter()
            .find(|(inside, id, _)| {
                ui_target_matches(*inside, Some(&query), |target| target == *id)
            })
            .unwrap();
        assert_eq!(found.1, "child");
        assert!(!ui_role_matches(found.2, &query.roles[0]));
        assert!(ui_target_matches(true, None, |_| unreachable!()));
        assert!(!ui_target_matches(false, None, |_| unreachable!()));
    }

    #[test]
    fn overview_folds_grid_and_remaps_following_controls() {
        let node = |role: &str, parent, id: &str| CollectedUiNode {
            ancestors: Vec::new(),
            location: Default::default(),
            window_fingerprint: None,
            is_collection: role == "AXGrid",
            collapsed_children: 0,
            native_id: None,
            parent_index: parent,
            role: role.into(),
            name: None,
            value: None,
            is_protected: false,
            toggle_state: None,
            range: None,
            expansion: None,
            focused: None,
            selected: None,
            text_selection: None,
            editable: None,
            enabled: desk_agent_protocol::computer_use::UiEnabledState::Enabled,
            supported_actions: vec![],
            ancestor_path: vec![],
            fingerprint: id.into(),
        };
        let mut tree = CollectedUiTree {
            application_state: None,
            focus_node: None,
            visited: 0,
            read_bytes: 0,
            nodes: vec![
                node("AXWindow", None, "window"),
                node("AXGrid", Some(0), "grid"),
                node("AXList", Some(1), "day"),
                node("AXStaticText", Some(2), "event"),
                node("AXButton", Some(0), "add"),
            ],
            truncated: false,
        };
        let folded = fold_ui_collections(&mut tree);
        assert_eq!(tree.nodes.len(), 3);
        assert_eq!(folded.get("grid"), Some(&2));
        assert_eq!(tree.nodes[2].fingerprint, "add");
        assert_eq!(tree.nodes[2].parent_index, Some(0));
        assert!(!tree.truncated);
        let q = desk_agent_protocol::computer_use::UiInspectQuery {
            element_id: None,
            query: Some("missing|button".into()),
            ..Default::default()
        };
        assert!(ui_query_matches(
            &q.query.as_deref().map(|s| std::sync::Arc::new(
                desk_diagnose_core::search_matcher::SearchMatcher::build(
                    s,
                    q.regex,
                    q.case_sensitive
                )
                .unwrap()
            )),
            Some(&q),
            &tree.nodes[2]
        ));
        let q = desk_agent_protocol::computer_use::UiInspectQuery {
            query: Some("absent".into()),
            ..q
        };
        assert!(!ui_query_matches(
            &q.query.as_deref().map(|s| std::sync::Arc::new(
                desk_diagnose_core::search_matcher::SearchMatcher::build(
                    s,
                    q.regex,
                    q.case_sensitive
                )
                .unwrap()
            )),
            Some(&q),
            &tree.nodes[2]
        ));
    }

    #[test]
    fn application_scope_rejects_controls_from_another_process_before_native_call() {
        let broker = ComputerUseBroker::new();
        let incarnation = format!("1:{}", broker.current_incarnation_nonce());
        let app = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                &incarnation,
                ObjectKind::Application,
                ResolvedObject::Application {
                    window_handle: 0,
                    scoped_window_id: None,
                    process_id: 10,
                    image_path: "Calendar".into(),
                    process_started_at: Some(1),
                },
            )
            .unwrap();
        let target = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                &incarnation,
                ObjectKind::UiElement,
                ResolvedObject::UiElement {
                    process_id: 11,
                    scoped_window_id: None,
                    image_path: "Calendar".into(),
                    fingerprint: "target".into(),
                },
            )
            .unwrap();
        let error = broker.require_ui_application(&target, &app).unwrap_err();
        assert!(error.message.contains("does not belong"));
    }

    #[test]
    fn bilingual_control_types_match_unnamed_dates_and_popovers() {
        let terms = "标题|日期|时间|DATE";
        let matched = |query, role| {
            desk_diagnose_core::search_matcher::SearchMatcher::build(query, true, false)
                .unwrap()
                .ui_fields(None, None, role)
        };
        assert!(matched(terms, "AXDateTimeArea"));
        assert!(matched("弹层|dialog", "AXPopover"));
        assert!(matched("input", "编辑"));
        assert!(!matched("日期", "AXTextField"));
        assert!(!matched("text input", "AXTextField"));
        let node = CollectedUiNode {
            ancestors: Vec::new(),
            location: Default::default(),
            window_fingerprint: None,
            is_collection: false,
            collapsed_children: 0,
            native_id: Some("start-datepicker".into()),
            parent_index: None,
            role: "AXDateTimeArea".into(),
            name: None,
            value: None,
            is_protected: false,
            toggle_state: None,
            range: None,
            expansion: None,
            focused: None,
            selected: None,
            text_selection: None,
            editable: None,
            enabled: desk_agent_protocol::computer_use::UiEnabledState::Enabled,
            supported_actions: vec![],
            ancestor_path: vec![],
            fingerprint: "date".into(),
        };
        let mut query = desk_agent_protocol::computer_use::UiInspectQuery {
            query: Some(terms.into()),
            ..Default::default()
        };
        assert!(ui_query_matches(
            &query.query.as_deref().map(|s| std::sync::Arc::new(
                desk_diagnose_core::search_matcher::SearchMatcher::build(
                    s,
                    query.regex,
                    query.case_sensitive
                )
                .unwrap()
            )),
            Some(&query),
            &node
        ));
        query.query = Some("end-datepicker".into());
        assert!(!ui_query_matches(
            &query.query.as_deref().map(|s| std::sync::Arc::new(
                desk_diagnose_core::search_matcher::SearchMatcher::build(
                    s,
                    query.regex,
                    query.case_sensitive
                )
                .unwrap()
            )),
            Some(&query),
            &node
        ));
    }

    #[test]
    fn fuzzy_ui_queries_match_any_name_role_or_native_id_case_insensitively() {
        use desk_agent_protocol::computer_use::UiInspectQuery;
        let node = CollectedUiNode {
            ancestors: Vec::new(),
            location: Default::default(),
            window_fingerprint: None,
            is_collection: false,
            collapsed_children: 0,
            native_id: Some("result".into()),
            parent_index: None,
            role: "AXStaticText".into(),
            name: Some("Display".into()),
            value: Some("16".into()),
            is_protected: false,
            toggle_state: None,
            range: None,
            expansion: None,
            focused: None,
            selected: None,
            text_selection: None,
            editable: None,
            enabled: desk_agent_protocol::computer_use::UiEnabledState::Enabled,
            supported_actions: vec![],
            ancestor_path: vec![],
            fingerprint: "opaque".into(),
        };
        let mut query = UiInspectQuery {
            element_id: None,
            query: Some("missing|display".into()),
            ..Default::default()
        };
        assert!(ui_query_matches(
            &query.query.as_deref().map(|s| std::sync::Arc::new(
                desk_diagnose_core::search_matcher::SearchMatcher::build(
                    s,
                    query.regex,
                    query.case_sensitive
                )
                .unwrap()
            )),
            Some(&query),
            &node
        ));
        query.query = Some("statictext".into());
        assert!(ui_query_matches(
            &query.query.as_deref().map(|s| std::sync::Arc::new(
                desk_diagnose_core::search_matcher::SearchMatcher::build(
                    s,
                    query.regex,
                    query.case_sensitive
                )
                .unwrap()
            )),
            Some(&query),
            &node
        ));
        query.query = Some("RESU".into());
        assert!(ui_query_matches(
            &query.query.as_deref().map(|s| std::sync::Arc::new(
                desk_diagnose_core::search_matcher::SearchMatcher::build(
                    s,
                    query.regex,
                    query.case_sensitive
                )
                .unwrap()
            )),
            Some(&query),
            &node
        ));
        let missing = CollectedUiNode {
            ancestors: Vec::new(),
            location: Default::default(),
            window_fingerprint: None,
            native_id: None,
            ..node
        };
        assert!(!ui_query_matches(
            &query.query.as_deref().map(|s| std::sync::Arc::new(
                desk_diagnose_core::search_matcher::SearchMatcher::build(
                    s,
                    query.regex,
                    query.case_sensitive
                )
                .unwrap()
            )),
            Some(&query),
            &missing
        ));
    }

    #[test]
    fn browser_state_is_unavailable_without_a_paired_extension() {
        let broker = ComputerUseBroker::new();
        let (readiness, surface) = broker.selected_browser_state();
        assert!(readiness.is_none());
        assert!(surface.is_none());
    }

    fn enabled() -> ComputerUseSettings {
        ComputerUseSettings {
            enabled: true,
            observe: true,
            ..Default::default()
        }
    }

    fn observation_off() -> ComputerUseSettings {
        ComputerUseSettings {
            observe: false,
            ..Default::default()
        }
    }

    #[test]
    fn observation_is_denied_when_the_observe_switch_is_off() {
        let broker = ComputerUseBroker::new();
        let error = broker
            .inspect_desktop_session(
                &DesktopSessionInspectParams {
                    include_active_application: false,
                },
                &observation_off(),
            )
            .unwrap_err();
        assert_eq!(error.kind, AgentErrorKind::PermissionDenied);
    }

    #[test]
    fn ui_identity_survives_elapsed_time_input_and_refresh() {
        let broker = ComputerUseBroker::new();
        broker.update_active_session_incarnation(Some("session-a".into()));
        let native = ResolvedObject::UiElement {
            process_id: 42,
            scoped_window_id: None,
            image_path: "/app".into(),
            fingerprint: "native-a".into(),
        };
        let id = broker.register_ui_identity(native.clone()).unwrap();
        let first = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                "session",
                ObjectKind::UiElement,
                native.clone(),
            )
            .unwrap();
        let second = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                "session",
                ObjectKind::UiElement,
                native.clone(),
            )
            .unwrap();
        assert_eq!(first.token, id);
        assert_eq!(second.token, id);
        assert_eq!(first.snapshot_id, second.snapshot_id);
        assert!(broker.resolve_ref(&first).is_ok());
        assert!(broker.resolve_ref(&second).is_ok());
        assert_eq!(broker.resolve_ui_identity(&id).unwrap(), native);
        broker.note_external_input();
        assert_eq!(broker.resolve_ui_identity(&id).unwrap(), native);
        let fresh = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                "session",
                ObjectKind::UiElement,
                native.clone(),
            )
            .unwrap();
        assert_eq!(fresh.token, id);
        assert!(broker.resolve_ref(&first).is_ok());
        assert!(broker.resolve_ref(&fresh).is_ok());
        let rebuilt = ResolvedObject::UiElement {
            process_id: 42,
            scoped_window_id: None,
            image_path: "/app".into(),
            fingerprint: "native-b".into(),
        };
        assert_ne!(broker.register_ui_identity(rebuilt).unwrap(), id);
        broker.update_active_session_incarnation(None);
        assert_eq!(broker.resolve_ui_identity(&id).unwrap(), native);
        broker.update_active_session_incarnation(Some("session-a".into()));
        assert_eq!(broker.register_ui_identity(native.clone()).unwrap(), id);
        broker.update_active_session_incarnation(Some("session-b".into()));
        assert!(broker.resolve_ui_identity(&id).is_err());
        let next_session_id = broker.register_ui_identity(native.clone()).unwrap();
        assert_ne!(next_session_id, id);
        broker.reset_worker_incarnation();
        assert!(broker.resolve_ui_identity(&next_session_id).is_err());
        assert!(broker.resolve_ui_identity(&id).is_err());
        assert_ne!(broker.register_ui_identity(native).unwrap(), id);
    }

    #[test]
    fn stable_id_does_not_grant_read_or_action_authority() {
        let broker = ComputerUseBroker::new();
        let id = broker
            .register_ui_identity(ResolvedObject::UiElement {
                process_id: 42,
                scoped_window_id: None,
                image_path: "/app".into(),
                fingerprint: "native-a".into(),
            })
            .unwrap();
        let params = UiInspectParams {
            retirement_candidates: vec![],
            wait: None,
            allow_unfiltered: false,
            overview: true,
            focused_only: false,
            query: Some(desk_agent_protocol::computer_use::UiInspectQuery {
                element_id: Some(id),
                ..Default::default()
            }),
            element_only: false,
            scope: Default::default(),
            root: None,
            max_depth: 12,
            max_nodes: 20,
            max_bytes: 4096,
        };
        assert_eq!(
            broker
                .inspect_desktop_ui(&params, &observation_off())
                .unwrap_err()
                .kind,
            AgentErrorKind::PermissionDenied
        );
        let mut missing = params;
        missing.query.as_mut().unwrap().element_id = Some("unknown".into());
        let err = broker.inspect_desktop_ui(&missing, &enabled()).unwrap_err();
        assert_eq!(err.kind, AgentErrorKind::InvalidInput);
        assert!(err.message.contains("No full UI listing"));
    }

    #[test]
    fn ui_search_is_required_and_opt_in_does_not_grant_observation() {
        let broker = ComputerUseBroker::new();
        let mut params = UiInspectParams {
            retirement_candidates: vec![],
            wait: None,
            allow_unfiltered: false,
            overview: true,
            focused_only: false,
            query: None,
            element_only: false,
            scope: Default::default(),
            root: None,
            max_depth: 12,
            max_nodes: 20,
            max_bytes: 4096,
        };
        let disabled = observation_off();
        let error = broker.inspect_desktop_ui(&params, &disabled).unwrap_err();
        assert_eq!(error.kind, AgentErrorKind::InvalidInput);
        assert!(error.message.contains("allow_unfiltered"));
        params.allow_unfiltered = true;
        let error = broker.inspect_desktop_ui(&params, &disabled).unwrap_err();
        assert_eq!(error.kind, AgentErrorKind::PermissionDenied);
        // Application-less reads pass input validation with either explicit
        // enumeration or search. They still require observation permission.
        params.allow_unfiltered = false;
        params.query = Some(desk_agent_protocol::computer_use::UiInspectQuery {
            query: Some("Calendar".into()),
            ..Default::default()
        });
        assert!(params.root.is_none());
        assert_eq!(
            broker
                .inspect_desktop_ui(&params, &disabled)
                .unwrap_err()
                .kind,
            AgentErrorKind::PermissionDenied
        );
    }

    #[test]
    fn ui_bounds_fail_before_the_adapter_is_consulted() {
        let broker = ComputerUseBroker::new();
        let error = broker
            .inspect_desktop_ui(
                &UiInspectParams {
                    retirement_candidates: vec![],
                    wait: None,
                    allow_unfiltered: true,
                    overview: false,
                    focused_only: false,
                    query: None,
                    element_only: false,
                    scope: Default::default(),
                    root: None,
                    max_depth: MAX_UI_INSPECT_DEPTH + 1,
                    max_nodes: 1,
                    max_bytes: 1,
                },
                &enabled(),
            )
            .unwrap_err();
        assert_eq!(error.kind, AgentErrorKind::InvalidInput);
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    #[test]
    fn missing_desktop_ui_authority_fails_closed() {
        let error = ui_platform::collect(
            &ObservedApplication {
                window_handle: 0,
                scoped_window_id: None,
                window_title: None,
                process_id: 1,
                image_path: "/usr/bin/example".into(),
                process_started_at: Some(1),
            },
            &UiInspectParams {
                retirement_candidates: vec![],
                wait: None,
                allow_unfiltered: true,
                overview: false,
                focused_only: false,
                query: None,
                element_only: false,
                scope: Default::default(),
                root: None,
                max_depth: 1,
                max_nodes: 1,
                max_bytes: 1,
            },
            None,
            None,
            Default::default(),
        )
        .err()
        .expect("missing desktop authority must not expose UI contents");
        assert_eq!(
            error.kind,
            if cfg!(target_os = "linux") {
                AgentErrorKind::SessionUnavailable
            } else {
                AgentErrorKind::UnsupportedPlatform
            }
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn application_paths_use_exact_platform_comparison() {
        assert!(path_eq(
            "/Applications/Calculator.app",
            "/Applications/Calculator.app"
        ));
        assert!(!path_eq(
            "/Applications/Calculator.app",
            "/applications/calculator.app"
        ));
    }

    #[test]
    fn application_identity_reuses_storage_across_reads_and_changes_on_process_restart() {
        let broker = ComputerUseBroker::new();
        let issue = |started, window| {
            broker
                .issue_ref(
                    &broker.next_snapshot_id(),
                    "session",
                    ObjectKind::Application,
                    ResolvedObject::Application {
                        process_id: 42,
                        scoped_window_id: None,
                        process_started_at: Some(started),
                        image_path: "/app".into(),
                        window_handle: window,
                    },
                )
                .unwrap()
        };
        let first = issue(1, 10);
        for window in 11..100 {
            assert_eq!(issue(1, window), first);
        }
        assert_eq!(broker.objects.lock().unwrap().len(), 1);
        let window = broker
            .issue_ref(
                "read-1",
                "session",
                ObjectKind::Window,
                ResolvedObject::Window {
                    process_id: 42,
                    scoped_window_id: None,
                    image_path: "/app".into(),
                    fingerprint: "window".into(),
                },
            )
            .unwrap();
        let element = broker
            .issue_ref(
                "read-2",
                "session",
                ObjectKind::UiElement,
                ResolvedObject::UiElement {
                    process_id: 42,
                    scoped_window_id: None,
                    image_path: "/app".into(),
                    fingerprint: "button".into(),
                },
            )
            .unwrap();
        for reference in [&first, &window, &element] {
            assert_eq!(reference.snapshot_id, first.snapshot_id);
            broker.resolve_ref(reference).unwrap();
        }
        assert_ne!(issue(2, 10).token, first.token);
        broker.reset_worker_incarnation();
        assert!(broker.resolve_ref(&first).is_err());
        assert!(broker.resolve_ref(&element).is_err());
        assert!(broker.resolve_ref(&window).is_err());
    }

    #[test]
    fn document_observations_and_placeholders_follow_worker_incarnation() {
        let broker = ComputerUseBroker::new();
        let front = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                "session",
                ObjectKind::Document,
                ResolvedObject::FrontDocument {
                    application: FrontDocumentApplication::Pages,
                },
            )
            .unwrap();
        assert!(broker.resolve_ref(&front).is_err());
        let mut forged = front.clone();
        forged.snapshot_id.push_str("-forged");
        assert!(broker.resolve_stored(&forged).is_err());
        let pages = ResolvedObject::IworkPagesDocument {
            document_identity_sha256: "page-doc".into(),
            before_sha256: "original".into(),
        };
        let bound = broker
            .resolve_front_document(&front, |_| Ok(pages.clone()))
            .unwrap();
        let doc = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                "session",
                ObjectKind::Document,
                bound,
            )
            .unwrap();
        assert_eq!(broker.resolve_stored(&doc).unwrap(), pages);
        broker.reset_worker_incarnation();
        assert!(broker.resolve_ref(&doc).is_err());
    }

    #[test]
    fn full_store_reclaims_a_whole_document_snapshot_and_keeps_desktop_objects() {
        let broker = ComputerUseBroker::new();
        let first = broker.next_snapshot_id();
        let resolved = ResolvedObject::Range {
            document_url_hash: "sheet".into(),
            address: "A1".into(),
        };
        let issue = |snapshot: &str, kind| {
            broker
                .issue_ref(snapshot, "session", kind, resolved.clone())
                .unwrap()
        };
        let document = issue(&first, ObjectKind::Document);
        let sheet = issue(&first, ObjectKind::Worksheet);
        let range = issue(&first, ObjectKind::Range);
        assert_ne!(document.token, range.token);
        assert_ne!(sheet.token, range.token);
        assert_eq!(range.snapshot_id, first);
        let next = broker.next_snapshot_id();
        let kept = issue(&next, ObjectKind::Range);
        let desktop = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                "session",
                ObjectKind::DesktopSession,
                ResolvedObject::DesktopSession {
                    session_id: "one".into(),
                },
            )
            .unwrap();
        {
            let mut objects = broker.objects.lock().unwrap();
            let sample =
                objects[&reference_storage_key(&desktop.token, &desktop.snapshot_id)].clone();
            for i in objects.len()..MAX_OBJECT_REFS {
                objects.insert(format!("other-{i}"), sample.clone());
            }
        }
        let last = issue(&next, ObjectKind::Worksheet);
        for old in [document, sheet, range] {
            assert!(broker.resolve_ref(&old).is_err());
        }
        for current in [kept, last, desktop] {
            assert!(broker.resolve_ref(&current).is_ok());
        }
        assert_eq!(broker.objects.lock().unwrap().len(), MAX_OBJECT_REFS - 2);
    }

    #[test]
    fn desktop_references_are_stable_and_have_no_expiry() {
        let broker = ComputerUseBroker::new();
        let snapshot = broker.next_snapshot_id();
        let first = broker
            .issue_ref(
                &snapshot,
                "test-incarnation",
                ObjectKind::DesktopSession,
                ResolvedObject::DesktopSession {
                    session_id: "1".into(),
                },
            )
            .unwrap();
        let second = broker
            .issue_ref(
                &snapshot,
                "test-incarnation",
                ObjectKind::DesktopSession,
                ResolvedObject::DesktopSession {
                    session_id: "1".into(),
                },
            )
            .unwrap();
        assert_eq!(first.token, second.token);
        assert!(broker.resolve_ref(&first).is_ok());
        assert!(broker.resolve_ref(&second).is_ok());
    }

    #[test]
    fn missing_objects_fail_resolution() {
        let broker = ComputerUseBroker::new();
        let reference = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                "test-incarnation",
                ObjectKind::DesktopSession,
                ResolvedObject::DesktopSession {
                    session_id: "1".into(),
                },
            )
            .unwrap();
        let mut unknown = reference.clone();
        unknown.token = "never-issued".into();
        assert!(
            broker
                .resolve_ref(&unknown)
                .err()
                .unwrap()
                .message
                .contains("no longer available")
        );
        assert!(broker.resolve_ref(&reference).is_ok());
    }

    #[test]
    fn reference_from_another_worker_incarnation_is_rejected() {
        let first = ComputerUseBroker::new();
        let second = ComputerUseBroker::new();
        let reference = first
            .issue_ref(
                &first.next_snapshot_id(),
                "test-incarnation",
                ObjectKind::DesktopSession,
                ResolvedObject::DesktopSession {
                    session_id: "1".into(),
                },
            )
            .unwrap();
        let error = second.resolve_ref(&reference).unwrap_err();
        assert_eq!(error.kind, AgentErrorKind::InvalidInput);
    }

    #[test]
    fn resetting_shared_broker_advances_incarnation_and_invalidates_refs() {
        let broker = ComputerUseBroker::new();
        let before = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                "test-incarnation",
                ObjectKind::Application,
                ResolvedObject::Application {
                    window_handle: 2,
                    scoped_window_id: None,
                    process_id: 7,
                    image_path: "app".into(),
                    process_started_at: None,
                },
            )
            .unwrap();
        broker.set_input_ownership_ready(true);
        *broker.active_session_incarnation.lock().unwrap() = Some("session-before-respawn".into());
        broker
            .acquire_writer_lease(WriterLeaseRequest {
                scope: WriterLeaseScope::InteractiveSession,
                work_id: "work-before-respawn".into(),
                action_request_id: "action-before-respawn".into(),
                execution_generation: "generation-before-respawn".into(),
                approved_actor_id: "7".into(),
                interactive_session_incarnation: "session-before-respawn".into(),
                expires_at: jiff::Timestamp::now() + jiff::SignedDuration::from_secs(30),
            })
            .unwrap();

        broker.reset_worker_incarnation();
        let after_snapshot = broker.next_snapshot_id();

        assert_ne!(before.snapshot_id, after_snapshot);
        assert!(broker.resolve_ref(&before).is_err());
        assert!(!broker.input_ownership_is_ready());
        assert!(broker.active_session_incarnation.lock().unwrap().is_none());
        assert_eq!(
            broker
                .require_writer_lease("generation-before-respawn")
                .unwrap_err()
                .kind,
            AgentErrorKind::Cancelled
        );
    }

    #[test]
    fn tampered_snapshot_is_rejected() {
        let broker = ComputerUseBroker::new();
        let mut reference = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                "test-incarnation",
                ObjectKind::DesktopSession,
                ResolvedObject::DesktopSession {
                    session_id: "1".into(),
                },
            )
            .unwrap();
        reference.snapshot_id.push_str("-tampered");
        let error = broker.resolve_ref(&reference).unwrap_err();
        assert_eq!(error.kind, AgentErrorKind::InvalidInput);
    }

    #[test]
    fn desktop_interrupt_cancels_only_bound_foreground_and_background_writers() {
        use desk_agent_protocol::desktop_assistance::{
            DesktopActionBinding, InterruptDesktopActionsPayload,
        };
        let binding = DesktopActionBinding {
            controller_connection_id: "ctrl".into(),
            connection_epoch: "e".into(),
            conversation_id: "chat".into(),
            mode_revision: 7,
            control_revision: 8,
        };
        let mut fence = crate::desktop_interrupt::DesktopFence::default();
        fence.apply(&InterruptDesktopActionsPayload {
            scope_only: true,
            binding: binding.clone(),
        });
        let broker = ComputerUseBroker::new();
        *broker.active_session_incarnation.lock().unwrap() = Some("session".into());
        for scope in [
            WriterLeaseScope::InteractiveSession,
            WriterLeaseScope::BackgroundApplication,
        ] {
            for desktop in [
                None,
                Some(binding.clone()),
                Some(DesktopActionBinding {
                    mode_revision: 8,
                    ..binding.clone()
                }),
            ] {
                let should_stop = desktop == Some(binding.clone());
                broker
                    .acquire_desktop_writer(
                        WriterLeaseRequest {
                            scope,
                            work_id: "work".into(),
                            action_request_id: "action".into(),
                            execution_generation: "generation".into(),
                            approved_actor_id: "7".into(),
                            interactive_session_incarnation: "session".into(),
                            expires_at: jiff::Timestamp::now()
                                + jiff::SignedDuration::from_secs(30),
                        },
                        desktop,
                    )
                    .unwrap();
                assert!(broker.interrupt_desktop_writer(&fence));
                assert_eq!(
                    broker.require_writer_lease("generation").is_err(),
                    should_stop
                );
                assert!(broker.release_writer_lease("generation"));
            }
        }
    }

    #[test]
    fn writer_lease_requires_the_latest_device_session_incarnation() {
        let broker = ComputerUseBroker::new();
        *broker.active_session_incarnation.lock().unwrap() = Some("session-current".into());
        let request = WriterLeaseRequest {
            scope: WriterLeaseScope::InteractiveSession,
            work_id: "work".into(),
            action_request_id: "action".into(),
            execution_generation: "generation".into(),
            approved_actor_id: "7".into(),
            interactive_session_incarnation: "session-stale".into(),
            expires_at: jiff::Timestamp::now() + jiff::SignedDuration::from_secs(30),
        };
        let error = broker.acquire_writer_lease(request.clone()).unwrap_err();
        assert_eq!(error.kind, AgentErrorKind::InvalidInput);

        let current = WriterLeaseRequest {
            interactive_session_incarnation: "session-current".into(),
            ..request
        };
        broker.acquire_writer_lease(current).unwrap();
    }

    #[test]
    fn file_writer_without_observation_remains_worker_bound_and_survives_input() {
        use desk_agent_protocol::computer_use::{ComputerActionKind, FilePatchAction};
        let broker = ComputerUseBroker::new();
        let readiness = broker.readiness(
            &ComputerUseSettings {
                enabled: true,
                observe: false,
                ..Default::default()
            },
            false,
            false,
        );
        assert!(broker.active_session_incarnation.lock().unwrap().is_none());
        let request = WriterLeaseRequest {
            scope: crate::worker::agent::computer_use_writer::scope_for_action(
                &ComputerActionKind::File(FilePatchAction::CreateTextArtifact {
                    file_name: "output.txt".into(),
                    content_utf8: "approved text".into(),
                }),
                &ComputerUseAdapterRef {
                    kind: ComputerUseAdapterKind::FileSystem,
                    version: "file-workspace/v1".into(),
                },
            ),
            work_id: "file-work".into(),
            action_request_id: "file-action".into(),
            execution_generation: "file-generation".into(),
            approved_actor_id: "7".into(),
            interactive_session_incarnation: readiness.interactive_session_incarnation,
            expires_at: jiff::Timestamp::now() + jiff::SignedDuration::from_secs(30),
        };
        assert!(
            broker
                .acquire_writer_lease(WriterLeaseRequest {
                    scope: WriterLeaseScope::InteractiveSession,
                    ..request.clone()
                })
                .is_err()
        );
        broker.acquire_writer_lease(request.clone()).unwrap();
        broker.require_writer_lease("file-generation").unwrap();
        #[cfg(target_os = "linux")]
        {
            // An absent/restarting a11y bus is not physical user input and must
            // not periodically cancel headless file transactions.
            broker.invalidate_linux_ui();
            broker.invalidate_linux_ui();
            broker.require_writer_lease("file-generation").unwrap();
        }
        assert!(
            broker
                .acquire_writer_lease(WriterLeaseRequest {
                    execution_generation: "competing-generation".into(),
                    ..request.clone()
                })
                .is_err()
        );
        // Local keyboard and mouse input does not interrupt file work; only a
        // new worker incarnation does.
        broker.note_external_input();
        broker.require_writer_lease("file-generation").unwrap();
        broker.reset_worker_incarnation();
        assert!(broker.require_writer_lease("file-generation").is_err());
        broker.release_writer_lease("file-generation");
        assert!(broker.acquire_writer_lease(request).is_err());
    }

    #[test]
    fn live_session_change_preempts_writer_and_invalidates_every_reference() {
        let broker = ComputerUseBroker::new();
        broker.update_active_session_incarnation(Some("session-a".into()));
        let reference = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                "session-a",
                ObjectKind::Application,
                ResolvedObject::Application {
                    window_handle: 2,
                    scoped_window_id: None,
                    process_id: 7,
                    image_path: "app".into(),
                    process_started_at: None,
                },
            )
            .unwrap();
        broker
            .acquire_writer_lease(WriterLeaseRequest {
                scope: WriterLeaseScope::InteractiveSession,
                work_id: "work".into(),
                action_request_id: "action".into(),
                execution_generation: "generation".into(),
                approved_actor_id: "7".into(),
                interactive_session_incarnation: "session-a".into(),
                expires_at: jiff::Timestamp::now() + jiff::SignedDuration::from_secs(30),
            })
            .unwrap();

        broker.update_active_session_incarnation(Some("session-b".into()));

        assert_eq!(
            broker.require_writer_lease("generation").unwrap_err().kind,
            AgentErrorKind::Cancelled
        );
        assert!(broker.resolve_ref(&reference).is_err());
        assert_eq!(
            broker.active_session_incarnation.lock().unwrap().as_deref(),
            Some("session-b")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires a macOS Aqua session with Input Monitoring permission and a physical keyboard or mouse event after the ready marker is written"]
    fn live_external_macos_input_preempts_the_writer_lease() {
        let broker = Arc::new(ComputerUseBroker::new());
        let monitor =
            super::super::macos_input_ownership::MacosInputOwnershipMonitor::start(&broker)
                .expect("the passive macOS input event tap must start");
        let session = "macos-live-input-session";
        *broker.active_session_incarnation.lock().unwrap() = Some(session.into());
        let initial_epoch = broker.human_input_epoch();
        broker
            .acquire_writer_lease(WriterLeaseRequest {
                scope: WriterLeaseScope::InteractiveSession,
                work_id: "macos-live-work".into(),
                action_request_id: "macos-live-action".into(),
                execution_generation: "macos-live-generation".into(),
                approved_actor_id: "7".into(),
                interactive_session_incarnation: session.into(),
                expires_at: jiff::Timestamp::now() + jiff::SignedDuration::from_secs(30),
            })
            .expect("acquire macOS live writer lease");

        let marker = std::env::var_os("LAD_INPUT_PREEMPT_READY_FILE")
            .expect("LAD_INPUT_PREEMPT_READY_FILE must name an external-harness marker");
        std::fs::write(&marker, b"ready").expect("write input-preemption ready marker");

        let deadline = StdInstant::now() + StdDuration::from_secs(30);
        while broker.human_input_epoch() == initial_epoch {
            assert!(
                StdInstant::now() < deadline,
                "no external macOS GUI input was observed in time"
            );
            std::thread::sleep(StdDuration::from_millis(25));
        }
        assert_eq!(
            broker
                .require_writer_lease("macos-live-generation")
                .expect_err("external macOS input must preempt the writer lease")
                .kind,
            AgentErrorKind::Cancelled
        );

        let _ = std::fs::remove_file(marker);
        drop(monitor);
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    #[test]
    fn human_input_invalidates_existing_references() {
        let broker = ComputerUseBroker::new();
        let reference = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                "test-incarnation",
                ObjectKind::UiElement,
                ResolvedObject::UiElement {
                    process_id: 1,
                    scoped_window_id: None,
                    image_path: "app".into(),
                    fingerprint: "snapshot".into(),
                },
            )
            .unwrap();
        assert!(broker.resolve_ref(&reference).is_ok());
        broker.note_browser_input();
        let error = broker.resolve_ref(&reference).unwrap_err();
        assert_eq!(error.kind, AgentErrorKind::InvalidInput);
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn approval_input_and_elapsed_time_preserve_identity_but_worker_restart_does_not() {
        let broker = ComputerUseBroker::new();
        let reference = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                "session",
                ObjectKind::UiElement,
                ResolvedObject::UiElement {
                    process_id: 1,
                    scoped_window_id: None,
                    image_path: "app".into(),
                    fingerprint: "identity".into(),
                },
            )
            .unwrap();
        let epoch = broker.human_input_epoch();
        broker.note_external_input();
        broker.note_browser_input();
        assert!(broker.human_input_epoch() > epoch);
        assert!(broker.resolve_ref(&reference).is_ok());
        let reference = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                "session",
                ObjectKind::UiElement,
                ResolvedObject::UiElement {
                    process_id: 1,
                    scoped_window_id: None,
                    image_path: "app".into(),
                    fingerprint: "identity".into(),
                },
            )
            .unwrap();
        broker.reset_worker_incarnation();
        assert!(broker.resolve_ref(&reference).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn human_input_and_elapsed_time_preserve_window_identity() {
        let broker = ComputerUseBroker::new();
        let reference = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                "session",
                ObjectKind::Window,
                ResolvedObject::Window {
                    process_id: 1,
                    scoped_window_id: None,
                    image_path: "app".into(),
                    fingerprint: "window".into(),
                },
            )
            .unwrap();
        broker.note_external_input();
        assert!(broker.resolve_ref(&reference).is_ok());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn human_input_preserves_application_selection_identity() {
        let broker = ComputerUseBroker::new();
        let reference = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                "session",
                ObjectKind::Application,
                ResolvedObject::Application {
                    window_handle: 0,
                    scoped_window_id: None,
                    process_id: 1,
                    image_path: "/Applications/Calculator.app/Contents/MacOS/Calculator".into(),
                    process_started_at: Some(7),
                },
            )
            .unwrap();
        broker.note_external_input();
        assert!(broker.resolve_ref(&reference).is_ok());
        // Removing or changing the process identity is still checked at read time.
        assert!(matches!(
            broker.resolve_ref(&reference).unwrap(),
            ResolvedObject::Application {
                process_started_at: Some(7),
                ..
            }
        ));
        broker.reset_worker_incarnation();
        assert!(broker.resolve_ref(&reference).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn numbers_live_formula_uses_the_frozen_ast_allowlist() {
        let broker = ComputerUseBroker::new();
        let target = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                "test-incarnation",
                ObjectKind::Range,
                ResolvedObject::IworkNumbersCell {
                    document_identity_sha256: "document".into(),
                    sheet_name: "Sheet 1".into(),
                    table_name: "Table 1".into(),
                    cell_address: "A3".into(),
                    before_sha256: "before".into(),
                },
            )
            .unwrap();
        let mut ceiling = enabled();
        ceiling.iwork_semantic = true;
        let valid = ComputerActionKind::SpreadsheetLive(
            desk_agent_protocol::computer_use::SpreadsheetLivePatchAction::SetCellFormula {
                formula: "=SUM(A1:A2)".into(),
            },
        );
        broker
            .preflight_iwork_action(&target, &valid, &ceiling)
            .unwrap();
        let rejected = ComputerActionKind::SpreadsheetLive(
            desk_agent_protocol::computer_use::SpreadsheetLivePatchAction::SetCellFormula {
                formula: "=WEBSERVICE(A1)".into(),
            },
        );
        assert_eq!(
            broker
                .preflight_iwork_action(&target, &rejected, &ceiling)
                .unwrap_err()
                .kind,
            AgentErrorKind::InvalidInput
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires a logged-in macOS session and open documents in all three iWork apps"]
    fn iwork_readiness_issues_exact_refs_for_all_live_providers() {
        let broker = ComputerUseBroker::new();
        let mut ceiling = enabled();
        ceiling.iwork_semantic = true;
        let readiness = broker.readiness(&ceiling, false, false);
        for capability in [
            Capability::SpreadsheetInspectLive,
            Capability::SpreadsheetUpdateLiveConfirmed,
            Capability::DocumentInspectLive,
            Capability::DocumentReplaceLiveBodyConfirmed,
            Capability::PresentationInspectLive,
            Capability::PresentationUpdateLiveConfirmed,
        ] {
            let item = readiness
                .capabilities
                .iter()
                .find(|item| item.capability == capability)
                .unwrap();
            assert!(item.supported && item.ready, "{capability:?}: {item:?}");
        }
        assert_eq!(
            readiness
                .context_references
                .iter()
                .filter(|reference| {
                    matches!(
                        reference.capability,
                        Capability::SpreadsheetInspectLive
                            | Capability::DocumentInspectLive
                            | Capability::PresentationInspectLive
                    )
                })
                .count(),
            3
        );
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn semantic_action_monitor_state_starts_fail_closed_and_is_explicit() {
        let broker = ComputerUseBroker::new();
        assert!(!broker.input_ownership_ready.load(Ordering::SeqCst));

        broker.set_input_ownership_ready(true);
        assert!(broker.input_ownership_ready.load(Ordering::SeqCst));

        broker.set_input_ownership_ready(false);
        assert!(!broker.input_ownership_ready.load(Ordering::SeqCst));
    }

    #[test]
    fn reference_ttl_covers_readiness_cache_and_model_request_windows() {
        const MODEL_REQUEST_TIMEOUT_SECS: i64 = 180;

        const {
            assert!(
                RAW_INPUT_OBSERVATION_TTL_SECS
                    > READINESS_VALIDITY_SECS + MODEL_REQUEST_TIMEOUT_SECS,
                "a raw input observation must survive until the first model tool call"
            );
        }
    }

    #[test]
    fn computer_use_off_keeps_diagnostics_exec_and_the_file_workspace_ready() {
        let broker = ComputerUseBroker::new();
        let computer_use_off = ComputerUseSettings {
            enabled: false,
            ..ComputerUseSettings::default()
        };
        let readiness = broker.readiness(&computer_use_off, false, false);
        readiness.validate().unwrap();
        let observed = desk_utils::datetime::parse_rfc3339(&readiness.observed_at).unwrap();
        let expires = desk_utils::datetime::parse_rfc3339(&readiness.expires_at).unwrap();
        assert_eq!((expires - observed).as_secs(), 60);
        assert!(readiness.capabilities.iter().all(|entry| {
            if matches!(
                entry.capability,
                Capability::SystemReadInfo
                    | Capability::SystemListProcesses
                    | Capability::SystemListNetworkPorts
                    | Capability::SystemListContainers
                    | Capability::FileList
                    | Capability::FileReadText
                    | Capability::SpreadsheetInspectFiles
                    | Capability::SpreadsheetPreviewMerge
                    | Capability::DocumentPreview
                    | Capability::TerminalReadOutput
                    // The file workspace is not Computer Use.
                    | Capability::SpreadsheetCreateFileConfirmed
                    | Capability::DocumentCreateReportConfirmed
                    | Capability::DirectoryCreateConfirmed
                    | Capability::FileCreateTextConfirmed
                    | Capability::SkillMaterializeBundleConfirmed
                    | Capability::DraftCreateLocalConfirmed
                    | Capability::DocumentConvertConfirmed
            ) {
                entry.ready == cfg!(any(windows, target_os = "linux", target_os = "macos"))
            } else if matches!(
                entry.capability,
                Capability::FileUpdateTextConfirmed | Capability::FileDeleteTextConfirmed
            ) {
                // Needs only the recovery storage, which macOS always has
                // and the other platforms report once it opens.
                entry.ready == cfg!(target_os = "macos")
            } else if entry.capability == Capability::SystemListServices {
                entry.ready
                    == (cfg!(any(windows, target_os = "linux", target_os = "macos"))
                        && crate::worker::agent::collectors::service_status::ready())
            } else if entry.capability == Capability::CommandRunConfirmed {
                entry.ready
                    == (cfg!(any(windows, target_os = "linux", target_os = "macos"))
                        && !crate::exec_shells::available_exec_shells().is_empty())
            } else {
                !entry.ready
            }
        }));
        let expected = std::collections::HashSet::from([
            Capability::SystemReadInfo,
            Capability::SystemListProcesses,
            Capability::SystemListNetworkPorts,
            Capability::SystemListServices,
            Capability::SystemListContainers,
            Capability::DesktopInspectSession,
            Capability::DesktopInspectUi,
            Capability::DesktopRunUiActionsConfirmed,
            Capability::DesktopSendBackgroundInputConfirmed,
            Capability::DesktopSendRawInputConfirmed,
            Capability::DesktopSendOutputInputConfirmed,
            #[cfg(target_os = "macos")]
            Capability::SpreadsheetInspectLive,
            #[cfg(target_os = "macos")]
            Capability::SpreadsheetUpdateLiveConfirmed,
            #[cfg(target_os = "macos")]
            Capability::DocumentInspectLive,
            #[cfg(target_os = "macos")]
            Capability::DocumentReplaceLiveBodyConfirmed,
            #[cfg(target_os = "macos")]
            Capability::PresentationInspectLive,
            #[cfg(target_os = "macos")]
            Capability::PresentationUpdateLiveConfirmed,
            #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
            Capability::SpreadsheetInspectCell,
            #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
            Capability::SpreadsheetUpdateCopyConfirmed,
            #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
            Capability::DocumentInspectFile,
            #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
            Capability::DocumentReplaceCopyBodyConfirmed,
            #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
            Capability::PresentationInspectFile,
            #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
            Capability::PresentationUpdateCopyConfirmed,
            Capability::FileList,
            Capability::FileReadText,
            Capability::SpreadsheetInspectFiles,
            Capability::SpreadsheetPreviewMerge,
            Capability::SpreadsheetCreateFileConfirmed,
            Capability::DocumentCreateReportConfirmed,
            Capability::DirectoryCreateConfirmed,
            Capability::FileCreateTextConfirmed,
            Capability::SkillMaterializeBundleConfirmed,
            Capability::FileUpdateTextConfirmed,
            Capability::FileDeleteTextConfirmed,
            Capability::DraftCreateLocalConfirmed,
            Capability::DraftPrepareEmailConfirmed,
            Capability::TerminalReadOutput,
            Capability::DesktopCaptureScreen,
            Capability::CommandRunConfirmed,
            Capability::BrowserObserve,
            Capability::BrowserNavigateConfirmed,
            Capability::BrowserInputConfirmed,
            Capability::AppList,
            Capability::AppLaunchConfirmed,
            Capability::DocumentPreview,
            Capability::DocumentConvertConfirmed,
        ]);
        assert_eq!(readiness.capabilities.len(), expected.len());
        let actual: std::collections::HashSet<_> = readiness
            .capabilities
            .iter()
            .map(|entry| entry.capability)
            .collect();
        assert_eq!(actual, expected);

        // Once recovery storage is ready, text writes and command restore
        // are available with Computer Use still off; Computer Use itself is not.
        #[cfg(any(windows, target_os = "linux"))]
        broker.set_file_recovery_ready(true);
        let readiness = broker.readiness(&computer_use_off, false, false);
        let ready = |capability| {
            readiness
                .capabilities
                .iter()
                .any(|entry| entry.capability == capability && entry.ready)
        };
        let supported = cfg!(any(windows, target_os = "linux", target_os = "macos"));
        assert_eq!(ready(Capability::FileUpdateTextConfirmed), supported);
        assert_eq!(ready(Capability::FileDeleteTextConfirmed), supported);
        assert!(!ready(Capability::AppLaunchConfirmed));
        assert!(!ready(Capability::DesktopRunUiActionsConfirmed));
    }

    #[test]
    fn equivalent_readiness_heartbeats_keep_the_same_revision() {
        let broker = ComputerUseBroker::new();
        let settings = ComputerUseSettings::default();
        let first = broker.readiness(&settings, false, false);
        let second = broker.readiness(&settings, false, false);
        assert_eq!(first.revision, second.revision);
        assert_ne!(first.observed_at, "");
        assert_ne!(second.expires_at, "");
    }

    #[test]
    fn text_mutations_follow_storage_readiness_without_granting_directory_authority() {
        let broker = ComputerUseBroker::new();
        for storage_ready in [false, true] {
            #[cfg(any(windows, target_os = "linux"))]
            broker.set_file_recovery_ready(storage_ready);
            let effective_storage_ready = cfg!(target_os = "macos") || storage_ready;
            for enabled in [false, true, false] {
                let settings = ComputerUseSettings {
                    enabled,
                    ..Default::default()
                };
                let report = broker.readiness(&settings, false, false);
                for capability in [
                    Capability::FileUpdateTextConfirmed,
                    Capability::FileDeleteTextConfirmed,
                ] {
                    let entry = report
                        .capabilities
                        .iter()
                        .find(|entry| entry.capability == capability)
                        .unwrap();
                    assert_eq!(
                        entry.supported,
                        cfg!(any(target_os = "macos", target_os = "linux", windows))
                    );
                    // The Computer Use master switch does not gate file work.
                    assert_eq!(
                        entry.ready,
                        effective_storage_ready
                            && cfg!(any(target_os = "macos", target_os = "linux", windows))
                    );
                    assert_eq!(
                        entry.adapter.version,
                        desk_diagnose_core::ai_agent::TEXT_FILE_ADAPTER_VERSION
                    );
                }
                assert!(
                    !report
                        .context_references
                        .iter()
                        .any(|reference| reference.object_ref.object_kind == ObjectKind::Directory)
                );
            }
        }
    }

    #[test]
    fn a_replacement_worker_continues_above_its_predecessors_revisions() {
        let first = ComputerUseBroker::new();
        let mut last = first
            .readiness(&ComputerUseSettings::default(), false, false)
            .revision;
        for revision in 1..=3 {
            let changed = ComputerUseSettings {
                revision,
                ..ComputerUseSettings::default()
            };
            let next = first.readiness(&changed, false, false).revision;
            assert!(next > last);
            last = next;
        }
        drop(first);
        std::thread::sleep(std::time::Duration::from_millis(2));
        // The next worker process on the same connection must not report a
        // revision the host has already seen.
        let replacement = ComputerUseBroker::new();
        let first_report = replacement
            .readiness(&ComputerUseSettings::default(), false, false)
            .revision;
        assert!(first_report > last, "{first_report} <= {last}");
        // A JavaScript client still reads the revision exactly.
        assert!(first_report < 1 << 53);
    }

    #[test]
    fn local_ceiling_change_advances_readiness_revision() {
        let broker = ComputerUseBroker::new();
        let first = broker.readiness(&ComputerUseSettings::default(), false, false);
        let changed = ComputerUseSettings {
            revision: 1,
            ..ComputerUseSettings::default()
        };
        let second = broker.readiness(&changed, false, false);
        assert!(second.revision > first.revision);
    }

    /// Saving the Computer Use card invalidates device approvals that have not
    /// run: every save advances the settings revision, the worker applies it
    /// as its local ceiling, and the readiness revision approvals are bound to
    /// changes. The center then treats those approvals as stale
    /// (`desk_diagnose_core::permission_grant::stale_approval_target`) and the
    /// dispatch edge refuses their execution. Without a save the revision stays
    /// put, so readiness refreshes do not invalidate approvals.
    #[test]
    fn saving_the_computer_use_card_invalidates_unexecuted_approvals() {
        use crate::model::settings::ComputerUseSwitchesUpdate;
        let broker = ComputerUseBroker::new();
        let mut settings = ComputerUseSettings::default();
        let approved = broker.readiness(&settings, false, false).revision;
        assert_eq!(broker.readiness(&settings, false, false).revision, approved);

        // Saving the same switches still counts.
        let switches = settings.switches();
        settings
            .update_switches(ComputerUseSwitchesUpdate {
                expected_revision: switches.revision,
                enabled: switches.enabled,
                observe: switches.observe,
                office_semantic: switches.office_semantic,
                iwork_semantic: switches.iwork_semantic,
                generic_semantic_ui: switches.generic_semantic_ui,
                raw_input_fallback: switches.raw_input_fallback,
                desktop_unattended_enabled: Some(switches.desktop_unattended_enabled),
                output_input_unattended_enabled: Some(switches.output_input_unattended_enabled),
            })
            .unwrap();
        let after_save = broker.readiness(&settings, false, false);
        assert_eq!(after_save.local_ceiling_revision, settings.revision);
        assert_ne!(after_save.revision, approved);
        assert_eq!(
            broker.readiness(&settings, false, false).revision,
            after_save.revision
        );
    }

    /// The worker reports its command sandbox support and execution identity
    /// as probed once for its lifetime, and both are part of the material
    /// state behind the readiness revision.
    #[test]
    fn readiness_reports_the_command_sandbox_and_execution_identity() {
        let broker = ComputerUseBroker::new();
        let readiness = broker.readiness(&ComputerUseSettings::default(), false, false);
        assert_eq!(
            readiness.exec_sandbox,
            crate::worker::exec_sandbox::sandbox_support()
        );
        assert_eq!(
            readiness.exec_identity,
            crate::worker::exec_sandbox::execution_identity()
        );
        #[cfg(target_os = "macos")]
        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(readiness.exec_sandbox, ExecSandboxSupport::Supported);
            assert!(!readiness.exec_identity.is_notable());
        }
        // Windows: supported once the start-up self-test passes, except as
        // SYSTEM (plan 6.5).
        #[cfg(windows)]
        if !readiness.exec_identity.system {
            assert_eq!(readiness.exec_sandbox, ExecSandboxSupport::Supported);
        }

        let mut changed = readiness.clone();
        changed.exec_sandbox = ExecSandboxSupport::Unsupported(
            desk_agent_protocol::exec::ExecSandboxUnsupportedReason::KernelUnsupported,
        );
        let sandbox_revision = broker.stable_readiness_revision(&changed);
        assert!(sandbox_revision > readiness.revision);
        let mut changed = readiness.clone();
        changed.exec_identity.root = !changed.exec_identity.root;
        assert!(broker.stable_readiness_revision(&changed) > sandbox_revision);
    }

    #[test]
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    fn file_readiness_ignores_the_master_switch_and_leaves_scope_to_the_conversation() {
        let broker = ComputerUseBroker::new();
        for enabled in [false, true] {
            let settings = ComputerUseSettings {
                enabled,
                revision: u64::from(enabled),
                ..Default::default()
            };
            let readiness = broker.readiness(&settings, false, false);
            let entry = readiness
                .capabilities
                .iter()
                .find(|entry| entry.capability == Capability::FileCreateTextConfirmed)
                .unwrap();
            assert!(entry.supported);
            assert!(entry.ready);
            assert_eq!(entry.reason, None);
        }
    }

    #[test]
    fn application_readiness_uses_the_same_optional_policy_as_execution() {
        let path = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut settings = ComputerUseSettings::default();
        assert_eq!(application_readiness_reason(&settings, Some(&path)), None);
        assert_eq!(
            application_readiness_reason(&settings, None),
            Some(ComputerUseReadinessReason::AdapterUnavailable)
        );
        assert_eq!(
            application_readiness_reason(&settings, Some("")),
            Some(ComputerUseReadinessReason::DisabledByLocalCeiling)
        );
        settings
            .allowed_application_paths
            .push(format!("{path}-other"));
        assert_eq!(
            application_readiness_reason(&settings, Some(&path)),
            Some(ComputerUseReadinessReason::DisabledByLocalCeiling)
        );
        settings.allowed_application_paths.push(path.clone());
        assert_eq!(application_readiness_reason(&settings, Some(&path)), None);
    }

    #[test]
    fn application_policy_tightening_rejects_an_old_ui_reference_before_native_dispatch() {
        let broker = ComputerUseBroker::new();
        broker.set_input_ownership_ready(true);
        let path = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let target = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                "session",
                ObjectKind::UiElement,
                ResolvedObject::UiElement {
                    process_id: 42,
                    scoped_window_id: None,
                    image_path: path.clone(),
                    fingerprint: "opaque-node".into(),
                },
            )
            .unwrap();
        let mut settings = ComputerUseSettings {
            enabled: true,
            generic_semantic_ui: true,
            ..Default::default()
        };
        assert!(settings.application_allowed(&path));
        settings
            .update_application_policy(crate::model::settings::ComputerUseApplicationPolicyUpdate {
                expected_revision: 0,
                allowed_application_paths: vec![format!("{path}-different")],
            })
            .unwrap();
        let (error, effect) = broker
            .execute_ui_action_with_effect(
                &target,
                &UiSemanticAction::Invoke,
                &settings,
                &mut super::super::ui_readback::ReadbackBudget::fixture(),
            )
            .expect_err("the old reference must be rejected before native dispatch");
        assert!(!effect);
        assert_eq!(error.kind, AgentErrorKind::PermissionDenied);
        assert!(error.message.contains("allowlist"));
    }

    #[test]
    fn window_capture_ignores_unrelated_foreground_failure_but_display_does_not() {
        let mut params = ScreenCaptureParams::default();
        let blocked = || {
            Err(error(
                AgentErrorKind::PermissionDenied,
                "unrelated foreground blocked",
                false,
            ))
        };
        assert!(check_capture_foreground(&params, blocked).is_err());
        params.window = Some(ObjectRef {
            token: "selected-window".into(),
            snapshot_id: "snapshot".into(),
            object_kind: ObjectKind::Window,
        });
        check_capture_foreground(&params, || {
            panic!("window capture must not inspect foreground")
        })
        .unwrap();
    }

    #[test]
    fn screen_capture_is_bound_to_the_resolved_display() {
        let selected = r"\\.\DISPLAY2";
        validate_screen_selection(
            &ScreenCaptureParams {
                display: None,
                window: None,
            },
            selected,
        )
        .unwrap();
        validate_screen_selection(
            &ScreenCaptureParams {
                display: Some(
                    super::super::collectors::screen_capture::display::reference(selected),
                ),
                window: None,
            },
            selected,
        )
        .unwrap();
        assert_eq!(
            validate_screen_selection(&ScreenCaptureParams::default(), "")
                .unwrap_err()
                .kind,
            AgentErrorKind::PermissionDenied
        );
        assert_eq!(
            validate_screen_selection(
                &ScreenCaptureParams {
                    display: Some(r"\\.\DISPLAY1".into()),
                    window: None,
                },
                selected,
            )
            .unwrap_err()
            .kind,
            AgentErrorKind::PermissionDenied
        );
    }

    #[test]
    fn screen_capture_isolated_blackout_wires_sensitivity_check_and_fails_closed() {
        let broker = Arc::new(ComputerUseBroker::new());
        let permit = ScreenCapturePermit {
            window_ref: None,
            broker,
            window_target: None,
        };

        // Raw BGRA frame must never be mutated by isolated blackout.
        let source = vec![200u8, 100, 50, 255, 200, 100, 50, 255];
        let original = source.clone();
        let redacted = permit
            .redact_active_screenshot_bgra_isolated(
                &source,
                2,
                1,
                8,
                &privacy_media::SensitiveScanOutcome::Sensitive(vec![
                    privacy_media::SensitiveRect {
                        x: 1,
                        y: 0,
                        width: 1,
                        height: 1,
                    },
                ]),
                true,
            )
            .unwrap();
        assert_eq!(source, original);
        assert_eq!(&redacted[0..4], &[200, 100, 50, 255]);
        assert_eq!(&redacted[4..8], &[0, 0, 0, 255]);

        // Encode a 2x1 PNG and verify PNG blackout + strict fail-closed path.
        let img =
            image::RgbaImage::from_raw(2, 1, vec![50, 100, 200, 255, 50, 100, 200, 255]).unwrap();
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let mut output = desk_agent_protocol::ScreenCaptureOutput {
            frame_observation: None,
            display: "disp-0".into(),
            format: desk_agent_protocol::ImageFormat::Png,
            width: 2,
            height: 1,
            dpi_x: 96,
            dpi_y: 96,
            window: None,
            window_geometry: None,
            image: png,
            truncated: false,
        };

        // Clean is a no-op.
        let before_clean = output.image.clone();
        permit
            .apply_active_screenshot_blackout(
                &mut output,
                &privacy_media::SensitiveScanOutcome::Clean,
                true,
            )
            .unwrap();
        assert_eq!(output.image, before_clean);

        // EnumerationUnavailable fails closed when strict_blackout=true.
        assert_eq!(
            permit
                .apply_active_screenshot_blackout(
                    &mut output,
                    &privacy_media::SensitiveScanOutcome::EnumerationUnavailable,
                    true,
                )
                .unwrap_err()
                .kind,
            AgentErrorKind::PermissionDenied
        );

        // Sensitive rect blacks out only the requested pixel in the PNG output.
        permit
            .apply_active_screenshot_blackout(
                &mut output,
                &privacy_media::SensitiveScanOutcome::Sensitive(vec![
                    privacy_media::SensitiveRect {
                        x: 1,
                        y: 0,
                        width: 1,
                        height: 1,
                    },
                ]),
                true,
            )
            .unwrap();
        let decoded = image::load_from_memory(&output.image).unwrap().to_rgba8();
        assert_eq!(decoded.get_pixel(0, 0).0, [50, 100, 200, 255]);
        assert_eq!(decoded.get_pixel(1, 0).0, [0, 0, 0, 255]);
    }

    #[test]
    fn screen_capture_gate_rejects_concurrency_and_bounded_frequency() {
        let now = StdInstant::now();
        let mut gate = ScreenCaptureGateState::default();
        admit_screen_capture(&mut gate, now).unwrap();
        assert_eq!(
            admit_screen_capture(&mut gate, now).unwrap_err().kind,
            AgentErrorKind::HostAtCapacity
        );
        gate.in_flight = false;
        assert_eq!(
            admit_screen_capture(&mut gate, now + StdDuration::from_secs(1))
                .unwrap_err()
                .kind,
            AgentErrorKind::HostAtCapacity
        );
        admit_screen_capture(&mut gate, now + SCREEN_CAPTURE_MIN_INTERVAL).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn screen_capture_blocks_windows_credential_and_password_manager_surfaces() {
        for path in [
            r"C:\Windows\System32\consent.exe",
            r"C:\Windows\SystemApps\CredentialUIBroker.exe",
            r"C:\Program Files\Bitwarden\Bitwarden.exe",
            r"C:\Tools\KeePassXC.exe",
        ] {
            assert!(screen_capture_application_blocked(path), "{path}");
        }
        assert!(!screen_capture_application_blocked(
            r"C:\Windows\System32\notepad.exe"
        ));
        assert!(screen_capture_application_blocked(""));
    }

    #[cfg(not(windows))]
    #[test]
    fn screen_capture_blocks_unix_password_manager_surfaces() {
        for path in [
            "/Applications/1Password.app/Contents/MacOS/1Password",
            "/Applications/Bitwarden.app/Contents/MacOS/bitwarden",
            "/usr/bin/keepassxc",
        ] {
            assert!(screen_capture_application_blocked(path), "{path}");
        }
        assert!(!screen_capture_application_blocked("/usr/bin/gedit"));
        assert!(screen_capture_application_blocked(""));
    }

    #[test]
    fn screen_capture_readiness_is_independent_of_display_selection() {
        let (ready, reason) = screen_capture_readiness(true, true, true, None, true);
        assert!(ready);
        assert_eq!(reason, None);
        for (observe, supported, session, allow, expected) in [
            (
                false,
                true,
                true,
                true,
                ComputerUseReadinessReason::DisabledByLocalCeiling,
            ),
            (
                true,
                true,
                true,
                false,
                ComputerUseReadinessReason::DisabledByLocalCeiling,
            ),
            (
                true,
                false,
                true,
                true,
                ComputerUseReadinessReason::UnsupportedPlatform,
            ),
            (
                true,
                true,
                false,
                true,
                ComputerUseReadinessReason::NoInteractiveSession,
            ),
        ] {
            assert_eq!(
                screen_capture_readiness(observe, supported, session, None, allow),
                (false, Some(expected))
            );
        }
    }

    /// An input-desktop change (UAC, lock, return to Default) asks for a
    /// readiness refresh; a burst coalesces into one.
    #[tokio::test]
    async fn a_readiness_change_request_wakes_the_refresh_once() {
        let broker = ComputerUseBroker::new();
        broker.notify_readiness_change();
        broker.notify_readiness_change();
        tokio::time::timeout(
            std::time::Duration::from_millis(200),
            broker.wait_for_readiness_change(),
        )
        .await
        .expect("a request made before the wait still wakes the refresh");
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(50),
                broker.wait_for_readiness_change(),
            )
            .await
            .is_err(),
            "a burst of requests wakes the refresh only once"
        );
    }

    #[test]
    fn screen_capture_window_does_not_require_display_but_rejects_mixed_targets() {
        let mut params = ScreenCaptureParams {
            display: None,
            window: Some(ObjectRef {
                token: "window".into(),
                snapshot_id: "snapshot".into(),
                object_kind: ObjectKind::Window,
            }),
        };
        validate_screen_selection(&params, "").unwrap();
        validate_screen_selection(&params, r"\\.\DISPLAY1").unwrap();
        let broker = Arc::new(ComputerUseBroker::new());
        assert!(
            broker.acquire_screen_capture_permit(&params, "").is_err(),
            "an invented window reference must still be rejected"
        );
        params.display = Some(r"\\.\DISPLAY1".into());
        assert_eq!(
            validate_screen_selection(&params, r"\\.\DISPLAY1")
                .unwrap_err()
                .kind,
            AgentErrorKind::InvalidInput
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires background Calculator, Accessibility and Screen Recording permissions"]
    fn live_background_application_catalog_selection_and_window_scope() {
        let calculator = super::super::macos_accessibility_observer::running_applications()
            .unwrap()
            .into_iter()
            .find(|app| app.image_path.ends_with("/Calculator"))
            .unwrap();
        let observed = observe_interactive_desktop().unwrap();
        assert_ne!(
            observed.foreground_application.unwrap().process_id,
            calculator.process_id
        );
        let ceiling = ComputerUseSettings {
            enabled: true,
            observe: true,
            generic_semantic_ui: true,
            allowed_application_paths: vec![calculator.image_path.clone()],
            ..Default::default()
        };
        let broker = Arc::new(ComputerUseBroker::new());
        let session = broker
            .inspect_desktop_session(
                &DesktopSessionInspectParams {
                    include_active_application: true,
                },
                &ceiling,
            )
            .unwrap();
        let mut params = UiInspectParams {
            retirement_candidates: vec![],
            wait: None,
            allow_unfiltered: true,
            overview: false,
            focused_only: false,
            query: None,
            element_only: false,
            scope: Default::default(),
            root: Some(session.session),
            max_depth: 16,
            max_nodes: 300,
            max_bytes: 262144,
        };
        let catalog = broker.inspect_desktop_ui(&params, &ceiling).unwrap();
        assert_eq!(catalog.nodes.len(), 1);
        assert_eq!(catalog.nodes[0].role, "application");
        assert_eq!(
            catalog.nodes[0].object_ref.object_kind,
            ObjectKind::Application
        );
        assert!(catalog.nodes[0].supported_actions.is_empty());
        assert!(catalog.owner_selectable_windows.is_empty());
        let app = catalog.nodes[0].object_ref.clone();
        broker.note_external_input();
        params.root = Some(app.clone());
        let tree = broker.inspect_desktop_ui(&params, &ceiling).unwrap();
        assert!(!tree.nodes.is_empty());
        assert!(!tree.owner_selectable_windows.is_empty());
        let window = tree.owner_selectable_windows[0].object_ref.clone();
        params.root = Some(window.clone());
        let window_tree = broker.inspect_desktop_ui(&params, &ceiling).unwrap();
        assert!(window_tree.nodes[0].role.starts_with("AXWindow"));
        assert_eq!(window_tree.nodes[0].parent_index, None);
        let display = window_tree
            .nodes
            .iter()
            .find(|node| node.role == "AXStaticText" && node.value.is_some())
            .unwrap();
        let mut precise = params.clone();
        precise.root = Some(display.object_ref.clone());
        precise.element_only = true;
        precise.max_nodes = 1;
        let result = broker.inspect_desktop_ui(&precise, &ceiling).unwrap();
        assert_eq!(result.nodes.len(), 1);
        assert!(!result.truncated);
        assert_eq!(result.nodes[0].value, display.value);
        let target = display.object_ref.token.as_str();
        for root in [None, Some(app.clone()), Some(window.clone())] {
            precise.root = root;
            precise.allow_unfiltered = false;
            precise.query =
                Some(serde_json::from_value(serde_json::json!({"element_id":target})).unwrap());
            let exact = broker.inspect_desktop_ui(&precise, &ceiling).unwrap();
            assert_eq!(exact.nodes.len(), 1);
            assert!(!exact.truncated);
            let node = &exact.nodes[0];
            assert_eq!(node.object_ref.token, target);
            assert_eq!(node.parent_index, None);
            assert_eq!(node.value, display.value);
            precise.query.as_mut().unwrap().roles = vec!["button".into()];
            let filtered = broker.inspect_desktop_ui(&precise, &ceiling).unwrap();
            assert!(filtered.nodes.is_empty());
            assert!(!filtered.truncated);
        }
        let settings = desk_signal_facade::model::desk_settings::DeskSettings {
            video_device_name: core_graphics::display::CGDisplay::main().id.to_string(),
            ..Default::default()
        };
        let capture_params = ScreenCaptureParams {
            window: Some(window.clone()),
            display: None,
        };
        let permit = broker
            .acquire_screen_capture_permit(&capture_params, &settings.video_device_name)
            .unwrap();
        let shot = super::super::collectors::screen_capture::collect(
            &capture_params,
            &settings,
            permit.window_target(),
        )
        .unwrap();
        permit.validate_window_after_capture().unwrap();
        assert_eq!(shot.window, Some(window));
        assert_eq!(&shot.image[..4], &[0x89, b'P', b'N', b'G']);
        drop(permit);
        let restricted = ComputerUseSettings {
            allowed_application_paths: vec!["/no-such-application".into()],
            ..ceiling.clone()
        };
        params.root = Some(app.clone());
        assert_eq!(
            broker
                .inspect_desktop_ui(&params, &restricted)
                .unwrap_err()
                .kind,
            AgentErrorKind::PermissionDenied
        );
        if let ResolvedObject::Application {
            process_started_at, ..
        } = &mut broker
            .objects
            .lock()
            .unwrap()
            .get_mut(&reference_storage_key(&app.token, &app.snapshot_id))
            .unwrap()
            .resolved
        {
            *process_started_at = Some(0);
        }
        assert!(broker.inspect_desktop_ui(&params, &ceiling).is_err());
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    #[ignore = "requires a non-sensitive foreground application on an interactive desktop"]
    fn live_screen_safety_accepts_a_non_sensitive_foreground_application() {
        ensure_screen_capture_safe().expect("foreground screen safety gate");
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires the requested non-sensitive application in the foreground"]
    fn live_windows_foreground_safety_and_screen_capture() {
        let expected = std::env::var("LAD_SCREEN_SAFETY_TEST_PROCESS_ID")
            .unwrap()
            .parse::<u32>()
            .unwrap();
        let observed = observe_interactive_desktop()
            .unwrap()
            .foreground_application
            .unwrap();
        assert_eq!(
            observed.process_id, expected,
            "unexpected foreground fixture"
        );
        let params = ScreenCaptureParams::default();
        let settings = super::super::collectors::screen_capture::display::resolve(
            &desk_signal_facade::model::desk_settings::DeskSettings::default(),
            &params,
        )
        .unwrap();
        let broker = Arc::new(ComputerUseBroker::new());
        let permit = broker
            .acquire_screen_capture_permit(&params, &settings.video_device_name)
            .expect("complete screenshot safety gate");
        let output = super::super::collectors::screen_capture::collect(
            &params,
            &settings,
            permit.window_target(),
        )
        .unwrap();
        permit.validate_window_after_capture().unwrap();
        assert!(output.width > 0 && output.height > 0);
        assert_eq!(&output.image[..4], &[0x89, b'P', b'N', b'G']);
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires the current macOS session to be locked with loginwindow in the foreground"]
    fn live_screen_safety_rejects_macos_loginwindow() {
        let error = ensure_screen_capture_safe()
            .expect_err("the macOS loginwindow must be blocked from screen capture");
        assert_eq!(error.kind, AgentErrorKind::PermissionDenied);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires an allowlisted foreground Windows fixture"]
    fn interactive_uia_observation_is_bounded_and_redacts_protected_controls() {
        let image_path = std::env::var("LAD_COMPUTER_USE_TEST_APP")
            .expect("LAD_COMPUTER_USE_TEST_APP must name the foreground fixture executable");
        let ceiling = ComputerUseSettings {
            enabled: true,
            observe: true,
            allowed_application_paths: vec![image_path],
            ..Default::default()
        };
        let broker = ComputerUseBroker::new();
        let desktop = broker
            .inspect_desktop_session(
                &DesktopSessionInspectParams {
                    include_active_application: true,
                },
                &ceiling,
            )
            .unwrap();
        let application = desktop
            .active_application
            .expect("the allowlisted fixture must be the foreground application");
        let output = broker
            .inspect_desktop_ui(
                &UiInspectParams {
                    retirement_candidates: vec![],
                    wait: None,
                    allow_unfiltered: true,
                    overview: false,
                    focused_only: false,
                    query: None,
                    element_only: false,
                    scope: Default::default(),
                    root: Some(application),
                    max_depth: 8,
                    max_nodes: 256,
                    max_bytes: 1024 * 1024,
                },
                &ceiling,
            )
            .unwrap();
        assert!(!output.nodes.is_empty());
        assert!(output.nodes.len() <= 256);
        assert!(
            serde_json::to_vec(&output).unwrap().len() <= 1024 * 1024,
            "encoded output must remain inside the caller byte ceiling"
        );
        assert!(output.nodes.iter().all(|node| {
            node.object_ref.object_kind == ObjectKind::UiElement
                && (!node.is_protected || (node.name.is_none() && node.value.is_none()))
        }));
        assert!(
            output.nodes.iter().any(|node| node.is_protected),
            "fixture must expose at least one protected control to prove redaction"
        );
    }

    #[test]
    fn screen_capture_blocklist_covers_macos_credential_and_lock_agents() {
        for path in [
            "/System/Library/CoreServices/loginwindow.app/Contents/MacOS/loginwindow",
            "/System/Library/Frameworks/SecurityInterface.framework/Versions/A/XPCServices/SecurityAgent.xpc/Contents/MacOS/SecurityAgent",
            "/System/Library/CoreServices/ScreenSaverEngine.app/Contents/MacOS/ScreenSaverEngine",
            "/System/Library/Frameworks/LocalAuthentication.framework/Support/coreautha.bundle/Contents/MacOS/coreautha",
            "SecurityAgent",
            "coreautha",
        ] {
            assert!(
                screen_capture_application_blocked(path),
                "expected {path} to be blocked"
            );
        }
        assert!(!screen_capture_application_blocked(
            "/System/Library/CoreServices/UserNotificationCenter.app/Contents/MacOS/UserNotificationCenter"
        ));
    }

    #[test]
    fn scoped_window_ids_isolate_refs_reject_cross_window_use_and_prune_on_disappearance() {
        let broker = ComputerUseBroker::new();
        let pid = std::process::id();
        let exe = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let incarnation = format!("1:{}", broker.current_incarnation_nonce());
        let app_win1 = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                &incarnation,
                ObjectKind::Application,
                ResolvedObject::Application {
                    window_handle: 0,
                    scoped_window_id: Some(101),
                    process_id: pid,
                    image_path: exe.clone(),
                    process_started_at: Some(1),
                },
            )
            .unwrap();
        let app_win2 = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                &incarnation,
                ObjectKind::Application,
                ResolvedObject::Application {
                    window_handle: 0,
                    scoped_window_id: Some(202),
                    process_id: pid,
                    image_path: exe.clone(),
                    process_started_at: Some(1),
                },
            )
            .unwrap();
        let regular_app = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                &incarnation,
                ObjectKind::Application,
                ResolvedObject::Application {
                    window_handle: 0,
                    scoped_window_id: None,
                    process_id: pid,
                    image_path: exe.clone(),
                    process_started_at: Some(1),
                },
            )
            .unwrap();
        assert_ne!(app_win1.token, app_win2.token);
        assert_ne!(app_win1.token, regular_app.token);

        let elem_win2 = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                &incarnation,
                ObjectKind::UiElement,
                ResolvedObject::UiElement {
                    process_id: pid,
                    scoped_window_id: Some(202),
                    image_path: exe.clone(),
                    fingerprint: "btn".into(),
                },
            )
            .unwrap();
        let err = broker
            .require_ui_application(&elem_win2, &app_win1)
            .unwrap_err();
        assert_eq!(err.kind, AgentErrorKind::PermissionDenied);
        assert!(err.message.contains("does not belong"));

        // Prune disappeared window 101 while keeping window 202 and unscoped regular app.
        let mut live = std::collections::HashSet::new();
        live.insert((pid, 202));
        broker.prune_disappeared_scoped_windows(&live);
        assert!(broker.resolve_ref(&app_win1).is_err());
        assert!(broker.resolve_ref(&app_win2).is_ok());
        assert!(broker.resolve_ref(&elem_win2).is_ok());
        assert!(broker.resolve_ref(&regular_app).is_ok());
        assert!(broker.resolve_ui_identity(&elem_win2.token).is_ok());

        live.clear();
        broker.prune_disappeared_scoped_windows(&live);
        assert!(broker.resolve_ref(&app_win2).is_err());
        assert!(broker.resolve_ref(&elem_win2).is_err());
        assert!(broker.resolve_ui_identity(&elem_win2.token).is_err());
        assert!(broker.resolve_ref(&regular_app).is_ok());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn background_input_rejects_scoped_windows_for_same_pid() {
        let broker = ComputerUseBroker::new();
        let exe = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let pid = std::process::id();
        let incarnation = format!("1:{}", broker.current_incarnation_nonce());
        let app = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                &incarnation,
                ObjectKind::Application,
                ResolvedObject::Application {
                    window_handle: 0,
                    scoped_window_id: Some(777),
                    process_id: pid,
                    image_path: exe.clone(),
                    process_started_at: Some(1),
                },
            )
            .unwrap();
        let win = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                &incarnation,
                ObjectKind::Window,
                ResolvedObject::Window {
                    process_id: pid,
                    scoped_window_id: Some(777),
                    image_path: exe,
                    fingerprint: "win".into(),
                },
            )
            .unwrap();
        let ceiling = ComputerUseSettings {
            enabled: true,
            generic_semantic_ui: true,
            ..Default::default()
        };
        let input = desk_agent_protocol::background_input::BackgroundInputAction::TypeText {
            text: "hi".into(),
        };
        let err = broker
            .preflight_background_input(&win, &app, &input, None, &ceiling)
            .unwrap_err();
        assert_eq!(err.kind, AgentErrorKind::UnsupportedCapability);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn raw_input_observation_mints_only_on_matching_epoch_evicts_at_cap_and_rejects_mismatch() {
        use desk_agent_protocol::computer_use::{
            RawInputMouseButton, RawInputScreenContext, RawInputStep,
        };
        use desk_diagnose_core::ai_agent::MACOS_RAW_INPUT_ADAPTER_VERSION;

        let broker = ComputerUseBroker::new();
        broker.update_active_session_incarnation(Some("501:nonce".into()));
        let mut out = desk_agent_protocol::ScreenCaptureOutput {
            frame_observation: None,
            display: super::super::collectors::screen_capture::display::reference("1"),
            format: desk_agent_protocol::ImageFormat::Png,
            width: 1440,
            height: 900,
            dpi_x: 96,
            dpi_y: 96,
            window: None,
            window_geometry: None,
            image: vec![1, 2, 3],
            truncated: false,
        };

        // Changed epoch mid-capture skips minting.
        let stale_epoch = broker.human_input_epoch();
        broker.note_external_input();
        broker.record_raw_input_observation(stale_epoch, &mut out);
        assert!(out.frame_observation.is_none());

        // Matching epoch mints valid observation_id.
        let valid_epoch = broker.human_input_epoch();
        broker.record_raw_input_observation(valid_epoch, &mut out);
        let obs_id = out
            .frame_observation
            .as_ref()
            .expect("minted observation")
            .observation_id
            .clone();
        let screen = RawInputScreenContext {
            display: out.display.clone(),
            width: 1440,
            height: 900,
            dpi_x: 96,
            dpi_y: 96,
        };
        assert!(
            broker
                .verify_raw_input_observation(&obs_id, &screen)
                .is_ok()
        );

        // Geometry mismatch fails closed.
        let mut bad_screen = screen.clone();
        bad_screen.width = 1280;
        assert!(
            broker
                .verify_raw_input_observation(&obs_id, &bad_screen)
                .is_err()
        );

        // Human input invalidates observation.
        broker.note_browser_input();
        assert!(
            broker
                .verify_raw_input_observation(&obs_id, &screen)
                .is_err()
        );

        // Bounded at MAX_RAW_INPUT_OBSERVATIONS.
        for _ in 0..(MAX_RAW_INPUT_OBSERVATIONS + 5) {
            let mut next = out.clone();
            next.frame_observation = None;
            broker.record_raw_input_observation(broker.human_input_epoch(), &mut next);
        }
        assert_eq!(
            broker.raw_input_observations.lock().unwrap().len(),
            MAX_RAW_INPUT_OBSERVATIONS
        );

        // Preflight rejects mismatched adapter OS or version before monitor/AX checks.
        let app = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                "501:nonce",
                ObjectKind::Application,
                ResolvedObject::Application {
                    window_handle: 0,
                    scoped_window_id: None,
                    process_id: std::process::id(),
                    image_path: std::env::current_exe()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                    process_started_at: Some(1),
                },
            )
            .unwrap();
        let ceiling = ComputerUseSettings {
            enabled: true,
            observe: true,
            raw_input_fallback: true,
            ..Default::default()
        };
        let raw_action = RawInputAction {
            screen: screen.clone(),
            observation_id: Some("obs".into()),
            step: RawInputStep::Click {
                x: 10,
                y: 20,
                button: RawInputMouseButton::Primary,
            },
        };
        let wrong_os_adapter = ComputerUseAdapterRef {
            kind: ComputerUseAdapterKind::WindowsRawInput,
            version: MACOS_RAW_INPUT_ADAPTER_VERSION.into(),
        };
        assert_eq!(
            broker
                .preflight_raw_input(&app, &raw_action, &wrong_os_adapter, &ceiling, "1")
                .unwrap_err()
                .kind,
            AgentErrorKind::UnsupportedCapability
        );
        let wrong_ver_adapter = ComputerUseAdapterRef {
            kind: ComputerUseAdapterKind::MacosRawInput,
            version: "wrong-version".into(),
        };
        assert_eq!(
            broker
                .preflight_raw_input(&app, &raw_action, &wrong_ver_adapter, &ceiling, "1")
                .unwrap_err()
                .kind,
            AgentErrorKind::UnsupportedCapability
        );
    }

    #[test]
    fn compact_tree_roles_and_whole_field_queries_match_native_controls() {
        use desk_diagnose_core::search_matcher::SearchMatcher;
        for (native, display) in [
            ("AXStaticText", "StaticText"),
            ("AXButton", "Button"),
            ("AXTextField", "TextField"),
            ("AXTextField/AXSearchField", "SearchField"),
            ("AXRadioButton/AXSegment", "RadioButton"),
        ] {
            assert!(ui_role_matches(native, display), "{native} => {display}");
        }
        let matches = |q: &str, regex, case, label: &str| {
            SearchMatcher::build(q, regex, case)
                .unwrap()
                .ui_fields(Some(label), None, "AXButton")
        };
        assert!(matches(r"^(A\.B|确认)$", true, false, "a.b"));
        assert!(matches(r"^(A\.B|确认)$", true, true, "确认"));
        for other in ["a.b", "A0B", "确认全部", "请确认"] {
            assert!(!matches(r"^(A\.B|确认)$", true, true, other));
        }
        assert!(!matches("^A$", false, false, "A"));
        assert!(matches("^A$", false, false, "text ^A$ here"));
    }

    #[test]
    fn roles_query_matches_or_within_roles_and_requires_and_with_queries() {
        use desk_agent_protocol::computer_use::UiInspectQuery;
        assert!(ui_role_matches("AXButton", "Button"));
        assert!(ui_role_matches("AXWindow/Sheet", "sheet"));
        assert!(!ui_role_matches("AXStaticText", "Button"));
        assert!(
            desk_diagnose_core::search_matcher::SearchMatcher::build("window", true, false)
                .unwrap()
                .ui_fields(None, None, "AXWindow")
        );
        assert!(
            desk_diagnose_core::search_matcher::SearchMatcher::build("窗口", true, false)
                .unwrap()
                .ui_fields(None, None, "AXWindow")
        );

        let node = CollectedUiNode {
            ancestors: Vec::new(),
            location: Default::default(),
            window_fingerprint: None,
            is_collection: false,
            collapsed_children: 0,
            native_id: Some("save-btn".into()),
            parent_index: None,
            role: "AXButton".into(),
            name: Some("Save".into()),
            value: None,
            is_protected: false,
            toggle_state: None,
            range: None,
            expansion: None,
            focused: None,
            selected: None,
            text_selection: None,
            editable: None,
            enabled: desk_agent_protocol::computer_use::UiEnabledState::Enabled,
            supported_actions: vec![],
            ancestor_path: vec![],
            fingerprint: "btn".into(),
        };
        let query = UiInspectQuery {
            roles: vec!["MenuItem".into(), "Button".into()],
            query: Some("Save".into()),
            regex: true,
            case_sensitive: false,
            element_id: None,
        };
        assert!(ui_query_matches(
            &query.query.as_deref().map(|s| std::sync::Arc::new(
                desk_diagnose_core::search_matcher::SearchMatcher::build(
                    s,
                    query.regex,
                    query.case_sensitive
                )
                .unwrap()
            )),
            Some(&query),
            &node
        ));
        let wrong_text = UiInspectQuery {
            query: Some("Cancel".into()),
            ..query
        };
        assert!(!ui_query_matches(
            &wrong_text.query.as_deref().map(|s| std::sync::Arc::new(
                desk_diagnose_core::search_matcher::SearchMatcher::build(
                    s,
                    wrong_text.regex,
                    wrong_text.case_sensitive
                )
                .unwrap()
            )),
            Some(&wrong_text),
            &node
        ));
    }

    #[test]
    fn batch_preflight_rejects_empty_and_caches_epoch_checks() {
        let broker = ComputerUseBroker::new();
        let ceiling = ComputerUseSettings {
            generic_semantic_ui: true,
            ..enabled()
        };
        let empty_err = broker
            .preflight_application_batch(&[], &ceiling)
            .unwrap_err();
        assert!(empty_err.contains("cannot be empty"));

        let elem_ref = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                "1:nonce",
                ObjectKind::UiElement,
                ResolvedObject::UiElement {
                    process_id: 100,
                    scoped_window_id: Some(7),
                    image_path: "/System/Applications/Numbers.app".into(),
                    fingerprint: "elem-1".into(),
                },
            )
            .unwrap();
        let app_ref = broker
            .issue_ref(
                &broker.next_snapshot_id(),
                "1:nonce",
                ObjectKind::Application,
                ResolvedObject::Application {
                    window_handle: 7,
                    scoped_window_id: Some(7),
                    process_id: 100,
                    image_path: "/System/Applications/Numbers.app".into(),
                    process_started_at: Some(42),
                },
            )
            .unwrap();
        let mut cache = BatchPreflightCache::default();
        cache.app_starts.insert(
            (100, Some(7), "/System/Applications/Numbers.app".into()),
            Some(42),
        );
        assert!(
            broker
                .require_ui_application_verified(&elem_ref, &app_ref, Some(&mut cache))
                .is_ok()
        );
        cache.app_starts.insert(
            (100, Some(7), "/System/Applications/Numbers.app".into()),
            Some(99),
        );
        assert_eq!(
            broker
                .require_ui_application_verified(&elem_ref, &app_ref, Some(&mut cache))
                .unwrap_err()
                .kind,
            AgentErrorKind::PermissionDenied
        );
    }

    #[test]
    fn fold_ui_collections_preserves_nested_and_observer_collapsed_counts() {
        let mut tree = CollectedUiTree {
            application_state: None,
            focus_node: None,
            visited: 0,
            read_bytes: 0,
            nodes: vec![
                CollectedUiNode {
                    ancestors: Vec::new(),
                    location: Default::default(),
                    window_fingerprint: None,
                    is_collection: false,
                    collapsed_children: 0,
                    native_id: None,
                    parent_index: None,
                    role: "AXWindow".into(),
                    name: Some("Sheet".into()),
                    value: None,
                    is_protected: false,
                    toggle_state: None,
                    range: None,
                    expansion: None,
                    focused: None,
                    selected: None,
                    text_selection: None,
                    editable: None,
                    enabled: desk_agent_protocol::computer_use::UiEnabledState::Enabled,
                    supported_actions: vec![],
                    ancestor_path: vec![],
                    fingerprint: "win".into(),
                },
                CollectedUiNode {
                    ancestors: Vec::new(),
                    location: Default::default(),
                    window_fingerprint: None,
                    is_collection: true,
                    collapsed_children: 5,
                    native_id: None,
                    parent_index: Some(0),
                    role: "AXTable".into(),
                    name: Some("Grid".into()),
                    value: None,
                    is_protected: false,
                    toggle_state: None,
                    range: None,
                    expansion: None,
                    focused: None,
                    selected: None,
                    text_selection: None,
                    editable: None,
                    enabled: desk_agent_protocol::computer_use::UiEnabledState::Enabled,
                    supported_actions: vec![],
                    ancestor_path: vec![],
                    fingerprint: "table".into(),
                },
                CollectedUiNode {
                    ancestors: Vec::new(),
                    location: Default::default(),
                    window_fingerprint: None,
                    is_collection: true,
                    collapsed_children: 3,
                    native_id: None,
                    parent_index: Some(1),
                    role: "AXOutline".into(),
                    name: None,
                    value: None,
                    is_protected: false,
                    toggle_state: None,
                    range: None,
                    expansion: None,
                    focused: None,
                    selected: None,
                    text_selection: None,
                    editable: None,
                    enabled: desk_agent_protocol::computer_use::UiEnabledState::Enabled,
                    supported_actions: vec![],
                    ancestor_path: vec![],
                    fingerprint: "nested".into(),
                },
            ],
            truncated: false,
        };
        let folded = fold_ui_collections(&mut tree);
        assert_eq!(tree.nodes.len(), 2);
        assert_eq!(folded.get("table"), Some(&4));
        assert_eq!(
            tree.nodes[1]
                .collapsed_children
                .saturating_add(folded["table"]),
            9
        );
    }

    #[test]
    fn ui_budget_charges_the_typed_envelope_and_whole_nodes_with_window_selectors() {
        let shared_window = ObjectRef {
            token: "window-token-long-opaque-identifier-0123456789abcdef".into(),
            snapshot_id: "snapshot-long-identifier-0123456789abcdef".into(),
            object_kind: ObjectKind::Window,
        };
        let mut output = UiInspectOutput {
            retirements: vec![],
            application_token: Some("app-token".into()),
            wait: None,
            adapter: ComputerUseAdapterRef {
                kind: ComputerUseAdapterKind::MacosAccessibility,
                version: "1".into(),
            },
            nodes: Vec::new(),
            application_state: None,
            focus_node: None,
            context_ancestors: Vec::new(),
            context_edges: Vec::new(),
            owner_selectable_windows: Vec::new(),
            truncated: false,
        };
        let maximum = desk_diagnose_core::conversation_attachment::MAX_UI_JSON_BYTES;
        let mut remaining = maximum - inspect_output_serialized_len(&output).unwrap();
        let mut omitted = None;
        for idx in 0..500u32 {
            let elem_token = format!("element-token-long-opaque-{idx:04}-0123456789abcdef");
            let projection = UiNodeProjection {
                location: desk_agent_protocol::computer_use::UiNodeLocation {
                    status: desk_agent_protocol::computer_use::UiLocationStatus::Available,
                    window: Some(shared_window.clone()),
                    bounds: Some(desk_agent_protocol::computer_use::UiNodeBounds {
                        x: (idx % 8) * 120,
                        y: (idx / 8) * 28,
                        width: 110,
                        height: 24,
                    }),
                },
                application_state: None,
                collapsed_children: 0,
                ancestor_path: Vec::new(),
                native_id: None,
                object_ref: ObjectRef {
                    token: elem_token,
                    snapshot_id: "snapshot-long-identifier-0123456789abcdef".into(),
                    object_kind: ObjectKind::UiElement,
                },
                parent_index: (idx > 0).then_some(0),
                role: "AXButton".into(),
                name: Some(format!("保存 \"Action {idx}\"\n")),
                value: None,
                is_protected: false,
                enabled: {
                    use desk_agent_protocol::computer_use::UiEnabledState::*;
                    [Enabled, Disabled, Unsupported, Unknown][idx as usize % 4]
                },
                toggle_state: None,
                range: None,
                expansion: None,
                focused: None,
                selected: None,
                text_selection: None,
                editable: None,
                supported_actions: Vec::new(),
            };
            let window = idx.is_multiple_of(5).then(|| UiWindowProjection {
                object_ref: shared_window.clone(),
                title: projection.name.clone(),
            });
            if !push_observed_node(
                &mut output,
                &mut remaining,
                projection.clone(),
                window.clone(),
            )
            .unwrap()
            {
                omitted = Some((projection, window));
                break;
            }
        }
        let (last, window) = omitted.unwrap();
        assert!(output.nodes.len() > 80);
        assert_eq!(
            output.owner_selectable_windows.len(),
            output.nodes.len().div_ceil(5)
        );
        let plain = inspect_output_serialized_len(&output).unwrap();
        assert_eq!(plain + remaining, maximum);
        assert!(plain > 32 * 1024);
        let typed =
            OperationOutput::ReadContext(ReadContextOutput::DesktopUiInspect(output.clone()));
        desk_diagnose_core::conversation_attachment::source::validate_output(&typed).unwrap();
        let mut needed = encoded_ui_len(&last).unwrap() + 1;
        if let Some(window) = &window {
            needed += encoded_ui_len(window).unwrap() + 1;
        }
        assert!(needed > remaining);
        let mut short = needed - 1;
        assert!(
            !push_observed_node(&mut output, &mut short, last.clone(), window.clone()).unwrap()
        );
        assert_eq!(inspect_output_serialized_len(&output).unwrap(), plain);
        let mut exact = needed;
        assert!(push_observed_node(&mut output, &mut exact, last, window).unwrap());
        assert_eq!(exact, 0);
        assert_eq!(
            inspect_output_serialized_len(&output).unwrap(),
            plain + needed
        );
        let typed = OperationOutput::ReadContext(ReadContextOutput::DesktopUiInspect(output));
        assert!(
            desk_diagnose_core::conversation_attachment::source::validate_output(&typed).is_err()
        );
    }
}
