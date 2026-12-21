//! Worker-side [`DeviceAgent`] implementation.
//!
//! Runs inside the user session (WinSta0) where the read collectors and
//! the authoritative capture frame live. The daemon two-phase-parses and
//! authorizes the request, then ships a typed
//! `ServiceToWorker::InvokeAgentCapability` carrying a fully server-stamped
//! [`AgentEnvelope`]; the worker dispatches it here and replies via
//! `WorkerToService::AgentCapabilityCompleted`.
//!
//! Each supported read kind dispatches to a collector in [`collectors`]. A collector
//! that cannot run on the host (no Docker, no session context, unsupported
//! platform) returns a structured `AgentError` so the path degrades gracefully
//! instead of failing the transport.

pub(crate) mod application_batch;
pub(crate) mod application_launch;
pub mod audit_sink;
pub mod browser_extension_bridge;
pub mod collectors;
pub mod computer_use_broker;
pub mod computer_use_writer;
pub(crate) mod document_conversion;
pub mod eval;
pub mod file_reference_store;
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
pub(crate) mod input_monitor_control;
#[cfg(target_os = "linux")]
pub(crate) mod linux_desktop;
#[cfg(any(target_os = "macos", all(test, unix)))]
mod privacy_wait;
pub(crate) mod ui_readback;
#[cfg(target_os = "linux")]
pub use linux_desktop::local_control::{
    InputControlCancellation, InputControlReport, NativeInputControlClient,
    run_cli as run_linux_input_control_cli,
};
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub mod docx_file;
#[cfg(target_os = "macos")]
pub mod macos_accessibility_observer;
#[cfg(target_os = "macos")]
pub mod macos_background_input;
#[cfg(target_os = "macos")]
pub mod macos_input_ownership;
#[cfg(target_os = "macos")]
pub mod macos_iwork_adapter;
#[cfg(target_os = "macos")]
pub mod macos_raw_input;
pub(crate) mod native_ui_identity;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub mod office_files;
pub mod outlook_new_handoff;
pub mod spreadsheet_file;
pub(crate) mod staged_payload_store;
pub mod terminal_reference_store;
#[cfg(windows)]
pub mod windows_input_ownership;
#[cfg(windows)]
pub mod windows_raw_input;
#[cfg(windows)]
pub mod windows_uia_observer;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub mod xlsx_file;

/// Minimum lifetime for an edge-issued object that may cross a model-driven
/// permission round trip. A five-minute token can expire while a reasoning
/// model requests a grant and the server resumes the approved turn. Keeping
/// the object for thirty minutes does not relax identity or revision checks:
/// every call still resolves the opaque token in this worker and revalidates
/// the exact filesystem/browser object before use.
pub(super) const PERMISSION_FLOW_TTL_SECONDS: i64 = 30 * 60;

/// Return a fresh short-lived lease for a browser connection whose stable
/// identity is owned by the worker. The connection token and snapshot remain
/// unchanged, so reconnecting the adapter still invalidates every prior lease.
pub(super) fn renew_browser_surface_ref(
    surface: &desk_agent_protocol::computer_use::ObjectRef,
) -> desk_agent_protocol::computer_use::ObjectRef {
    let mut renewed = surface.clone();
    renewed.expires_at = desk_utils::datetime::rfc3339(
        jiff::Timestamp::now() + jiff::SignedDuration::from_secs(PERMISSION_FLOW_TTL_SECONDS),
    );
    renewed
}

/// Compare only the worker-issued browser connection identity. Lease expiry is
/// checked separately so readiness heartbeats may refresh it without weakening
/// the token/snapshot fence across adapter reconnects.
pub(super) fn same_browser_surface_identity(
    left: &desk_agent_protocol::computer_use::ObjectRef,
    right: &desk_agent_protocol::computer_use::ObjectRef,
) -> bool {
    use desk_agent_protocol::computer_use::ObjectKind;

    left.object_kind == ObjectKind::BrowserSurface
        && right.object_kind == ObjectKind::BrowserSurface
        && left.token == right.token
        && left.snapshot_id == right.snapshot_id
}

/// Accept only a currently valid lease issued within this worker's configured
/// lifetime. This rejects expired references and callers that try to extend an
/// otherwise valid connection identity arbitrarily far into the future.
pub(super) fn browser_surface_lease_is_current(
    surface: &desk_agent_protocol::computer_use::ObjectRef,
) -> bool {
    use desk_agent_protocol::computer_use::ObjectKind;

    if surface.object_kind != ObjectKind::BrowserSurface {
        return false;
    }
    let now = jiff::Timestamp::now();
    desk_utils::datetime::parse_rfc3339(&surface.expires_at)
        .ok()
        .is_some_and(|expiry| {
            expiry > now
                && expiry <= now + jiff::SignedDuration::from_secs(PERMISSION_FLOW_TTL_SECONDS)
        })
}

#[cfg(test)]
mod browser_surface_lease_tests {
    use desk_agent_protocol::computer_use::{ObjectKind, ObjectRef};

    use super::{
        browser_surface_lease_is_current, renew_browser_surface_ref, same_browser_surface_identity,
    };

    fn surface(expires_at: String) -> ObjectRef {
        ObjectRef {
            token: "browser-token".into(),
            snapshot_id: "browser-connection-7".into(),
            object_kind: ObjectKind::BrowserSurface,
            expires_at,
        }
    }

    #[test]
    fn renewal_keeps_connection_identity_and_replaces_only_the_lease() {
        let expired = surface(desk_utils::datetime::rfc3339(
            jiff::Timestamp::now() - jiff::SignedDuration::from_secs(1),
        ));
        let renewed = renew_browser_surface_ref(&expired);

        assert!(same_browser_surface_identity(&expired, &renewed));
        assert!(!browser_surface_lease_is_current(&expired));
        assert!(browser_surface_lease_is_current(&renewed));
    }

    #[test]
    fn lease_validation_rejects_reconnects_and_caller_extensions() {
        let current = renew_browser_surface_ref(&surface(String::new()));
        let mut reconnected = current.clone();
        reconnected.snapshot_id = "browser-connection-8".into();
        assert!(!same_browser_surface_identity(&current, &reconnected));

        let mut extended = current;
        extended.expires_at = desk_utils::datetime::rfc3339(
            jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1),
        );
        assert!(!browser_surface_lease_is_current(&extended));
    }
}

use std::sync::Arc;
use std::time::Instant;

use desk_agent_protocol::audit::{AuditEvent, AuditSink, NoopAuditSink};
use desk_agent_protocol::{
    AgentEnvelope, AgentError, AgentErrorKind, ContextKind, DeviceAgent, OperationInput,
    OperationOutput, ReadContextOutput,
};

use crate::model::settings::SharedSettings;

/// User-session capability surface. Most collectors construct their own probes
/// per call, so the state is an optional handle to the live session settings —
/// required by `screen.capture.current` to resolve the capture backend and
/// target display — plus the audit sink that every call's lifecycle is emitted
/// to. Built without settings elsewhere (tests, hosts with no session), where
/// screen capture degrades to `UnsupportedCapability`; built without an audit
/// sink (defaults to no-op) where auditing is not wired.
pub struct LocalDeviceAgent {
    settings: Option<Arc<SharedSettings>>,
    computer_use_broker: Arc<computer_use_broker::ComputerUseBroker>,
    audit: Arc<dyn AuditSink>,
}

impl Default for LocalDeviceAgent {
    fn default() -> Self {
        Self {
            settings: None,
            computer_use_broker: Arc::new(computer_use_broker::ComputerUseBroker::new()),
            audit: Arc::new(NoopAuditSink),
        }
    }
}

impl LocalDeviceAgent {
    /// Build an agent without a session context. Screen capture is unavailable.
    pub fn new() -> Self {
        Self::default()
    }

    /// Build an agent bound to the worker session settings, enabling screen
    /// capture.
    pub fn with_settings(settings: Arc<SharedSettings>) -> Self {
        Self::with_settings_and_broker(
            settings,
            Arc::new(computer_use_broker::ComputerUseBroker::new()),
        )
    }

    /// Build an agent around the worker-lifetime Computer Use broker. A
    /// SessionWorker creates one broker per incarnation and shares it across all
    /// requests; rebuilding it per call would make every ObjectRef stale at once.
    pub fn with_settings_and_broker(
        settings: Arc<SharedSettings>,
        computer_use_broker: Arc<computer_use_broker::ComputerUseBroker>,
    ) -> Self {
        Self {
            settings: Some(settings),
            computer_use_broker,
            audit: Arc::new(NoopAuditSink),
        }
    }

    /// Attach the audit sink that the call lifecycle is recorded to.
    pub fn with_audit(mut self, audit: Arc<dyn AuditSink>) -> Self {
        self.audit = audit;
        self
    }
}

#[async_trait::async_trait]
impl DeviceAgent for LocalDeviceAgent {
    async fn invoke(&self, envelope: AgentEnvelope) -> Result<OperationOutput, AgentError> {
        // Emit the full audit lifecycle around the call. The worker is the one
        // point that holds both the server-stamped envelope and the outcome, so
        // task.created / context.collected / task.completed|failed are all
        // recorded here with no cross-process correlation.
        let started = Instant::now();
        self.audit
            .record(AuditEvent::task_created(
                new_event_id(),
                now_rfc3339(),
                &envelope,
            ))
            .await;

        // Raw `exec` requests use a separate confirmed-execution path; the
        // daemon already rejects them here, but defend in depth in the worker
        // too. The input is cloned so the envelope stays
        // available for the post-dispatch audit events.
        let actor_id = envelope.actor.actor_id.clone();
        let device_id = envelope.target.device_id.clone();
        let result = match envelope.operation.input.clone() {
            OperationInput::ReadContext(rc) => {
                // An approved AI read carries the expiry of its grant. A read
                // that hands out UI or document references opens the input
                // window until then, so later actions find the monitor running
                // and nothing a person does in between goes unnoticed. Reads
                // without an expiry are not AI Computer Use.
                let read_expiry = envelope.scope.expires_at.as_deref();
                if uses_input_window(&rc.kind)
                    && let Some(expires_at) = read_expiry
                    && let Err(error) = self.computer_use_broker.open_input_window(expires_at).await
                {
                    log::debug!("Computer Use read continues without the input monitor: {error}");
                }
                dispatch_read_context(
                    rc.kind,
                    self.settings.as_ref(),
                    Arc::clone(&self.computer_use_broker),
                    actor_id,
                    device_id,
                    read_expiry.map(|expires_at| {
                        desk_utils::datetime::parse_rfc3339(expires_at)
                            .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
                    }),
                )
                .await
            }
            OperationInput::Exec(_) => Err(unsupported("exec is not available until M2")),
        };

        let result = result.and_then(|output| {
            desk_diagnose_core::conversation_attachment::source::validate_output(&output)?;
            Ok(output)
        });
        let duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
        match &result {
            Ok(output) => {
                // `context.collected` is a read concept; only read outputs emit
                // it (exec, when it lands, will not).
                if matches!(output, OperationOutput::ReadContext(_)) {
                    self.audit
                        .record(AuditEvent::context_collected(
                            new_event_id(),
                            now_rfc3339(),
                            &envelope,
                            output,
                            duration_ms,
                        ))
                        .await;
                }
                self.audit
                    .record(AuditEvent::task_completed(
                        new_event_id(),
                        now_rfc3339(),
                        &envelope,
                        duration_ms,
                    ))
                    .await;
            }
            Err(error) => {
                self.audit
                    .record(AuditEvent::task_failed(
                        new_event_id(),
                        now_rfc3339(),
                        &envelope,
                        error,
                        duration_ms,
                    ))
                    .await;
            }
        }
        result
    }
}

/// Fresh audit event identifier.
fn new_event_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Current time as an RFC3339 string (the audit event timestamp format).
fn now_rfc3339() -> String {
    desk_utils::datetime::rfc3339(jiff::Timestamp::now())
}

/// Reads whose references later actions use, and which therefore open the
/// input window.
fn uses_input_window(kind: &ContextKind) -> bool {
    matches!(
        kind,
        ContextKind::DesktopUiInspect(_)
            | ContextKind::DesktopSessionInspect(_)
            | ContextKind::ScreenCaptureCurrent(_)
            | ContextKind::SpreadsheetLiveInspect(_)
            | ContextKind::DocumentLiveInspect(_)
            | ContextKind::PresentationLiveInspect(_)
    )
}

/// Checked first inside each desktop and document read, after any wait for
/// the input monitor, a read slot or the blocking pool: an expired read
/// observes nothing. A malformed expiry is treated as expired.
fn ensure_read_unexpired(read_expiry: Option<jiff::Timestamp>) -> Result<(), AgentError> {
    match read_expiry {
        Some(expires_at) if expires_at <= jiff::Timestamp::now() => Err(AgentError {
            kind: AgentErrorKind::Timeout,
            message: "the read authorization expired before the device started reading".into(),
            retryable: false,
            safe_for_model: true,
            error_code: None,
        }),
        _ => Ok(()),
    }
}

/// Dispatch a single read kind to its collector. `settings` is only consumed
/// by screen capture; the other collectors are self-contained. `read_expiry`
/// is the expiry of the approved read, when it has one.
async fn dispatch_read_context(
    kind: ContextKind,
    settings: Option<&Arc<SharedSettings>>,
    computer_use_broker: Arc<computer_use_broker::ComputerUseBroker>,
    actor_id: String,
    device_id: String,
    read_expiry: Option<jiff::Timestamp>,
) -> Result<OperationOutput, AgentError> {
    match kind {
        ContextKind::SystemInfo(params) => {
            let output = run_blocking(move || collectors::system_info::collect(&params)).await?;
            Ok(OperationOutput::ReadContext(ReadContextOutput::SystemInfo(
                output,
            )))
        }
        ContextKind::ProcessList(params) => {
            params.validate_selection().map_err(|message| AgentError {
                kind: desk_agent_protocol::AgentErrorKind::InvalidInput,
                message: message.into(),
                retryable: false,
                safe_for_model: true,
                error_code: None,
            })?;
            let output = run_blocking(move || collectors::process_list::collect(&params)).await??;
            Ok(OperationOutput::ReadContext(
                ReadContextOutput::ProcessList(output),
            ))
        }
        ContextKind::NetworkPorts(params) => {
            let output =
                run_blocking(move || collectors::network_ports::collect(&params)).await??;
            Ok(OperationOutput::ReadContext(
                ReadContextOutput::NetworkPorts(output),
            ))
        }
        ContextKind::ServiceStatus(params) => {
            let output =
                run_blocking(move || collectors::service_status::collect(&params)).await??;
            Ok(OperationOutput::ReadContext(
                ReadContextOutput::ServiceStatus(output),
            ))
        }
        ContextKind::ContainerList(params) => {
            let output = collectors::container::list(&params).await?;
            Ok(OperationOutput::ReadContext(
                ReadContextOutput::ContainerList(output),
            ))
        }
        ContextKind::ContainerInspect(params) => {
            let output = collectors::container::inspect(&params).await?;
            Ok(OperationOutput::ReadContext(
                ReadContextOutput::ContainerInspect(output),
            ))
        }
        ContextKind::ContainerLogs(params) => {
            let output = collectors::container::logs(&params).await?;
            Ok(OperationOutput::ReadContext(
                ReadContextOutput::ContainerLogs(output),
            ))
        }
        ContextKind::ScreenCaptureCurrent(params) => {
            let Some(settings) = settings else {
                return Err(unsupported("screen capture requires a session context"));
            };
            let desk_settings = settings.read().await.desk.clone();
            #[cfg(target_os = "linux")]
            let output = collectors::screen_capture::wayland::collect(
                computer_use_broker.clone(),
                params,
                desk_settings,
            )
            .await?;
            #[cfg(not(target_os = "linux"))]
            let output = run_blocking(move || {
                ensure_read_unexpired(read_expiry)?;
                let resolved =
                    collectors::screen_capture::display::resolve(&desk_settings, &params)?;
                let mut attempt = 0u8;
                loop {
                    ensure_read_unexpired(read_expiry)?;
                    #[cfg(target_os = "macos")]
                    let start_epoch = computer_use_broker.human_input_epoch();
                    let capture_permit = computer_use_broker
                        .acquire_screen_capture_permit(&params, &resolved.video_device_name)?;
                    let mut output = collectors::screen_capture::collect(
                        &params,
                        &resolved,
                        capture_permit.window_target(),
                    )?;
                    if let Err(err) = capture_permit.validate_window_after_capture() {
                        // Never approve the already-captured frame on post-check failure; discard it first.
                        drop(output);
                        drop(capture_permit);
                        if attempt == 0 && err.kind == AgentErrorKind::SessionUnavailable {
                            attempt += 1;
                            std::thread::sleep(std::time::Duration::from_millis(120));
                            continue;
                        }
                        return Err(err);
                    }
                    #[cfg(target_os = "macos")]
                    if params.window.is_none() {
                        computer_use_broker.record_raw_input_observation(start_epoch, &mut output);
                    }
                    return Ok::<_, AgentError>(output);
                }
            })
            .await??;
            Ok(OperationOutput::ReadContext(
                ReadContextOutput::ScreenCaptureCurrent(output),
            ))
        }
        ContextKind::DesktopSessionInspect(params) => {
            let Some(settings) = settings else {
                return Err(unsupported(
                    "desktop observation requires a session context",
                ));
            };
            let settings = settings.clone();
            let output = run_blocking(move || {
                ensure_read_unexpired(read_expiry)?;
                let settings = settings.blocking_read();
                let mut output = computer_use_broker.inspect_desktop_session(&params, &settings.computer_use)?;
                match collectors::screen_capture::display::list(&settings.desk) {
                    Ok(displays) => output.displays = displays,
                    Err(_) => output.display_list_error = Some("display enumeration failed; no screen selection is available, refresh desktop inspection before full-display capture".into()),
                }
                Ok::<_, AgentError>(output)
            })
            .await??;
            Ok(OperationOutput::ReadContext(
                ReadContextOutput::DesktopSessionInspect(output),
            ))
        }
        ContextKind::ApplicationList(params) => {
            let Some(settings) = settings else {
                return Err(unsupported(
                    "application discovery requires a session context",
                ));
            };
            let ceiling = settings.read().await.computer_use.clone();
            let output =
                run_blocking(move || computer_use_broker.list_applications(params, &ceiling))
                    .await??;
            Ok(OperationOutput::ReadContext(
                ReadContextOutput::ApplicationList(output),
            ))
        }
        ContextKind::ApplicationLaunchResolve(request) => {
            let Some(settings) = settings else {
                return Err(unsupported(
                    "application preflight requires a session context",
                ));
            };
            let ceiling = settings.read().await.computer_use.clone();
            if !ceiling.enabled
                || (!ceiling.allowed_application_paths.is_empty()
                    && !ceiling.application_allowed(&request.target.value))
            {
                return Err(AgentError {
                    kind: desk_agent_protocol::AgentErrorKind::PermissionDenied,
                    message: "application launch preflight is disabled by local policy".into(),
                    retryable: false,
                    safe_for_model: true,
                    error_code: None,
                });
            }
            let identity = application_launch::resolve(request)
                .await
                .map_err(|reason| AgentError {
                    kind: desk_agent_protocol::AgentErrorKind::UnsupportedCapability,
                    message: format!(
                        "application launch preflight failed at {}: {}",
                        reason.diagnostic.operation, reason.diagnostic.message
                    ),
                    retryable: false,
                    safe_for_model: true,
                    error_code: None,
                })?;
            if !ceiling.allowed_application_paths.is_empty()
                && !ceiling.application_allowed(&identity.canonical_target)
            {
                return Err(unsupported(
                    "resolved application is excluded by local policy",
                ));
            }
            let receipt = computer_use_broker.register_launch_target(identity)?;
            Ok(OperationOutput::ReadContext(
                ReadContextOutput::ApplicationLaunchResolve(receipt),
            ))
        }
        ContextKind::DesktopUiInspect(params) => {
            let Some(settings) = settings else {
                return Err(unsupported(
                    "desktop UI observation requires a session context",
                ));
            };
            let settings = settings.clone();
            if params.wait.is_some() {
                return computer_use_broker
                    .wait_for_ui(params, settings, read_expiry)
                    .await
                    .map(OperationOutput::ReadContext);
            }
            let output = run_blocking(move || {
                ensure_read_unexpired(read_expiry)?;
                let ceiling = settings.blocking_read().computer_use.clone();
                computer_use_broker.inspect_granted_ui(
                    &params,
                    &ceiling,
                    read_expiry.map(|expiry| (expiry, settings.as_ref())),
                )
            })
            .await??;
            Ok(OperationOutput::ReadContext(
                ReadContextOutput::DesktopUiInspect(output),
            ))
        }
        ContextKind::SpreadsheetLiveInspect(params) => {
            #[cfg(target_os = "macos")]
            {
                let Some(settings) = settings else {
                    return Err(unsupported(
                        "live spreadsheet observation requires a session context",
                    ));
                };
                let ceiling = settings.read().await.computer_use.clone();
                let output = run_blocking(move || {
                    ensure_read_unexpired(read_expiry)?;
                    computer_use_broker.inspect_iwork(
                        macos_iwork_adapter::IworkApplication::Numbers,
                        &params,
                        &ceiling,
                    )
                })
                .await??;
                Ok(OperationOutput::ReadContext(
                    ReadContextOutput::SpreadsheetLiveInspect(output),
                ))
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = params;
                Err(unsupported(
                    "live spreadsheet adapter is unavailable on this platform",
                ))
            }
        }
        ContextKind::SpreadsheetCopyInspect(params) => {
            #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
            {
                let Some(settings) = settings else {
                    return Err(unsupported(
                        "Excel batch observation requires a session context",
                    ));
                };
                let ceiling = settings.read().await.computer_use.clone();
                let permit = computer_use_broker.try_document_slot()?;
                let output = run_blocking(move || {
                    let _permit = permit;
                    ensure_read_unexpired(read_expiry)?;
                    computer_use_broker.inspect_excel_batch(&params, &ceiling)
                })
                .await??;
                Ok(OperationOutput::ReadContext(
                    ReadContextOutput::SpreadsheetCopyInspect(output),
                ))
            }
            #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
            {
                let _ = params;
                Err(unsupported(
                    "Excel batch adapter is unavailable on this platform",
                ))
            }
        }
        ContextKind::DocumentCopyInspect(params) => {
            #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
            {
                let Some(settings) = settings else {
                    return Err(unsupported(
                        "Word batch observation requires a session context",
                    ));
                };
                let ceiling = settings.read().await.computer_use.clone();
                let permit = computer_use_broker.try_document_slot()?;
                let output = run_blocking(move || {
                    let _permit = permit;
                    ensure_read_unexpired(read_expiry)?;
                    computer_use_broker.inspect_word_batch(&params, &ceiling)
                })
                .await??;
                Ok(OperationOutput::ReadContext(
                    ReadContextOutput::DocumentCopyInspect(output),
                ))
            }
            #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
            {
                let _ = params;
                Err(unsupported("document file inspection unavailable"))
            }
        }
        ContextKind::DocumentLiveInspect(params) => {
            #[cfg(target_os = "macos")]
            {
                let Some(settings) = settings else {
                    return Err(unsupported(
                        "live document observation requires a session context",
                    ));
                };
                let ceiling = settings.read().await.computer_use.clone();
                let output = run_blocking(move || {
                    ensure_read_unexpired(read_expiry)?;
                    computer_use_broker.inspect_iwork(
                        macos_iwork_adapter::IworkApplication::Pages,
                        &params,
                        &ceiling,
                    )
                })
                .await??;
                Ok(OperationOutput::ReadContext(
                    ReadContextOutput::DocumentLiveInspect(output),
                ))
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = params;
                Err(unsupported(
                    "document adapter is unavailable on this platform",
                ))
            }
        }
        ContextKind::PresentationCopyInspect(params) => {
            #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
            {
                let Some(settings) = settings else {
                    return Err(unsupported(
                        "PowerPoint batch observation requires a session context",
                    ));
                };
                let ceiling = settings.read().await.computer_use.clone();
                let permit = computer_use_broker.try_document_slot()?;
                let output = run_blocking(move || {
                    let _permit = permit;
                    ensure_read_unexpired(read_expiry)?;
                    computer_use_broker.inspect_powerpoint_batch(&params, &ceiling)
                })
                .await??;
                Ok(OperationOutput::ReadContext(
                    ReadContextOutput::PresentationCopyInspect(output),
                ))
            }
            #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
            {
                let _ = params;
                Err(unsupported("document file inspection unavailable"))
            }
        }
        ContextKind::PresentationLiveInspect(params) => {
            #[cfg(target_os = "macos")]
            {
                let Some(settings) = settings else {
                    return Err(unsupported(
                        "live presentation observation requires a session context",
                    ));
                };
                let ceiling = settings.read().await.computer_use.clone();
                let output = run_blocking(move || {
                    ensure_read_unexpired(read_expiry)?;
                    computer_use_broker.inspect_iwork(
                        macos_iwork_adapter::IworkApplication::Keynote,
                        &params,
                        &ceiling,
                    )
                })
                .await??;
                Ok(OperationOutput::ReadContext(
                    ReadContextOutput::PresentationLiveInspect(output),
                ))
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = params;
                Err(unsupported(
                    "live presentation adapter is unavailable on this platform",
                ))
            }
        }
        ContextKind::FileMetadataInspect(params) => {
            let output = run_blocking(move || file_reference_store::inspect(&params)).await??;
            Ok(OperationOutput::ReadContext(
                ReadContextOutput::FileMetadataInspect(output),
            ))
        }
        ContextKind::FileDirectoryResolve(params) => {
            // The file workspace is not Computer Use: resolving a directory
            // for approval does not depend on the local Computer Use ceiling.
            if settings.is_none() {
                return Err(unsupported(
                    "directory resolution requires a session context",
                ));
            }
            let output = file_reference_store::resolve_directory_request(params).await?;
            Ok(OperationOutput::ReadContext(
                ReadContextOutput::FileDirectoryResolve(output),
            ))
        }
        ContextKind::TerminalOutputInspect(params) => {
            let output = run_blocking(move || terminal_reference_store::inspect(&params)).await??;
            Ok(OperationOutput::ReadContext(
                ReadContextOutput::TerminalOutputInspect(output),
            ))
        }
        ContextKind::FileContentRead(params) => {
            let output = run_blocking(move || file_reference_store::read_text(&params)).await??;
            Ok(OperationOutput::ReadContext(
                ReadContextOutput::FileContentRead(output),
            ))
        }
        ContextKind::FileContentSearch(params) => {
            let output = run_blocking(move || file_reference_store::search_text(&params)).await??;
            Ok(OperationOutput::ReadContext(
                ReadContextOutput::FileContentSearch(output),
            ))
        }
        ContextKind::DocumentPreview(params) => {
            let permit = document_conversion::acquire_slot().await?;
            let output = run_blocking(move || {
                let _permit = permit;
                document_conversion::create_preview(params, actor_id, device_id)
            })
            .await??;
            Ok(OperationOutput::ReadContext(
                ReadContextOutput::DocumentPreview(output),
            ))
        }
        ContextKind::DocumentPreviewPage(params) => {
            let permit = document_conversion::acquire_slot().await?;
            let output = run_blocking(move || {
                let _permit = permit;
                document_conversion::render_preview_page(params, &actor_id, &device_id)
            })
            .await??;
            Ok(OperationOutput::ReadContext(
                ReadContextOutput::DocumentPreviewPage(output),
            ))
        }
        ContextKind::SpreadsheetFileInspect(params) => {
            let output = run_blocking(move || spreadsheet_file::inspect(&params)).await??;
            Ok(OperationOutput::ReadContext(
                ReadContextOutput::SpreadsheetFileInspect(output),
            ))
        }
        ContextKind::SpreadsheetMergePreview(params) => {
            let output = run_blocking(move || spreadsheet_file::preview_merge(&params)).await??;
            Ok(OperationOutput::ReadContext(
                ReadContextOutput::SpreadsheetMergePreview(output),
            ))
        }
    }
}

/// Run a synchronous, syscall-heavy collector on the blocking pool so the
/// worker's async reactor is never stalled by a probe (CPU sampling, disk
/// enumeration, ...). A panic in the collector surfaces as `Internal`.
async fn run_blocking<T, F>(f: F) -> Result<T, AgentError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| AgentError {
            kind: AgentErrorKind::Internal,
            message: format!("collector task failed to join: {e}"),
            retryable: true,
            safe_for_model: true,
            error_code: None,
        })
}

fn unsupported(message: &str) -> AgentError {
    AgentError {
        kind: AgentErrorKind::UnsupportedCapability,
        message: message.to_string(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::computer_use::DesktopSessionInspectParams;
    use desk_agent_protocol::{
        ActorRef, ActorType, AgentOperation, AgentScope, AuditMeta, CallerRef, CallerType,
        Capability, ExecInput, ExecTarget, ProtocolVersion, ReadContextInput, RequestId,
        ScreenCaptureParams, SystemInfoParams, TargetRef,
    };

    use crate::model::settings::{Settings, SharedSettings};

    fn envelope_for(input: OperationInput) -> AgentEnvelope {
        AgentEnvelope {
            protocol_version: ProtocolVersion::default(),
            request_id: RequestId("req-1".into()),
            parent_task_id: None,
            target: TargetRef::default(),
            actor: ActorRef {
                actor_type: ActorType::System,
                actor_id: "local-operator".into(),
            },
            caller: CallerRef {
                caller_type: CallerType::Human,
                model_provider: None,
                model_name: None,
                adapter: None,
            },
            scope: AgentScope {
                granted: vec![Capability::SystemInfo, Capability::ProcessList],
                expires_at: None,
                policy_name: None,
            },
            operation: AgentOperation {
                risk_hint: None,
                input,
            },
            audit: AuditMeta {
                approval_id: None,
                reason: None,
            },
        }
    }

    /// Counts monitor starts; the gate holds a start until it opens.
    struct CountingStarter {
        starts: Arc<std::sync::atomic::AtomicUsize>,
        fail: bool,
        gate: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    }

    impl input_monitor_control::InputMonitorStarter for CountingStarter {
        type Monitor = ();
        fn start(&self) -> Result<(), String> {
            let (open, changed) = &*self.gate;
            let mut open = open.lock().unwrap();
            while !*open {
                open = changed.wait(open).unwrap();
            }
            self.starts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.fail {
                Err("tap refused".into())
            } else {
                Ok(())
            }
        }
    }

    struct WindowedAgent {
        agent: Arc<LocalDeviceAgent>,
        broker: Arc<computer_use_broker::ComputerUseBroker>,
        control: input_monitor_control::InputMonitorControl,
        starts: Arc<std::sync::atomic::AtomicUsize>,
        gate: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    }

    impl WindowedAgent {
        fn new(settings: Settings, fail: bool, gate_open: bool) -> Self {
            let broker = Arc::new(computer_use_broker::ComputerUseBroker::new());
            let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let gate = Arc::new((std::sync::Mutex::new(gate_open), std::sync::Condvar::new()));
            let control = input_monitor_control::InputMonitorControl::spawn(
                CountingStarter {
                    starts: Arc::clone(&starts),
                    fail,
                    gate: Arc::clone(&gate),
                },
                Arc::clone(&broker),
                true,
            );
            broker.install_input_window(Some(control.window()));
            let agent = Arc::new(LocalDeviceAgent::with_settings_and_broker(
                Arc::new(SharedSettings::from(settings)),
                Arc::clone(&broker),
            ));
            Self {
                agent,
                broker,
                control,
                starts,
                gate,
            }
        }

        fn starts(&self) -> usize {
            self.starts.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn open_gate(&self) {
            *self.gate.0.lock().unwrap() = true;
            self.gate.1.notify_all();
        }

        async fn shutdown(self) {
            self.broker.install_input_window(None);
            self.control.shutdown().await;
        }
    }

    fn expiring(input: OperationInput, expires_in: jiff::SignedDuration) -> AgentEnvelope {
        let mut envelope = envelope_for(input);
        envelope.scope.expires_at = Some(desk_utils::datetime::rfc3339(
            jiff::Timestamp::now() + expires_in,
        ));
        envelope
    }

    fn desktop_session() -> OperationInput {
        OperationInput::ReadContext(ReadContextInput {
            kind: ContextKind::DesktopSessionInspect(DesktopSessionInspectParams {
                include_active_application: false,
            }),
        })
    }

    fn observation_off() -> Settings {
        let mut settings = Settings::default();
        settings.computer_use.observe = false;
        settings
    }

    #[tokio::test]
    async fn only_an_approved_desktop_read_opens_the_input_window_until_its_expiry() {
        let windowed = WindowedAgent::new(observation_off(), false, true);
        // Reads that are not Computer Use, or carry no grant expiry, leave the
        // monitor off.
        let system_info = expiring(
            OperationInput::ReadContext(ReadContextInput {
                kind: ContextKind::SystemInfo(SystemInfoParams::default()),
            }),
            jiff::SignedDuration::from_secs(60),
        );
        windowed.agent.invoke(system_info).await.unwrap();
        let _ = windowed.agent.invoke(envelope_for(desktop_session())).await;
        assert_eq!(windowed.starts(), 0);

        let error = windowed
            .agent
            .invoke(expiring(
                desktop_session(),
                jiff::SignedDuration::from_secs(1),
            ))
            .await
            .expect_err("the observe switch is still off");
        assert_eq!(error.kind, AgentErrorKind::PermissionDenied);
        assert_eq!(windowed.starts(), 1);
        let ready = windowed.broker.input_ownership_flag();
        assert!(ready.load(std::sync::atomic::Ordering::SeqCst));
        tokio::time::sleep(std::time::Duration::from_millis(1_500)).await;
        assert!(
            !ready.load(std::sync::atomic::Ordering::SeqCst),
            "the window closes at the read's expiry"
        );
        windowed.shutdown().await;
    }

    #[tokio::test]
    async fn a_read_continues_when_the_monitor_cannot_start() {
        let windowed = WindowedAgent::new(observation_off(), true, true);
        let error = windowed
            .agent
            .invoke(expiring(
                desktop_session(),
                jiff::SignedDuration::from_secs(60),
            ))
            .await
            .expect_err("the observe switch is off");
        assert_eq!(error.kind, AgentErrorKind::PermissionDenied);
        assert_eq!(windowed.starts(), 1);
        windowed.shutdown().await;
    }

    #[tokio::test]
    async fn a_read_that_expires_while_queued_observes_nothing() {
        let mut settings = Settings::default();
        settings.computer_use.enabled = true;
        settings.computer_use.observe = true;
        settings.computer_use.office_semantic = true;
        settings.computer_use.iwork_semantic = true;
        let mut reads = vec![desktop_session()];
        if cfg!(target_os = "macos") {
            reads.push(OperationInput::ReadContext(ReadContextInput {
                kind: ContextKind::SpreadsheetLiveInspect(
                    desk_agent_protocol::computer_use::LiveDocumentInspectParams {
                        target: None,
                        max_bytes: 4096,
                    },
                ),
            }));
        }
        for read in reads {
            let windowed = WindowedAgent::new(settings.clone(), false, false);
            let envelope = expiring(read, jiff::SignedDuration::from_millis(300));
            let agent = windowed.agent.clone();
            let pending = tokio::spawn(async move { agent.invoke(envelope).await });
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            assert!(!pending.is_finished(), "the read waits for the monitor");
            windowed.open_gate();
            let error = pending.await.unwrap().expect_err("the read expired");
            assert_eq!(error.kind, AgentErrorKind::Timeout, "{}", error.message);
            windowed.shutdown().await;
        }
    }

    /// `system.info` returns a real structured snapshot through the full
    /// `invoke` → dispatch → `spawn_blocking` collector path.
    #[tokio::test]
    async fn system_info_returns_structured_snapshot() {
        let agent = LocalDeviceAgent::new();
        let env = envelope_for(OperationInput::ReadContext(ReadContextInput {
            kind: ContextKind::SystemInfo(SystemInfoParams::default()),
        }));
        let out = agent.invoke(env).await.expect("system.info must succeed");
        let OperationOutput::ReadContext(ReadContextOutput::SystemInfo(info)) = out else {
            panic!("expected a system.info output");
        };
        // CPU core count is the most reliably non-zero field across CI hosts.
        assert!(info.cpu.logical_cores >= 1);
        assert!(info.memory.total_bytes > 0);
    }

    /// Without a session context, screen capture degrades to
    /// `UnsupportedCapability` rather than panicking (the capture backend needs
    /// the live desk settings, absent in a settings-less agent).
    #[tokio::test]
    async fn screen_capture_without_settings_is_unsupported() {
        let agent = LocalDeviceAgent::new();
        let env = envelope_for(OperationInput::ReadContext(ReadContextInput {
            kind: ContextKind::ScreenCaptureCurrent(ScreenCaptureParams::default()),
        }));
        let err = agent
            .invoke(env)
            .await
            .expect_err("must reject without settings");
        assert_eq!(err.kind, AgentErrorKind::UnsupportedCapability);
    }

    #[tokio::test]
    async fn directory_resolution_does_not_depend_on_computer_use() {
        let mut settings = Settings::default();
        settings.computer_use.enabled = false;
        let agent = LocalDeviceAgent::with_settings(Arc::new(SharedSettings::from(settings)));
        let directory = tempfile::tempdir().unwrap();
        let env = envelope_for(OperationInput::ReadContext(ReadContextInput {
            kind: ContextKind::FileDirectoryResolve(
                desk_agent_protocol::computer_use::FileDirectoryResolveParams::Path {
                    path: directory.path().to_string_lossy().into_owned(),
                },
            ),
        }));
        // Whatever the resolver decides about this directory, it is never the
        // Computer Use ceiling that refuses it.
        if let Err(error) = agent.invoke(env).await {
            assert!(
                !error.message.contains("Computer Use"),
                "directory resolution must not depend on Computer Use: {}",
                error.message
            );
        }
    }

    #[tokio::test]
    async fn desktop_observation_is_denied_when_the_local_observe_switch_is_off() {
        let mut settings = Settings::default();
        settings.computer_use.observe = false;
        let agent = LocalDeviceAgent::with_settings(Arc::new(SharedSettings::from(settings)));
        let env = envelope_for(OperationInput::ReadContext(ReadContextInput {
            kind: ContextKind::DesktopSessionInspect(DesktopSessionInspectParams {
                include_active_application: false,
            }),
        }));
        let error = agent
            .invoke(env)
            .await
            .expect_err("the local ceiling must deny desktop observation");
        assert_eq!(error.kind, AgentErrorKind::PermissionDenied);
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[tokio::test]
    async fn enabled_desktop_observation_fails_closed_outside_an_interactive_desktop() {
        let mut settings = Settings::default();
        settings.computer_use.enabled = true;
        settings.computer_use.observe = true;
        let agent = LocalDeviceAgent::with_settings(Arc::new(SharedSettings::from(settings)));
        let env = envelope_for(OperationInput::ReadContext(ReadContextInput {
            kind: ContextKind::DesktopSessionInspect(DesktopSessionInspectParams {
                include_active_application: true,
            }),
        }));
        match agent.invoke(env).await {
            Ok(OperationOutput::ReadContext(ReadContextOutput::DesktopSessionInspect(output))) => {
                assert_eq!(output.os, std::env::consts::OS);
                assert_eq!(
                    output.session.object_kind,
                    desk_agent_protocol::computer_use::ObjectKind::DesktopSession
                );
                assert!(!output.interactive_session_incarnation.is_empty());
                if let Some(application) = output.active_application {
                    assert_eq!(
                        application.object_kind,
                        desk_agent_protocol::computer_use::ObjectKind::Application
                    );
                    assert!(!application.token.is_empty());
                }
            }
            Err(error) => assert_eq!(
                error.kind,
                AgentErrorKind::SessionUnavailable,
                "a non-interactive runner must fail closed"
            ),
            other => panic!("unexpected desktop observation outcome: {other:?}"),
        }
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[tokio::test]
    #[ignore = "requires an active interactive Windows or macOS desktop"]
    async fn interactive_desktop_observation_succeeds() {
        let mut settings = Settings::default();
        settings.computer_use.enabled = true;
        settings.computer_use.observe = true;
        let agent = LocalDeviceAgent::with_settings(Arc::new(SharedSettings::from(settings)));
        let env = envelope_for(OperationInput::ReadContext(ReadContextInput {
            kind: ContextKind::DesktopSessionInspect(DesktopSessionInspectParams {
                include_active_application: true,
            }),
        }));

        let output = agent
            .invoke(env)
            .await
            .expect("an active Default input desktop must be observable");
        let OperationOutput::ReadContext(ReadContextOutput::DesktopSessionInspect(output)) = output
        else {
            panic!("unexpected desktop observation output: {output:?}");
        };
        assert_eq!(output.os, std::env::consts::OS);
        assert_eq!(
            output.session.object_kind,
            desk_agent_protocol::computer_use::ObjectKind::DesktopSession
        );
        assert!(!output.interactive_session_incarnation.is_empty());
        if let Some(application) = output.active_application {
            assert_eq!(
                application.object_kind,
                desk_agent_protocol::computer_use::ObjectKind::Application
            );
            assert!(!application.token.is_empty());
        }
    }

    /// Raw `exec` is rejected in the worker too; the daemon already blocks it
    /// on this path.
    #[tokio::test]
    async fn exec_is_unsupported() {
        let agent = LocalDeviceAgent::new();
        let env = envelope_for(OperationInput::Exec(ExecInput {
            target: ExecTarget::Shell {
                shell: "powershell".into(),
            },
            command: "Get-Service".into(),
            cwd: None,
            io_mode: desk_agent_protocol::exec::ExecIoMode::NonInteractive,
            timeout_ms: 1_000,
            max_stdout_bytes: 1_024,
            max_stderr_bytes: 1_024,
            snapshot_roots: Vec::new(),
            sandbox_mode: desk_agent_protocol::exec::ExecSandboxMode::Unrestricted,
            run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
        }));
        let err = agent.invoke(env).await.expect_err("exec must reject");
        assert_eq!(err.kind, AgentErrorKind::UnsupportedCapability);
    }

    /// Records every event for assertions in audit-lifecycle tests.
    #[derive(Clone, Default)]
    struct RecordingAuditSink {
        events: Arc<std::sync::Mutex<Vec<AuditEvent>>>,
    }

    #[async_trait::async_trait]
    impl AuditSink for RecordingAuditSink {
        async fn record(&self, event: AuditEvent) {
            self.events.lock().unwrap().push(event);
        }
    }

    impl RecordingAuditSink {
        fn event_types(&self) -> Vec<String> {
            self.events
                .lock()
                .unwrap()
                .iter()
                .map(|e| e.event_type.clone())
                .collect()
        }
    }

    /// A successful read emits the full lifecycle: task.created →
    /// context.collected (with the derived capability) → task.completed.
    #[tokio::test]
    async fn audit_lifecycle_on_success() {
        let sink = RecordingAuditSink::default();
        let agent = LocalDeviceAgent::new().with_audit(Arc::new(sink.clone()));
        let env = envelope_for(OperationInput::ReadContext(ReadContextInput {
            kind: ContextKind::SystemInfo(SystemInfoParams::default()),
        }));
        agent.invoke(env).await.expect("system.info must succeed");

        assert_eq!(
            sink.event_types(),
            vec![
                "ai.task.created".to_string(),
                "ai.context.collected".to_string(),
                "ai.task.completed".to_string(),
            ],
        );
        let events = sink.events.lock().unwrap();
        let collected = &events[1];
        assert_eq!(collected.capability.as_deref(), Some("system.info"));
        assert_eq!(collected.result, "ok");
        assert!(collected.duration_ms.is_some());
        assert_eq!(collected.request_id, "req-1");
    }

    /// A failed read (screen capture without a session context) emits
    /// task.created → task.failed and no context.collected.
    #[tokio::test]
    async fn audit_lifecycle_on_failure() {
        let sink = RecordingAuditSink::default();
        let agent = LocalDeviceAgent::new().with_audit(Arc::new(sink.clone()));
        let env = envelope_for(OperationInput::ReadContext(ReadContextInput {
            kind: ContextKind::ScreenCaptureCurrent(ScreenCaptureParams::default()),
        }));
        agent
            .invoke(env)
            .await
            .expect_err("must fail without settings");

        assert_eq!(
            sink.event_types(),
            vec!["ai.task.created".to_string(), "ai.task.failed".to_string()],
        );
        let events = sink.events.lock().unwrap();
        assert_eq!(events[1].result, "error");
        assert_eq!(
            events[1].output_summary.as_deref(),
            Some("UnsupportedCapability"),
        );
    }
}
