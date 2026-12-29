//! Device-local wire contract for the LCXBOX Chrome extension over Native Messaging.
//!
//! Shared Browser actions are converted here only after the worker has
//! validated them. Uploads replace the edge-only ObjectRef with exact verified
//! bytes; native paths and raw browser scripting never exist on this wire.

pub mod bundled_extension;
mod dispatch;
pub mod ipc_transport;
#[cfg(all(test, target_os = "linux"))]
mod native_chrome;
pub mod native_host;
pub mod native_manifest;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use desk_agent_protocol::browser_control::{
    BROWSER_CONTROL_SCHEMA_VERSION, BrowserAction, BrowserActionOutcome, BrowserActionResult,
    BrowserAdapterRef, BrowserElementRef, BrowserElementRole, BrowserFormField,
    BrowserFormFieldReadback, BrowserNavigationTarget, BrowserOrigin, BrowserPageRef,
    BrowserSemanticSnapshot, BrowserWaitState,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};

const MAX_EXTENSION_REQUEST_ID_BYTES: usize = 256;
const MAX_EXTENSION_VERSION_BYTES: usize = 64;
const MAX_PROFILE_INCARCATION_BYTES: usize = 256;
const BROWSER_EXTENSION_CALL_TIMEOUT: Duration = Duration::from_secs(35);
pub(crate) const BROWSER_EXTENSION_VERSION: &str = "0.1.0";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BrowserExtensionHello {
    pub schema_version: u16,
    #[serde(rename = "type")]
    pub message_type: BrowserExtensionHelloType,
    pub extension_version: String,
    pub browser_version: String,
    pub profile_incarnation: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum BrowserExtensionHelloType {
    Hello,
}

impl BrowserExtensionHello {
    pub(super) fn validate(&self) -> Result<(), BrowserExtensionBridgeError> {
        if self.schema_version != BROWSER_CONTROL_SCHEMA_VERSION
            || self.message_type != BrowserExtensionHelloType::Hello
            || !bounded_id(&self.extension_version, MAX_EXTENSION_VERSION_BYTES)
            || !valid_browser_version(&self.browser_version)
            || !bounded_id(&self.profile_incarnation, MAX_PROFILE_INCARCATION_BYTES)
        {
            return Err(BrowserExtensionBridgeError::InvalidHello);
        }
        Ok(())
    }
}

fn valid_browser_version(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_EXTENSION_VERSION_BYTES
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
        && value
            .split('.')
            .next()
            .is_some_and(|major| major.parse::<u16>().is_ok())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BrowserExtensionRequest {
    pub schema_version: u16,
    #[serde(rename = "type")]
    pub message_type: BrowserExtensionRequestType,
    pub request_id: String,
    pub action: BrowserExtensionAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum BrowserExtensionRequestType {
    Request,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum BrowserExtensionAction {
    OpenPage {
        target: BrowserNavigationTarget,
    },
    NavigatePage {
        page: BrowserPageRef,
        target: BrowserNavigationTarget,
    },
    TakeSnapshot {
        page: BrowserPageRef,
        max_elements: u16,
    },
    WaitFor {
        page: BrowserPageRef,
        element: BrowserElementRef,
        state: BrowserWaitState,
        timeout_ms: u32,
    },
    FillForm {
        page: BrowserPageRef,
        fields: Vec<BrowserFormField>,
    },
    UploadFile {
        page: BrowserPageRef,
        element: BrowserElementRef,
        file_name: String,
        media_type: String,
        size_bytes: u64,
        digest_sha256: String,
        bytes_base64: String,
    },
    ActivateElement {
        page: BrowserPageRef,
        element: BrowserElementRef,
    },
}

impl BrowserExtensionRequest {
    pub(super) fn from_browser_action(
        request_id: String,
        action: &BrowserAction,
        verified_upload_bytes: Option<&[u8]>,
    ) -> Result<Self, BrowserExtensionBridgeError> {
        action
            .validate()
            .map_err(|_| BrowserExtensionBridgeError::InvalidBrowserAction)?;
        if !bounded_id(&request_id, MAX_EXTENSION_REQUEST_ID_BYTES) {
            return Err(BrowserExtensionBridgeError::InvalidRequestId);
        }
        let action = match action {
            BrowserAction::OpenPage { target } => {
                require_no_upload(verified_upload_bytes)?;
                BrowserExtensionAction::OpenPage {
                    target: target.clone(),
                }
            }
            BrowserAction::NavigatePage { page, target } => {
                require_no_upload(verified_upload_bytes)?;
                BrowserExtensionAction::NavigatePage {
                    page: page.clone(),
                    target: target.clone(),
                }
            }
            BrowserAction::TakeSnapshot { page, max_elements } => {
                require_no_upload(verified_upload_bytes)?;
                BrowserExtensionAction::TakeSnapshot {
                    page: page.clone(),
                    max_elements: *max_elements,
                }
            }
            BrowserAction::WaitFor {
                page,
                element,
                state,
                timeout_ms,
            } => {
                require_no_upload(verified_upload_bytes)?;
                BrowserExtensionAction::WaitFor {
                    page: page.clone(),
                    element: element.clone(),
                    state: *state,
                    timeout_ms: *timeout_ms,
                }
            }
            BrowserAction::FillForm { page, fields } => {
                require_no_upload(verified_upload_bytes)?;
                BrowserExtensionAction::FillForm {
                    page: page.clone(),
                    fields: fields.clone(),
                }
            }
            BrowserAction::UploadFile {
                page,
                element,
                file_name,
                media_type,
                size_bytes,
                digest_sha256,
                ..
            } => {
                let (bytes_base64, resolved_sha256) = encode_verified_upload(
                    verified_upload_bytes,
                    *size_bytes,
                    digest_sha256.as_deref(),
                )?;
                BrowserExtensionAction::UploadFile {
                    page: page.clone(),
                    element: element.clone(),
                    file_name: file_name.clone(),
                    media_type: media_type.clone(),
                    size_bytes: *size_bytes,
                    digest_sha256: resolved_sha256,
                    bytes_base64,
                }
            }
            BrowserAction::ActivateElement { page, element } => {
                require_no_upload(verified_upload_bytes)?;
                BrowserExtensionAction::ActivateElement {
                    page: page.clone(),
                    element: element.clone(),
                }
            }
        };
        Ok(Self {
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            message_type: BrowserExtensionRequestType::Request,
            request_id,
            action,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawExtensionResult {
    #[serde(default)]
    page: Option<RawExtensionPage>,
    #[serde(default)]
    snapshot: Option<RawExtensionSnapshot>,
    #[serde(default)]
    form_readback: Vec<BrowserFormFieldReadback>,
    #[serde(default)]
    attachment_file_name: Option<String>,
    #[serde(default)]
    matched: Option<bool>,
    #[serde(default)]
    activated: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawExtensionPage {
    page_id: String,
    page_incarnation: String,
    origin: BrowserOrigin,
    document_revision: u64,
    url_sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawExtensionSnapshot {
    page: RawExtensionPage,
    elements: Vec<RawExtensionElement>,
    truncated: bool,
    captured_at_unix_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawExtensionElement {
    element_id: String,
    role: BrowserElementRole,
    accessible_name: String,
    value: Option<String>,
    element_revision: u64,
}

pub(super) fn project_extension_result(
    request: &desk_agent_protocol::browser_control::BrowserActionRequest,
    adapter: &BrowserAdapterRef,
    raw: serde_json::Value,
    completed_at_unix_ms: u64,
) -> Result<BrowserActionResult, BrowserExtensionBridgeError> {
    request
        .validate()
        .map_err(|_| BrowserExtensionBridgeError::InvalidBrowserAction)?;
    adapter
        .validate()
        .map_err(|_| BrowserExtensionBridgeError::InvalidExtensionResult)?;
    let raw: RawExtensionResult = serde_json::from_value(raw)
        .map_err(|_| BrowserExtensionBridgeError::InvalidExtensionResult)?;
    if completed_at_unix_ms == 0 {
        return Err(BrowserExtensionBridgeError::InvalidExtensionResult);
    }
    let raw_page = raw
        .snapshot
        .as_ref()
        .map(|snapshot| snapshot.page.clone())
        .or(raw.page.clone())
        .ok_or(BrowserExtensionBridgeError::InvalidExtensionResult)?;
    let page = BrowserPageRef {
        schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
        adapter: adapter.clone(),
        page_id: raw_page.page_id,
        page_incarnation: raw_page.page_incarnation,
        origin: raw_page.origin,
        document_revision: raw_page.document_revision,
        url_sha256: raw_page.url_sha256,
        observed_at_unix_ms: completed_at_unix_ms,
    };
    page.validate()
        .map_err(|_| BrowserExtensionBridgeError::InvalidExtensionResult)?;
    let snapshot = raw.snapshot.map(|snapshot| {
        let elements = snapshot
            .elements
            .into_iter()
            .map(|element| BrowserElementRef {
                page_id: page.page_id.clone(),
                page_incarnation: page.page_incarnation.clone(),
                document_revision: page.document_revision,
                element_id: element.element_id,
                role: element.role,
                accessible_name: element.accessible_name,
                value: element.value,
                element_revision: element.element_revision,
            })
            .collect();
        BrowserSemanticSnapshot {
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            page: page.clone(),
            elements,
            truncated: snapshot.truncated,
            captured_at_unix_ms: snapshot.captured_at_unix_ms,
        }
    });
    let outcome = match &request.action {
        BrowserAction::OpenPage { .. } => BrowserActionOutcome::PageOpened,
        BrowserAction::NavigatePage { .. } => BrowserActionOutcome::PageNavigated,
        BrowserAction::TakeSnapshot { .. } => BrowserActionOutcome::SnapshotCaptured,
        BrowserAction::WaitFor { .. } if raw.matched == Some(true) => {
            BrowserActionOutcome::WaitSatisfied
        }
        BrowserAction::FillForm { .. } => BrowserActionOutcome::FormFilled,
        BrowserAction::UploadFile { file_name, .. }
            if raw.attachment_file_name.as_deref() == Some(file_name) =>
        {
            BrowserActionOutcome::FileUploaded
        }
        BrowserAction::ActivateElement { .. } if raw.activated == Some(true) => {
            BrowserActionOutcome::ElementActivated
        }
        _ => return Err(BrowserExtensionBridgeError::InvalidExtensionResult),
    };
    let result = BrowserActionResult {
        schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
        call_id: request.call_id.clone(),
        outcome,
        page,
        snapshot,
        form_readback: raw.form_readback,
        completed_at_unix_ms,
    };
    result
        .validate()
        .map_err(|_| BrowserExtensionBridgeError::InvalidExtensionResult)?;
    Ok(result)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BrowserExtensionResponse {
    schema_version: u16,
    #[serde(rename = "type")]
    message_type: BrowserExtensionResponseType,
    request_id: String,
    ok: bool,
    result: Option<serde_json::Value>,
    error_code: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum BrowserExtensionResponseType {
    Response,
}

#[derive(Debug)]
struct ConnectedExtension {
    revision: u64,
    adapter: BrowserAdapterRef,
    sender: mpsc::Sender<dispatch::Outbound>,
}

#[derive(Debug, Default)]
struct BrowserExtensionState {
    #[cfg(target_os = "linux")]
    linux_session_binding: Option<String>,
    connection: Option<ConnectedExtension>,
    readiness: Option<desk_agent_protocol::browser_control::BrowserReadiness>,
    surface: Option<desk_agent_protocol::computer_use::ObjectRef>,
    pages: HashMap<String, BrowserPageRef>,
    pending: HashMap<String, dispatch::Pending>,
    issued_calls: HashSet<String>,
    issued_call_order: VecDeque<String>,
}

#[derive(Debug, Default)]
pub(super) struct BrowserExtensionBroker {
    state: Mutex<BrowserExtensionState>,
    next_revision: AtomicU64,
    startup_failure: Mutex<Option<std::io::ErrorKind>>,
}

impl BrowserExtensionBroker {
    #[cfg(target_os = "linux")]
    pub(super) fn set_linux_session_binding(&self, binding: Option<String>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.linux_session_binding == binding {
            return;
        }
        state.linux_session_binding = binding;
        Self::disconnect(&mut state);
    }

    #[cfg(target_os = "linux")]
    fn linux_session_binding(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .linux_session_binding
            .clone()
    }

    pub(super) fn note_startup_failure(&self, kind: std::io::ErrorKind) {
        *self
            .startup_failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(kind);
    }

    pub(super) fn startup_failure(&self) -> Option<std::io::ErrorKind> {
        *self
            .startup_failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn selected_state(
        &self,
    ) -> (
        Option<desk_agent_protocol::browser_control::BrowserReadiness>,
        Option<desk_agent_protocol::computer_use::ObjectRef>,
    ) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (state.readiness.clone(), state.surface.clone())
    }

    #[cfg(test)]
    fn surface_ref(&self) -> Option<desk_agent_protocol::computer_use::ObjectRef> {
        self.selected_state().1
    }

    fn attach(
        &self,
        device_id: &str,
        os_session_id: &str,
        hello: &BrowserExtensionHello,
        sender: mpsc::Sender<dispatch::Outbound>,
    ) -> Result<u64, BrowserExtensionBridgeError> {
        hello.validate()?;
        let browser_major_version = hello
            .browser_version
            .split('.')
            .next()
            .and_then(|value| value.parse::<u16>().ok())
            .ok_or(BrowserExtensionBridgeError::InvalidHello)?;
        let revision = self.next_revision.fetch_add(1, Ordering::SeqCst) + 1;
        let adapter = BrowserAdapterRef {
            engine: desk_agent_protocol::browser_control::BrowserEngineKind::ChromeExtension,
            device_id: device_id.to_string(),
            os_session_id: os_session_id.to_string(),
            browser_major_version,
            browser_version: hello.browser_version.clone(),
            adapter_id: "lcxbox-browser-extension".into(),
            adapter_version: hello.extension_version.clone(),
            profile_incarnation: hello.profile_incarnation.clone(),
            connection_revision: revision,
        };
        adapter
            .validate()
            .map_err(|_| BrowserExtensionBridgeError::InvalidHello)?;
        let observed_at_unix_ms = now_unix_ms()?;
        let readiness = desk_agent_protocol::browser_control::BrowserReadiness {
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            adapter: adapter.clone(),
            adapter_enabled: true,
            connected: true,
            interactive_session_unlocked: true,
            tools: vec![
                desk_agent_protocol::browser_control::BrowserToolKind::OpenPage,
                desk_agent_protocol::browser_control::BrowserToolKind::NavigatePage,
                desk_agent_protocol::browser_control::BrowserToolKind::TakeSnapshot,
                desk_agent_protocol::browser_control::BrowserToolKind::WaitFor,
                desk_agent_protocol::browser_control::BrowserToolKind::FillForm,
                desk_agent_protocol::browser_control::BrowserToolKind::UploadFile,
                desk_agent_protocol::browser_control::BrowserToolKind::ActivateElement,
            ],
            reason: None,
            observed_at_unix_ms,
        };
        readiness
            .validate()
            .map_err(|_| BrowserExtensionBridgeError::InvalidHello)?;
        let surface = desk_agent_protocol::computer_use::ObjectRef {
            token: uuid::Uuid::new_v4().to_string(),
            snapshot_id: format!("browser-extension-connection-{revision}"),
            object_kind: desk_agent_protocol::computer_use::ObjectKind::BrowserSurface,
        };
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        #[cfg(target_os = "linux")]
        if state.linux_session_binding.as_deref() != Some(os_session_id) {
            return Err(BrowserExtensionBridgeError::Disconnected);
        }
        fail_pending(&mut state, BrowserExtensionBridgeError::Disconnected);
        state.pages.clear();
        state.issued_calls.clear();
        state.issued_call_order.clear();
        state.connection = Some(ConnectedExtension {
            revision,
            adapter,
            sender,
        });
        state.readiness = Some(readiness);
        state.surface = Some(surface);
        Ok(revision)
    }

    fn detach(&self, revision: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state
            .connection
            .as_ref()
            .map(|connection| connection.revision)
            != Some(revision)
        {
            return;
        }
        Self::disconnect(&mut state);
    }

    pub(super) fn reset_worker_incarnation(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::disconnect(&mut state);
    }

    fn disconnect(state: &mut BrowserExtensionState) {
        fail_pending(state, BrowserExtensionBridgeError::Disconnected);
        state.connection = None;
        state.readiness = None;
        state.surface = None;
        state.pages.clear();
        state.issued_calls.clear();
        state.issued_call_order.clear();
    }

    #[cfg(test)]
    fn complete(&self, response: BrowserExtensionResponse) {
        let revision = self
            .state
            .lock()
            .unwrap()
            .connection
            .as_ref()
            .unwrap()
            .revision;
        self.complete_for_revision(revision, response);
    }

    fn complete_for_revision(&self, revision: u64, response: BrowserExtensionResponse) {
        if response.schema_version != BROWSER_CONTROL_SCHEMA_VERSION
            || response.message_type != BrowserExtensionResponseType::Response
        {
            return;
        }
        let pending = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state
                .connection
                .as_ref()
                .is_none_or(|connection| connection.revision != revision)
            {
                return;
            }
            state.pending.remove(&response.request_id)
        };
        let Some(pending) = pending else {
            return;
        };
        let result = if response.ok {
            response
                .result
                .ok_or(BrowserExtensionBridgeError::InvalidExtensionResult)
        } else {
            Err(BrowserExtensionBridgeError::ExtensionRejected(
                response
                    .error_code
                    .unwrap_or_else(|| "extension_error".into()),
            ))
        };
        let _ = pending.reply.send(result);
    }

    pub(super) fn preflight(
        &self,
        surface: &desk_agent_protocol::computer_use::ObjectRef,
        request: &desk_agent_protocol::browser_control::BrowserActionRequest,
    ) -> Result<(), BrowserExtensionBridgeError> {
        request
            .validate()
            .map_err(|_| BrowserExtensionBridgeError::InvalidBrowserAction)?;
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.surface.as_ref() != Some(surface) || state.connection.is_none() {
            return Err(BrowserExtensionBridgeError::StaleSurface);
        }
        if let Some(candidate) = extension_action_page(&request.action) {
            let Some(authoritative) = state.pages.get(&candidate.page_id) else {
                return Err(BrowserExtensionBridgeError::StaleSurface);
            };
            if !same_page_identity(candidate, authoritative)
                || state
                    .connection
                    .as_ref()
                    .is_none_or(|connection| connection.adapter != authoritative.adapter)
            {
                return Err(BrowserExtensionBridgeError::StaleSurface);
            }
        }
        Ok(())
    }

    fn reject_queued(&self, outbound: &dispatch::Outbound) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = state
            .pending
            .iter()
            .find(|(_, pending)| Arc::ptr_eq(&pending.ticket, &outbound.ticket))
            .map(|(id, _)| id.clone());
        if let Some(pending) = id.and_then(|id| state.pending.remove(&id)) {
            let _ = pending.reply.send(Err(dispatch::classify_failure(
                &pending.ticket,
                BrowserExtensionBridgeError::StaleSurface,
            )));
        }
    }

    #[cfg(test)]
    pub(super) async fn execute(
        &self,
        surface: &desk_agent_protocol::computer_use::ObjectRef,
        request: &desk_agent_protocol::browser_control::BrowserActionRequest,
    ) -> Result<BrowserActionResult, BrowserExtensionBridgeError> {
        self.execute_guarded(surface, request, Arc::new(|| true))
            .await
    }

    pub(super) async fn execute_guarded(
        &self,
        surface: &desk_agent_protocol::computer_use::ObjectRef,
        request: &desk_agent_protocol::browser_control::BrowserActionRequest,
        guard: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<BrowserActionResult, BrowserExtensionBridgeError> {
        self.preflight(surface, request)?;
        let mut canonical_request = request.clone();
        if let Some(candidate) = extension_action_page(&request.action) {
            let authoritative = {
                let state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let authoritative = state
                    .pages
                    .get(&candidate.page_id)
                    .filter(|authoritative| same_page_identity(candidate, authoritative))
                    .ok_or(BrowserExtensionBridgeError::StaleSurface)?;
                if state
                    .connection
                    .as_ref()
                    .is_none_or(|connection| connection.adapter != authoritative.adapter)
                {
                    return Err(BrowserExtensionBridgeError::StaleSurface);
                }
                authoritative.clone()
            };
            replace_action_page(&mut canonical_request.action, authoritative);
        }
        let upload = verified_upload_bytes(&canonical_request.action)?;
        let wire = BrowserExtensionRequest::from_browser_action(
            canonical_request.call_id.clone(),
            &canonical_request.action,
            upload.as_deref(),
        )?;
        let serialized = serde_json::to_string(&wire)
            .map_err(|_| BrowserExtensionBridgeError::InvalidBrowserAction)?;
        let action_kind = extension_action_kind(&canonical_request.action);
        let outbound = dispatch::Outbound::guarded(serialized, guard);
        let ticket = outbound.ticket.clone();
        let (adapter, result_rx) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let connection = state
                .connection
                .as_ref()
                .ok_or(BrowserExtensionBridgeError::Disconnected)?;
            let sender = connection.sender.clone();
            let adapter = connection.adapter.clone();
            let (result_tx, result_rx) = oneshot::channel();
            // Retain IDs for this connection even after timeout or completion.
            if state.issued_calls.contains(&request.call_id) {
                return Err(BrowserExtensionBridgeError::DuplicateRequest);
            }
            if state.pending.len() >= dispatch::CAPACITY {
                return Err(BrowserExtensionBridgeError::Busy);
            }
            if state.issued_calls.len() >= dispatch::MAX_CALL_IDS {
                // Evict oldest completed call IDs while keeping every in-flight
                // ID pinned so long-lived connections never wedge at 4,096 calls.
                let mut scanned = 0usize;
                let total = state.issued_call_order.len();
                while state.issued_calls.len() >= dispatch::MAX_CALL_IDS && scanned < total {
                    scanned += 1;
                    let Some(oldest) = state.issued_call_order.pop_front() else {
                        break;
                    };
                    if state.pending.contains_key(&oldest) {
                        state.issued_call_order.push_back(oldest);
                    } else {
                        state.issued_calls.remove(&oldest);
                    }
                }
                if state.issued_calls.len() >= dispatch::MAX_CALL_IDS {
                    return Err(BrowserExtensionBridgeError::Busy);
                }
            }
            if state.surface.as_ref() != Some(surface)
                || extension_action_page(&canonical_request.action).is_some_and(|page| {
                    state
                        .pages
                        .get(&page.page_id)
                        .is_none_or(|current| !same_page_identity(page, current))
                })
            {
                return Err(BrowserExtensionBridgeError::StaleSurface);
            }
            sender.try_send(outbound).map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => BrowserExtensionBridgeError::Busy,
                mpsc::error::TrySendError::Closed(_) => BrowserExtensionBridgeError::Disconnected,
            })?;
            state.issued_calls.insert(request.call_id.clone());
            state.issued_call_order.push_back(request.call_id.clone());
            state.pending.insert(
                request.call_id.clone(),
                dispatch::Pending {
                    reply: result_tx,
                    ticket: ticket.clone(),
                },
            );
            (adapter, result_rx)
        };
        log::info!(
            "[browser-extension] dispatch request_id={} action={} connection_revision={}",
            request.call_id,
            action_kind,
            adapter.connection_revision
        );
        let _waiter = dispatch::Waiter {
            broker: self,
            id: &request.call_id,
            ticket: ticket.clone(),
        };
        let classify = |error| dispatch::classify_failure(&ticket, error);
        let raw = match tokio::time::timeout(BROWSER_EXTENSION_CALL_TIMEOUT, result_rx).await {
            Ok(Ok(result)) => result.map_err(classify)?,
            Ok(Err(_)) => return Err(classify(BrowserExtensionBridgeError::Disconnected)),
            Err(_) => {
                log::warn!(
                    "[browser-extension] timeout request_id={} action={} timeout_seconds={}",
                    request.call_id,
                    action_kind,
                    BROWSER_EXTENSION_CALL_TIMEOUT.as_secs()
                );
                return Err(classify(BrowserExtensionBridgeError::Timeout));
            }
        };
        let result = project_extension_result(&canonical_request, &adapter, raw, now_unix_ms()?)?;
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state
                .connection
                .as_ref()
                .is_none_or(|connection| connection.adapter != adapter)
            {
                return Err(BrowserExtensionBridgeError::Disconnected);
            }
            state
                .pages
                .insert(result.page.page_id.clone(), result.page.clone());
        }
        log::info!(
            "[browser-extension] completed request_id={} action={} connection_revision={}",
            request.call_id,
            action_kind,
            adapter.connection_revision
        );
        Ok(result)
    }
}

fn extension_action_kind(action: &BrowserAction) -> &'static str {
    match action {
        BrowserAction::OpenPage { .. } => "open_page",
        BrowserAction::NavigatePage { .. } => "navigate_page",
        BrowserAction::TakeSnapshot { .. } => "take_snapshot",
        BrowserAction::WaitFor { .. } => "wait_for",
        BrowserAction::FillForm { .. } => "fill_form",
        BrowserAction::UploadFile { .. } => "upload_file",
        BrowserAction::ActivateElement { .. } => "activate_element",
    }
}

fn extension_action_page(action: &BrowserAction) -> Option<&BrowserPageRef> {
    match action {
        BrowserAction::OpenPage { .. } => None,
        BrowserAction::NavigatePage { page, .. }
        | BrowserAction::TakeSnapshot { page, .. }
        | BrowserAction::WaitFor { page, .. }
        | BrowserAction::FillForm { page, .. }
        | BrowserAction::UploadFile { page, .. }
        | BrowserAction::ActivateElement { page, .. } => Some(page),
    }
}

fn same_page_identity(candidate: &BrowserPageRef, authoritative: &BrowserPageRef) -> bool {
    candidate.schema_version == authoritative.schema_version
        && candidate.page_id == authoritative.page_id
        && candidate.page_incarnation == authoritative.page_incarnation
        && candidate.origin == authoritative.origin
        && candidate.document_revision == authoritative.document_revision
        && candidate.url_sha256 == authoritative.url_sha256
        && candidate.observed_at_unix_ms == authoritative.observed_at_unix_ms
}

fn replace_action_page(action: &mut BrowserAction, authoritative: BrowserPageRef) {
    match action {
        BrowserAction::OpenPage { .. } => {}
        BrowserAction::NavigatePage { page, .. }
        | BrowserAction::TakeSnapshot { page, .. }
        | BrowserAction::WaitFor { page, .. }
        | BrowserAction::FillForm { page, .. }
        | BrowserAction::UploadFile { page, .. }
        | BrowserAction::ActivateElement { page, .. } => *page = authoritative,
    }
}

fn verified_upload_bytes(
    action: &BrowserAction,
) -> Result<Option<Vec<u8>>, BrowserExtensionBridgeError> {
    let (file, size_bytes, digest_sha256) = match action {
        BrowserAction::UploadFile {
            file,
            size_bytes,
            digest_sha256,
            ..
        } => (file, size_bytes, digest_sha256),
        _ => return Ok(None),
    };
    let verified = super::file_reference_store::read_verified_bytes(
        file,
        (*size_bytes).min(desk_agent_protocol::browser_control::MAX_BROWSER_FILE_BYTES),
    )
    .map_err(|_| BrowserExtensionBridgeError::UploadIdentityMismatch)?;
    if verified.bytes.len() as u64 != *size_bytes
        || digest_sha256
            .as_deref()
            .is_some_and(|expected| verified.sha256 != expected)
    {
        return Err(BrowserExtensionBridgeError::UploadIdentityMismatch);
    }
    Ok(Some(verified.bytes))
}

fn fail_pending(state: &mut BrowserExtensionState, error: BrowserExtensionBridgeError) {
    for (_, pending) in state.pending.drain() {
        dispatch::cancel(&pending.ticket);
        let _ = pending.reply.send(Err(error.clone()));
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BrowserExtensionKeepalive {
    schema_version: u16,
    #[serde(rename = "type")]
    message_type: BrowserExtensionKeepaliveType,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum BrowserExtensionKeepaliveType {
    Keepalive,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum InboundExtensionFrame {
    Response(BrowserExtensionResponse),
    Keepalive(BrowserExtensionKeepalive),
}

pub(super) fn start_native_bridge(
    broker: Arc<BrowserExtensionBroker>,
    device_id: String,
    os_session_id: String,
) -> std::io::Result<()> {
    if (!cfg!(test) || std::env::var_os(native_manifest::MANIFEST_DIR_ENV).is_some())
        && let Err(error) = native_manifest::register_current_executable()
    {
        log::warn!("Native messaging manifest registration skipped: {error}");
    }
    if !cfg!(test) || std::env::var_os(bundled_extension::SYNC_DIR_ENV).is_some() {
        tokio::task::spawn_blocking(|| match bundled_extension::sync_for_current_user() {
            Ok(Some(path)) => {
                log::debug!("Bundled browser extension synced to {}", path.display());
            }
            Ok(None) => {
                log::debug!("No bundled browser extension directory found next to executable");
            }
            Err(error) => {
                log::warn!("Bundled browser extension sync skipped: {error}");
            }
        });
    }
    let listener = ipc_transport::bind_default()?;
    spawn_ipc_listener(broker, device_id, os_session_id, listener);
    Ok(())
}

pub(super) fn spawn_ipc_listener(
    broker: Arc<BrowserExtensionBroker>,
    device_id: String,
    os_session_id: String,
    mut listener: ipc_transport::IpcListener,
) {
    let device_id = Arc::new(device_id);
    let os_session_id = Arc::new(os_session_id);
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok(stream) => {
                    tokio::spawn(run_ipc_session(
                        Arc::clone(&broker),
                        Arc::clone(&device_id),
                        Arc::clone(&os_session_id),
                        stream,
                    ));
                }
                Err(error) => {
                    log::warn!("Browser extension IPC listener accept failed: {error}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    });
}

async fn run_ipc_session(
    broker: Arc<BrowserExtensionBroker>,
    device_id: Arc<String>,
    os_session_id: Arc<String>,
    stream: ipc_transport::IpcStream,
) {
    #[cfg(target_os = "linux")]
    let os_session_id = match super::linux_desktop::resolve().await {
        Ok(identity)
            if broker.linux_session_binding().as_deref() == Some(identity.binding().as_str()) =>
        {
            identity.binding()
        }
        _ => return,
    };
    #[cfg(not(target_os = "linux"))]
    let os_session_id = os_session_id.to_string();

    run_bound_ipc_session(broker, device_id, os_session_id, stream).await;
}

async fn run_bound_ipc_session(
    broker: Arc<BrowserExtensionBroker>,
    device_id: Arc<String>,
    os_session_id: String,
    stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
) {
    let (mut reader, mut writer) = tokio::io::split(stream);
    let handshake = async {
        let frame = ipc_transport::read_frame(&mut reader).await.ok()??;
        if frame.len() > 4096 {
            return None;
        }
        let hello: BrowserExtensionHello = serde_json::from_slice(&frame).ok()?;
        hello.validate().ok()?;
        Some(hello)
    };
    let Ok(Some(hello)) = tokio::time::timeout(Duration::from_secs(10), handshake).await else {
        return;
    };

    let (outbound_tx, mut outbound_rx) = mpsc::channel(dispatch::CAPACITY);
    let Ok(revision) = broker.attach(&device_id, &os_session_id, &hello, outbound_tx) else {
        return;
    };
    log::info!(
        "[browser-extension] attached device={} os_session={} revision={} extension_version={} browser_version={} profile_incarnation={}",
        device_id,
        os_session_id,
        revision,
        hello.extension_version,
        hello.browser_version,
        hello.profile_incarnation
    );

    let ack = format!(
        r#"{{"schema_version":{},"type":"hello_ack"}}"#,
        BROWSER_CONTROL_SCHEMA_VERSION
    );
    if !matches!(
        tokio::time::timeout(
            Duration::from_secs(5),
            ipc_transport::write_frame(&mut writer, ack.as_bytes()),
        )
        .await,
        Ok(Ok(()))
    ) {
        broker.detach(revision);
        return;
    }

    'session: loop {
        // read_exact may have consumed part of a frame when an outbound action arrives.
        // Keep polling the same read until the entire frame has arrived.
        let read = ipc_transport::read_frame(&mut reader);
        tokio::pin!(read);
        let frame = loop {
            tokio::select! {
                outbound = outbound_rx.recv() => {
                    let Some(outbound) = outbound else { break 'session };
                    if broker
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .connection
                        .as_ref()
                        .is_none_or(|connection| connection.revision != revision)
                    {
                        break 'session;
                    }
                    if !outbound.try_begin() {
                        broker.reject_queued(&outbound);
                        continue;
                    }
                    if !matches!(
                        tokio::time::timeout(
                            Duration::from_secs(5),
                            ipc_transport::write_frame(&mut writer, outbound.as_bytes()),
                        )
                        .await,
                        Ok(Ok(()))
                    ) {
                        break 'session;
                    }
                }
                inbound = &mut read => match inbound {
                    Ok(Some(frame)) => break frame,
                    Ok(None) | Err(_) => break 'session,
                }
            }
        };
        match serde_json::from_slice::<InboundExtensionFrame>(&frame) {
            Ok(InboundExtensionFrame::Response(response)) => {
                broker.complete_for_revision(revision, response);
            }
            Ok(InboundExtensionFrame::Keepalive(keepalive))
                if keepalive.schema_version == BROWSER_CONTROL_SCHEMA_VERSION
                    && keepalive.message_type == BrowserExtensionKeepaliveType::Keepalive => {}
            Ok(InboundExtensionFrame::Keepalive(_)) | Err(_) => break,
        }
    }

    broker.detach(revision);
    log::info!(
        "[browser-extension] detached device={} os_session={} revision={}",
        device_id,
        os_session_id,
        revision
    );
}

fn now_unix_ms() -> Result<u64, BrowserExtensionBridgeError> {
    u64::try_from(jiff::Timestamp::now().as_millisecond())
        .map_err(|_| BrowserExtensionBridgeError::Clock)
}

fn encode_verified_upload(
    bytes: Option<&[u8]>,
    expected_size: u64,
    expected_sha256: Option<&str>,
) -> Result<(String, String), BrowserExtensionBridgeError> {
    let bytes = bytes.ok_or(BrowserExtensionBridgeError::MissingUploadBytes)?;
    let actual_sha256 = format!("{:x}", Sha256::digest(bytes));
    if bytes.len() as u64 != expected_size
        || expected_sha256.is_some_and(|expected| expected != actual_sha256)
    {
        return Err(BrowserExtensionBridgeError::UploadIdentityMismatch);
    }
    Ok((
        base64::engine::general_purpose::STANDARD.encode(bytes),
        actual_sha256,
    ))
}

fn require_no_upload(bytes: Option<&[u8]>) -> Result<(), BrowserExtensionBridgeError> {
    if bytes.is_some() {
        return Err(BrowserExtensionBridgeError::UnexpectedUploadBytes);
    }
    Ok(())
}

fn bounded_id(value: &str, maximum: usize) -> bool {
    !value.is_empty()
        && value.len() <= maximum
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b':'))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BrowserExtensionBridgeError {
    InvalidHello,
    InvalidRequestId,
    InvalidBrowserAction,
    MissingUploadBytes,
    UnexpectedUploadBytes,
    UploadIdentityMismatch,
    InvalidExtensionResult,
    StaleSurface,
    Disconnected,
    DuplicateRequest,
    Busy,
    Timeout,
    NotSubmitted(Box<BrowserExtensionBridgeError>),
    ExtensionRejected(String),
    Clock,
}

impl BrowserExtensionBridgeError {
    pub(crate) fn may_have_started(&self) -> bool {
        !matches!(
            self,
            Self::NotSubmitted(_)
                | Self::Busy
                | Self::InvalidHello
                | Self::InvalidRequestId
                | Self::InvalidBrowserAction
                | Self::MissingUploadBytes
                | Self::UnexpectedUploadBytes
                | Self::UploadIdentityMismatch
                | Self::StaleSurface
        )
    }

    /// Closed host-authored messages only: extension errors may contain page text.
    pub(crate) fn model_message(&self) -> &'static str {
        match self {
            Self::StaleSurface => {
                "browser_reference_stale: refresh the known page with browser_snapshot_page; if the profile reconnected obtain a newly authorized page. Do not repeat a mutation."
            }
            Self::ExtensionRejected(code) => match code.as_str() {
                "stale_page_ref" | "stale_element_ref" => {
                    "browser_reference_stale: read browser_snapshot_page with page and max_elements, then use its new page/element references. Do not repeat a mutation."
                }
                "page_scope_changed" | "origin_mismatch" => {
                    "browser_scope_changed: the tab changed origin or account. Obtain fresh authorization; do not reuse the old grant or repeat a mutation."
                }
                "host_permission_required"
                | "missing_host_permission"
                | "host_permission_revoked" => {
                    "browser_host_permission_missing: enable extension access to this site before continuing."
                }
                "content_script_timeout" => {
                    "browser_observation_timeout: use a fresh read to check the page. The previous mutation must not be repeated."
                }
                "open_page_outcome_unknown" => {
                    "browser_open_outcome_unknown: an earlier attempt of this request may already have opened the page, but that tab now shows a different page. Check the open pages with a read; do not open the target again automatically."
                }
                _ => {
                    "browser_extension_error: the extension could not verify the result. Read current page state; do not repeat a mutation."
                }
            },
            Self::Disconnected => {
                "browser_disconnected: reconnect the browser extension and obtain a current page reference."
            }
            Self::Timeout => {
                "browser_timeout: result unknown; perform an independent read, never repeat a mutation automatically."
            }
            Self::NotSubmitted(_)
            | Self::Busy
            | Self::InvalidHello
            | Self::InvalidRequestId
            | Self::InvalidBrowserAction
            | Self::MissingUploadBytes
            | Self::UnexpectedUploadBytes
            | Self::UploadIdentityMismatch
            | Self::InvalidExtensionResult
            | Self::DuplicateRequest
            | Self::Clock => {
                "browser_result_unverified: the browser request or result could not be verified. Read current state before choosing another action; do not repeat a mutation."
            }
        }
    }
}

impl std::fmt::Display for BrowserExtensionBridgeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidHello => formatter.write_str("invalid browser extension hello"),
            Self::InvalidRequestId => formatter.write_str("invalid browser extension request id"),
            Self::InvalidBrowserAction => formatter.write_str("invalid browser action"),
            Self::MissingUploadBytes => formatter.write_str("verified upload bytes are missing"),
            Self::UnexpectedUploadBytes => formatter.write_str("unexpected upload bytes"),
            Self::UploadIdentityMismatch => formatter.write_str("upload identity mismatch"),
            Self::InvalidExtensionResult => formatter.write_str("invalid browser extension result"),
            Self::StaleSurface => formatter.write_str("stale browser surface"),
            Self::Disconnected => formatter.write_str("browser extension is disconnected"),
            Self::DuplicateRequest => formatter.write_str("duplicate browser extension request"),
            Self::Busy => {
                formatter.write_str("browser extension queue or connection request budget is full")
            }
            Self::Timeout => formatter.write_str("browser extension request timed out"),
            Self::NotSubmitted(error) => {
                write!(formatter, "browser action was not submitted: {error}")
            }
            Self::ExtensionRejected(code) => {
                write!(formatter, "browser extension rejected request: {code}")
            }
            Self::Clock => formatter.write_str("system clock is invalid"),
        }
    }
}

impl std::error::Error for BrowserExtensionBridgeError {}

#[cfg(all(test, unix))]
fn private_test_directory() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let mut builder = tempfile::Builder::new();
    builder.permissions(std::fs::Permissions::from_mode(0o700));
    // State paths reject symlinked parents; macOS `/var` is a symlink, so use
    // the canonical temp location.
    let root = std::env::temp_dir().canonicalize().unwrap();
    builder.tempdir_in(root).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn model_browser_errors_are_actionable_without_echoing_extension_text() {
        assert!(
            BrowserExtensionBridgeError::ExtensionRejected("stale_page_ref".into())
                .model_message()
                .contains("browser_snapshot_page")
        );
        assert!(
            BrowserExtensionBridgeError::ExtensionRejected("page_scope_changed".into())
                .model_message()
                .contains("fresh authorization")
        );
        assert!(
            !BrowserExtensionBridgeError::ExtensionRejected("private-page-secret".into())
                .model_message()
                .contains("private-page-secret")
        );
        let unknown =
            BrowserExtensionBridgeError::ExtensionRejected("open_page_outcome_unknown".into());
        assert!(unknown.may_have_started());
        assert!(
            unknown
                .model_message()
                .starts_with("browser_open_outcome_unknown")
        );
    }

    use desk_agent_protocol::browser_control::{
        BrowserActionRequest, BrowserAdapterRef, BrowserElementRole, BrowserEngineKind,
        BrowserNavigationTarget, BrowserOrigin, BrowserOriginKind,
    };
    use desk_agent_protocol::computer_use::{ObjectKind, ObjectRef};

    fn bound_test_broker() -> BrowserExtensionBroker {
        let broker = BrowserExtensionBroker::default();
        #[cfg(target_os = "linux")]
        broker.set_linux_session_binding(Some("session-1".into()));
        broker
    }

    fn page() -> BrowserPageRef {
        BrowserPageRef {
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            adapter: BrowserAdapterRef {
                engine: BrowserEngineKind::ChromeExtension,
                device_id: "device-1".into(),
                os_session_id: "session-1".into(),
                browser_major_version: 151,
                browser_version: "151.0.1".into(),
                adapter_id: "lcxbox-browser-extension".into(),
                adapter_version: "0.1.0".into(),
                profile_incarnation: "profile-1".into(),
                connection_revision: 1,
            },
            page_id: "tab-1".into(),
            page_incarnation: "document-1".into(),
            origin: BrowserOrigin {
                kind: BrowserOriginKind::Https,
                host_ascii: "mail.google.com".into(),
                port: 443,
            },
            document_revision: 1,
            url_sha256: "a".repeat(64),
            observed_at_unix_ms: 1,
        }
    }

    fn element(page: &BrowserPageRef) -> BrowserElementRef {
        BrowserElementRef {
            page_id: page.page_id.clone(),
            page_incarnation: page.page_incarnation.clone(),
            document_revision: page.document_revision,
            element_id: "element-1".into(),
            role: BrowserElementRole::Textbox,
            accessible_name: "Attachments".into(),
            value: None,
            element_revision: 1,
        }
    }

    fn upload_action(bytes: &[u8]) -> BrowserAction {
        let page = page();
        let digest = format!("{:x}", Sha256::digest(bytes));
        BrowserAction::UploadFile {
            page: page.clone(),
            element: element(&page),
            file: ObjectRef {
                token: "edge-file-token".into(),
                snapshot_id: "worker:1".into(),
                object_kind: ObjectKind::File,
            },
            file_name: "report.docx".into(),
            media_type: "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
                .into(),
            size_bytes: bytes.len() as u64,
            digest_sha256: Some(digest),
        }
    }

    fn extension_hello() -> BrowserExtensionHello {
        BrowserExtensionHello {
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            message_type: BrowserExtensionHelloType::Hello,
            extension_version: BROWSER_EXTENSION_VERSION.into(),
            browser_version: "151.0.1".into(),
            profile_incarnation: "profile-1".into(),
        }
    }

    #[test]
    fn upload_wire_contains_exact_bytes_but_no_edge_ref_or_native_path() {
        let bytes = b"PK\x03\x04exact-docx";
        let request = BrowserExtensionRequest::from_browser_action(
            "request-1".into(),
            &upload_action(bytes),
            Some(bytes),
        )
        .unwrap();
        let json = serde_json::to_string(&request).unwrap();
        assert!(!json.contains("edge-file-token"));
        assert!(!json.contains("snapshot_id"));
        assert!(!json.contains("native_path"));
        assert!(json.contains(&base64::engine::general_purpose::STANDARD.encode(bytes)));

        let mut without_digest = upload_action(bytes);
        if let BrowserAction::UploadFile { digest_sha256, .. } = &mut without_digest {
            *digest_sha256 = None;
        }
        let filled = BrowserExtensionRequest::from_browser_action(
            "request-directory".into(),
            &without_digest,
            Some(bytes),
        )
        .unwrap();
        let expected_digest = format!("{:x}", Sha256::digest(bytes));
        assert!(
            serde_json::to_string(&filled)
                .unwrap()
                .contains(&expected_digest)
        );
    }

    #[test]
    fn upload_wire_rejects_digest_or_size_drift() {
        let action = upload_action(b"expected");
        assert_eq!(
            BrowserExtensionRequest::from_browser_action(
                "request-1".into(),
                &action,
                Some(b"changed"),
            ),
            Err(BrowserExtensionBridgeError::UploadIdentityMismatch)
        );
    }

    #[test]
    fn non_upload_action_rejects_smuggled_bytes() {
        let action = BrowserAction::TakeSnapshot {
            page: page(),
            max_elements: 64,
        };
        assert_eq!(
            BrowserExtensionRequest::from_browser_action(
                "request-1".into(),
                &action,
                Some(b"hidden"),
            ),
            Err(BrowserExtensionBridgeError::UnexpectedUploadBytes)
        );
    }

    #[tokio::test]
    async fn connected_extension_round_trips_a_typed_open_action() {
        let broker = Arc::new(bound_test_broker());
        let (outbound_tx, mut outbound_rx) = mpsc::channel(dispatch::CAPACITY);
        broker
            .attach("device-1", "session-1", &extension_hello(), outbound_tx)
            .unwrap();
        let surface = broker.surface_ref().unwrap();
        let request = BrowserActionRequest {
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            call_id: "call-1".into(),
            action: BrowserAction::OpenPage {
                target: BrowserNavigationTarget {
                    url: "https://mail.google.com/mail/u/0/".into(),
                    origin: BrowserOrigin {
                        kind: BrowserOriginKind::Https,
                        host_ascii: "mail.google.com".into(),
                        port: 443,
                    },
                },
            },
        };
        let task_broker = Arc::clone(&broker);
        let task_surface = surface.clone();
        let task_request = request.clone();
        let task =
            tokio::spawn(async move { task_broker.execute(&task_surface, &task_request).await });
        let wire: BrowserExtensionRequest =
            serde_json::from_str(&outbound_rx.recv().await.unwrap()).unwrap();
        assert_eq!(wire.request_id, "call-1");
        broker.complete(BrowserExtensionResponse {
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            message_type: BrowserExtensionResponseType::Response,
            request_id: "call-1".into(),
            ok: true,
            result: Some(serde_json::json!({
                "page": {
                    "page_id": "tab-7",
                    "page_incarnation": "document-7",
                    "origin": {
                        "kind": "https",
                        "host_ascii": "example.com",
                        "port": 443
                    },
                    "document_revision": 1,
                    "url_sha256": "a".repeat(64)
                }
            })),
            error_code: None,
        });
        let result = task.await.unwrap().unwrap();
        assert_eq!(result.outcome, BrowserActionOutcome::PageOpened);
        assert_eq!(result.page.page_id, "tab-7");
        let followup = BrowserActionRequest {
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            call_id: "observe-page".into(),
            action: BrowserAction::TakeSnapshot {
                page: result.page.clone(),
                max_elements: 64,
            },
        };
        assert!(broker.preflight(&surface, &followup).is_ok());
        assert_eq!(
            broker.selected_state().0.unwrap().adapter.engine,
            BrowserEngineKind::ChromeExtension
        );
    }

    #[tokio::test]
    async fn duplicate_request_does_not_steal_the_original_waiter() {
        let broker = Arc::new(bound_test_broker());
        let (outbound_tx, mut outbound_rx) = mpsc::channel(dispatch::CAPACITY);
        broker
            .attach("device-1", "session-1", &extension_hello(), outbound_tx)
            .unwrap();
        let surface = broker.surface_ref().unwrap();
        let request = BrowserActionRequest {
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            call_id: "call-duplicate".into(),
            action: BrowserAction::OpenPage {
                target: BrowserNavigationTarget {
                    url: "https://mail.google.com/mail/u/0/".into(),
                    origin: BrowserOrigin {
                        kind: BrowserOriginKind::Https,
                        host_ascii: "mail.google.com".into(),
                        port: 443,
                    },
                },
            },
        };
        let first_broker = Arc::clone(&broker);
        let first_surface = surface.clone();
        let first_request = request.clone();
        let first =
            tokio::spawn(async move { first_broker.execute(&first_surface, &first_request).await });
        let _: BrowserExtensionRequest =
            serde_json::from_str(&outbound_rx.recv().await.unwrap()).unwrap();

        assert_eq!(
            broker.execute(&surface, &request).await,
            Err(BrowserExtensionBridgeError::DuplicateRequest)
        );
        broker.complete(BrowserExtensionResponse {
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            message_type: BrowserExtensionResponseType::Response,
            request_id: request.call_id,
            ok: true,
            result: Some(serde_json::json!({
                "page": {
                    "page_id": "tab-original",
                    "page_incarnation": "document-original",
                    "origin": {
                        "kind": "https",
                        "host_ascii": "mail.google.com",
                        "port": 443
                    },
                    "document_revision": 1,
                    "url_sha256": "a".repeat(64)
                }
            })),
            error_code: None,
        });
        assert_eq!(first.await.unwrap().unwrap().page.page_id, "tab-original");
    }

    #[tokio::test]
    async fn cancelled_waiter_keeps_call_id_reserved_until_a_late_result() {
        let broker = Arc::new(bound_test_broker());
        let (outbound_tx, mut outbound_rx) = mpsc::channel(dispatch::CAPACITY);
        broker
            .attach("device-1", "session-1", &extension_hello(), outbound_tx)
            .unwrap();
        let surface = broker.surface_ref().unwrap();
        let request = BrowserActionRequest {
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            call_id: "call-cancelled-waiter".into(),
            action: BrowserAction::OpenPage {
                target: BrowserNavigationTarget {
                    url: "https://mail.google.com/mail/u/0/".into(),
                    origin: BrowserOrigin {
                        kind: BrowserOriginKind::Https,
                        host_ascii: "mail.google.com".into(),
                        port: 443,
                    },
                },
            },
        };
        let task_broker = Arc::clone(&broker);
        let task_surface = surface.clone();
        let task_request = request.clone();
        let task =
            tokio::spawn(async move { task_broker.execute(&task_surface, &task_request).await });
        let _: BrowserExtensionRequest =
            serde_json::from_str(&outbound_rx.recv().await.unwrap()).unwrap();

        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(
            broker.execute(&surface, &request).await,
            Err(BrowserExtensionBridgeError::DuplicateRequest)
        );

        broker.complete(BrowserExtensionResponse {
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            message_type: BrowserExtensionResponseType::Response,
            request_id: request.call_id.clone(),
            ok: false,
            result: None,
            error_code: Some("late_after_cancel".into()),
        });
        assert!(
            !broker
                .state
                .lock()
                .unwrap()
                .pending
                .contains_key(&request.call_id)
        );
    }

    #[tokio::test]
    async fn disconnect_fails_the_pending_call_and_invalidates_its_surface() {
        for started in [false, true] {
            let broker = Arc::new(bound_test_broker());
            let (outbound_tx, mut outbound_rx) = mpsc::channel(dispatch::CAPACITY);
            let revision = broker
                .attach("device-1", "session-1", &extension_hello(), outbound_tx)
                .unwrap();
            let surface = broker.surface_ref().unwrap();
            let request = BrowserActionRequest {
                schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
                call_id: "call-disconnect".into(),
                action: BrowserAction::OpenPage {
                    target: BrowserNavigationTarget {
                        url: "https://mail.google.com/mail/u/0/".into(),
                        origin: BrowserOrigin {
                            kind: BrowserOriginKind::Https,
                            host_ascii: "mail.google.com".into(),
                            port: 443,
                        },
                    },
                },
            };
            let task_broker = Arc::clone(&broker);
            let task_surface = surface.clone();
            let task_request = request.clone();
            let task =
                tokio::spawn(
                    async move { task_broker.execute(&task_surface, &task_request).await },
                );
            let outbound = outbound_rx.recv().await.unwrap();
            if started {
                assert!(outbound.try_begin());
            }

            broker.detach(revision);
            assert_eq!(
                task.await.unwrap(),
                Err(if started {
                    BrowserExtensionBridgeError::Disconnected
                } else {
                    BrowserExtensionBridgeError::NotSubmitted(Box::new(
                        BrowserExtensionBridgeError::Disconnected,
                    ))
                })
            );
            assert_eq!(
                broker.preflight(&surface, &request),
                Err(BrowserExtensionBridgeError::StaleSurface)
            );
            assert!(!outbound.try_begin());
        }
    }

    #[tokio::test]
    async fn distinct_pages_remain_independently_addressable() {
        let broker = Arc::new(bound_test_broker());
        let (outbound_tx, mut outbound_rx) = mpsc::channel(dispatch::CAPACITY);
        broker
            .attach("device-1", "session-1", &extension_hello(), outbound_tx)
            .unwrap();
        let surface = broker.surface_ref().unwrap();

        let mut pages = Vec::new();
        for (index, host) in ["mail.google.com", "app.slack.com"].into_iter().enumerate() {
            let call_id = format!("call-page-{index}");
            let request = BrowserActionRequest {
                schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
                call_id: call_id.clone(),
                action: BrowserAction::OpenPage {
                    target: BrowserNavigationTarget {
                        url: format!("https://{host}/"),
                        origin: BrowserOrigin {
                            kind: BrowserOriginKind::Https,
                            host_ascii: host.into(),
                            port: 443,
                        },
                    },
                },
            };
            let task_broker = Arc::clone(&broker);
            let task_surface = surface.clone();
            let task =
                tokio::spawn(async move { task_broker.execute(&task_surface, &request).await });
            let _ = outbound_rx.recv().await.unwrap();
            broker.complete(BrowserExtensionResponse {
                schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
                message_type: BrowserExtensionResponseType::Response,
                request_id: call_id,
                ok: true,
                result: Some(serde_json::json!({
                    "page": {
                        "page_id": format!("tab-{index}"),
                        "page_incarnation": format!("document-{index}"),
                        "origin": {
                            "kind": "https",
                            "host_ascii": host,
                            "port": 443
                        },
                        "document_revision": 1,
                        "url_sha256": format!("{:064x}", index + 1)
                    }
                })),
                error_code: None,
            });
            pages.push(task.await.unwrap().unwrap().page);
        }

        assert_eq!(broker.state.lock().unwrap().pages.len(), 2);
        for (index, page) in pages.into_iter().enumerate() {
            let request = BrowserActionRequest {
                schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
                call_id: format!("snapshot-{index}"),
                action: BrowserAction::TakeSnapshot {
                    page,
                    max_elements: 64,
                },
            };
            broker.preflight(&surface, &request).unwrap();
        }
    }

    #[tokio::test]
    async fn ipc_session_attaches_ignores_keepalive_and_round_trips_open_action() {
        #[cfg(unix)]
        let dir = private_test_directory();
        #[cfg(unix)]
        let endpoint = dir.path().join("bridge.sock").to_str().unwrap().to_owned();
        #[cfg(target_os = "windows")]
        let endpoint = format!(r"\\.\pipe\lcxbox-browser-session-{}", uuid::Uuid::new_v4());

        let broker = Arc::new(bound_test_broker());
        let listener = ipc_transport::bind_endpoint(&endpoint).unwrap();
        #[cfg(target_os = "linux")]
        {
            // The fixture has a fixed binding, independent of the current logind session.
            let mut listener = listener;
            let broker = Arc::clone(&broker);
            tokio::spawn(async move {
                let stream = listener.accept().await.unwrap();
                run_bound_ipc_session(
                    broker,
                    Arc::new("device-1".into()),
                    "session-1".into(),
                    stream,
                )
                .await;
            });
        }
        #[cfg(not(target_os = "linux"))]
        spawn_ipc_listener(
            Arc::clone(&broker),
            "device-1".into(),
            "session-1".into(),
            listener,
        );

        let client = ipc_transport::connect_endpoint(&endpoint).await.unwrap();
        round_trip_open_action(broker, client, false).await;
    }

    #[tokio::test]
    async fn ipc_session_retains_a_partial_keepalive_across_an_outbound_action() {
        let broker = Arc::new(bound_test_broker());
        // Writing the fifth byte requires the reader to consume the four-byte header.
        let (client, server) = tokio::io::duplex(4);
        tokio::spawn(run_bound_ipc_session(
            Arc::clone(&broker),
            Arc::new("device-1".into()),
            "session-1".into(),
            server,
        ));
        round_trip_open_action(broker, client, true).await;
    }

    async fn round_trip_open_action(
        broker: Arc<BrowserExtensionBroker>,
        mut client: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
        split_keepalive: bool,
    ) {
        use tokio::io::AsyncWriteExt;
        let hello = serde_json::to_vec(&extension_hello()).unwrap();
        ipc_transport::write_frame(&mut client, &hello)
            .await
            .unwrap();
        let ack_raw = ipc_transport::read_frame(&mut client)
            .await
            .unwrap()
            .unwrap();
        let ack: serde_json::Value = serde_json::from_slice(&ack_raw).unwrap();
        assert_eq!(ack["type"], "hello_ack");

        let keepalive = br#"{"schema_version":1,"type":"keepalive"}"#;
        if split_keepalive {
            client
                .write_all(&(keepalive.len() as u32).to_le_bytes())
                .await
                .unwrap();
            client.write_all(&keepalive[..1]).await.unwrap();
        } else {
            ipc_transport::write_frame(&mut client, keepalive)
                .await
                .unwrap();
        }

        let surface = broker.surface_ref().unwrap();
        let request = BrowserActionRequest {
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            call_id: "call-ipc-1".into(),
            action: BrowserAction::OpenPage {
                target: BrowserNavigationTarget {
                    url: "https://example.test/".into(),
                    origin: BrowserOrigin {
                        kind: BrowserOriginKind::Https,
                        host_ascii: "example.test".into(),
                        port: 443,
                    },
                },
            },
        };
        let task_broker = Arc::clone(&broker);
        let task_surface = surface.clone();
        let task_request = request.clone();
        let task =
            tokio::spawn(async move { task_broker.execute(&task_surface, &task_request).await });

        let outbound_raw = ipc_transport::read_frame(&mut client)
            .await
            .unwrap()
            .unwrap();
        let outbound: serde_json::Value = serde_json::from_slice(&outbound_raw).unwrap();
        assert_eq!(outbound["request_id"], "call-ipc-1");
        if split_keepalive {
            client.write_all(&keepalive[1..]).await.unwrap();
        }

        let reply = serde_json::json!({
            "schema_version": BROWSER_CONTROL_SCHEMA_VERSION,
            "type": "response",
            "request_id": "call-ipc-1",
            "ok": true,
            "result": {
                "page": {
                    "page_id": "tab-42",
                    "page_incarnation": "doc-42",
                    "origin": {
                        "kind": "https",
                        "host_ascii": "example.test",
                        "port": 443
                    },
                    "document_revision": 1,
                    "url_sha256": "a".repeat(64)
                }
            },
            "error_code": null
        });
        ipc_transport::write_frame(&mut client, &serde_json::to_vec(&reply).unwrap())
            .await
            .unwrap();

        let opened = task.await.unwrap().unwrap();
        assert_eq!(opened.page.page_id, "tab-42");
    }

    #[test]
    fn extension_reconnect_invalidates_the_previous_surface() {
        let broker = bound_test_broker();
        let (first_sender, _first_receiver) = mpsc::channel(dispatch::CAPACITY);
        broker
            .attach("device-1", "session-1", &extension_hello(), first_sender)
            .unwrap();
        let old_surface = broker.surface_ref().unwrap();

        let mut reconnected = extension_hello();
        reconnected.profile_incarnation = "profile-2".into();
        let (second_sender, _second_receiver) = mpsc::channel(dispatch::CAPACITY);
        broker
            .attach("device-1", "session-1", &reconnected, second_sender)
            .unwrap();
        let new_surface = broker.surface_ref().unwrap();
        let request = BrowserActionRequest {
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            call_id: "call-after-reconnect".into(),
            action: BrowserAction::OpenPage {
                target: BrowserNavigationTarget {
                    url: "https://mail.google.com/mail/u/0/".into(),
                    origin: BrowserOrigin {
                        kind: BrowserOriginKind::Https,
                        host_ascii: "mail.google.com".into(),
                        port: 443,
                    },
                },
            },
        };

        assert_ne!(old_surface, new_surface);
        assert_eq!(
            broker.preflight(&old_surface, &request),
            Err(BrowserExtensionBridgeError::StaleSurface)
        );
        broker.preflight(&new_surface, &request).unwrap();
    }

    #[test]
    fn surface_is_stable_until_disconnect_and_never_shared_between_workers() {
        let broker = bound_test_broker();
        let (sender, _receiver) = mpsc::channel(dispatch::CAPACITY);
        broker
            .attach("device-1", "session-1", &extension_hello(), sender)
            .unwrap();
        let surface = broker.surface_ref().unwrap();
        assert_eq!(broker.surface_ref().unwrap(), surface);
        let mut forged = surface.clone();
        forged.snapshot_id.push_str("-forged");
        let request = BrowserActionRequest {
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            call_id: "call-on-surface".into(),
            action: BrowserAction::OpenPage {
                target: BrowserNavigationTarget {
                    url: "https://mail.google.com/".into(),
                    origin: BrowserOrigin {
                        kind: BrowserOriginKind::Https,
                        host_ascii: "mail.google.com".into(),
                        port: 443,
                    },
                },
            },
        };

        broker.preflight(&surface, &request).unwrap();
        assert_eq!(
            broker.preflight(&forged, &request),
            Err(BrowserExtensionBridgeError::StaleSurface)
        );
        let other = bound_test_broker();
        let (sender, _receiver) = mpsc::channel(dispatch::CAPACITY);
        other
            .attach("device-1", "session-1", &extension_hello(), sender)
            .unwrap();
        assert_ne!(other.surface_ref().unwrap(), surface);
        assert_eq!(
            other.preflight(&surface, &request),
            Err(BrowserExtensionBridgeError::StaleSurface)
        );
        broker.reset_worker_incarnation();
        assert!(broker.surface_ref().is_none());
        assert_eq!(
            broker.preflight(&surface, &request),
            Err(BrowserExtensionBridgeError::StaleSurface)
        );
    }

    #[test]
    fn preflight_canonicalizes_only_a_model_mutated_adapter() {
        let broker = bound_test_broker();
        let (sender, _receiver) = mpsc::channel(dispatch::CAPACITY);
        broker
            .attach("device-1", "session-1", &extension_hello(), sender)
            .unwrap();
        let surface = broker.surface_ref().unwrap();
        let authoritative = page();
        broker
            .state
            .lock()
            .unwrap()
            .pages
            .insert(authoritative.page_id.clone(), authoritative.clone());

        let mut candidate = authoritative.clone();
        candidate.adapter.adapter_version = "model-altered-version".into();
        let mut request = BrowserActionRequest {
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            call_id: "call-adapter-canonicalization".into(),
            action: BrowserAction::TakeSnapshot {
                page: candidate,
                max_elements: 64,
            },
        };
        broker.preflight(&surface, &request).unwrap();

        if let BrowserAction::TakeSnapshot { page, .. } = &mut request.action {
            page.document_revision += 1;
        }
        assert_eq!(
            broker.preflight(&surface, &request),
            Err(BrowserExtensionBridgeError::StaleSurface)
        );
    }

    #[test]
    fn page_identity_excludes_adapter_but_includes_observation_identity() {
        let authoritative = page();
        let mut candidate = authoritative.clone();
        candidate.adapter.adapter_version = "model-altered-version".into();
        assert!(same_page_identity(&candidate, &authoritative));

        candidate.page_incarnation = "different-document".into();
        assert!(!same_page_identity(&candidate, &authoritative));
        candidate = authoritative.clone();
        candidate.url_sha256 = "b".repeat(64);
        assert!(!same_page_identity(&candidate, &authoritative));
        candidate = authoritative.clone();
        candidate.observed_at_unix_ms += 1;
        assert!(!same_page_identity(&candidate, &authoritative));
    }

    #[tokio::test]
    async fn issued_calls_ring_evicts_completed_ids_past_limit_without_wedging() {
        let broker = Arc::new(bound_test_broker());
        let (outbound_tx, mut outbound_rx) = mpsc::channel(dispatch::CAPACITY);
        let revision = broker
            .attach("device-1", "session-1", &extension_hello(), outbound_tx)
            .unwrap();
        let responder = tokio::spawn(async move {
            while let Some(outbound) = outbound_rx.recv().await {
                assert!(outbound.try_begin());
                let _: BrowserExtensionRequest = serde_json::from_str(&outbound).unwrap();
            }
        });
        let surface = broker.surface_ref().unwrap();
        // Pre-seed MAX_CALL_IDS completed entries; the very next dispatch must
        // evict the oldest completed entry instead of returning Busy forever.
        {
            let mut state = broker.state.lock().unwrap();
            for i in 0..dispatch::MAX_CALL_IDS {
                let id = format!("old-{i}");
                state.issued_calls.insert(id.clone());
                state.issued_call_order.push_back(id);
            }
        }
        let request = BrowserActionRequest {
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            call_id: "fresh-call".into(),
            action: BrowserAction::OpenPage {
                target: BrowserNavigationTarget {
                    url: "https://example.com/".into(),
                    origin: BrowserOrigin {
                        kind: BrowserOriginKind::Https,
                        host_ascii: "example.com".into(),
                        port: 443,
                    },
                },
            },
        };
        let broker_complete = Arc::clone(&broker);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            broker_complete.complete_for_revision(
                revision,
                BrowserExtensionResponse {
                    schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
                    message_type: BrowserExtensionResponseType::Response,
                    request_id: "fresh-call".into(),
                    ok: false,
                    result: None,
                    error_code: Some("extension_test_done".into()),
                },
            );
        });
        let result = broker.execute(&surface, &request).await;
        // Eviction succeeded: we reached extension execution rather than Busy.
        assert!(
            !matches!(result, Err(BrowserExtensionBridgeError::Busy)),
            "unexpected Busy after evicting completed call IDs: {result:?}"
        );
        // The oldest ID was evicted while the recent call ID stays duplicate-guarded.
        assert!(
            !broker.state.lock().unwrap().issued_calls.contains("old-0"),
            "expected oldest completed call ID to be evicted"
        );
        assert_eq!(
            broker.execute(&surface, &request).await,
            Err(BrowserExtensionBridgeError::DuplicateRequest)
        );
        responder.abort();
    }
}
