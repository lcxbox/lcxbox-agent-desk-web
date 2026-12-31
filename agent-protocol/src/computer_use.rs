//! Provider-neutral Computer Use protocol types.
//!
//! Observation stays on the read-only [`crate::OperationInput::ReadContext`]
//! lane. A model may produce a [`ComputerActionDraft`], but only the
//! orchestrator can turn an approved draft into a [`SealedComputerActionPlan`].
//! The two types are intentionally unrelated on the wire: no `approved` boolean
//! can upgrade model output into something a worker will execute.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use wincode::{SchemaRead, SchemaWrite};

pub mod office_batch;
pub mod table;
pub mod wayland_output;
pub use wayland_output::{OutputFrameBinding, WaylandOutputInputAction};

use crate::{
    Capability, RiskLevel,
    browser_control::{BrowserAction, BrowserActionRequest, BrowserActionResult},
    communication::{CommunicationDraftHandoff, OutlookNewComposeHandoffRequest},
    data_lineage::ContentRef,
};

pub const COMPUTER_USE_SCHEMA_VERSION: u16 = 4;
pub const MAX_UI_ACTION_STEPS: usize = 20;
pub const MAX_BACKGROUND_INPUT_STEPS: usize = 64;
pub const MAX_COMPUTER_ACTIONS: usize = MAX_BACKGROUND_INPUT_STEPS;
pub const MAX_COMPUTER_ACTION_PLAN_BYTES: usize = 256 * 1024;
pub const MAX_COMPUTER_ACTION_TIMEOUT_MS: u32 = 120_000;
pub const MAX_COMPUTER_USE_READINESS_ENTRIES: usize = 64;
pub const MAX_COMPUTER_USE_READINESS_BYTES: usize = 64 * 1024;
pub const MAX_COMPUTER_USE_INSPECT_BYTES: u32 = 1024 * 1024;
pub const MAX_COMPUTER_USE_INSPECT_NODES: u32 = 4096;
pub const MAX_LIVE_DOCUMENT_TEXT_BYTES: usize = 64 * 1024;
pub const MAX_LIVE_SPREADSHEET_CELL_BYTES: usize = 16 * 1024;
pub const MAX_LIVE_SPREADSHEET_FORMULA_BYTES: usize = 4 * 1024;
pub const MAX_RAW_INPUT_TEXT_BYTES: usize = 512;
pub const MAX_RAW_INPUT_SCROLL_DELTA: i32 = 1200;
pub const MAX_STAGED_ACTION_PAYLOAD_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_STAGED_ACTION_CHUNK_RAW_BYTES: usize = 512 * 1024;
pub const MAX_SKILL_BUNDLE_PREVIEW_PATHS: usize = 32;

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ObjectKind {
    DesktopSession,
    Application,
    Window,
    UiElement,
    Document,
    Worksheet,
    Range,
    Presentation,
    Slide,
    Shape,
    File,
    Directory,
    TerminalOutput,
    BrowserSurface,
    DesktopOutput,
    ApplicationLaunchTarget,
}

impl ObjectKind {
    pub fn is_lifecycle_bound(self) -> bool {
        matches!(
            self,
            Self::DesktopSession
                | Self::Application
                | Self::Window
                | Self::UiElement
                | Self::DesktopOutput
                | Self::ApplicationLaunchTarget
                | Self::Directory
        )
    }
}

/// Device-issued reference to an observed object. Object references follow
/// native lifetimes, worker incarnations, or bounded device-side stores.
///
/// `token` is opaque to the model and must bind the native locator,
/// interactive-session incarnation, adapter version, snapshot generation and
/// fingerprint in the device-side reference store. Native handles, process ids,
/// paths and coordinates are never authoritative wire inputs.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ObjectRef {
    pub token: String,
    pub snapshot_id: String,
    pub object_kind: ObjectKind,
}

impl std::fmt::Debug for ObjectRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectRef")
            .field("token", &"[redacted]")
            .field("snapshot_id", &self.snapshot_id)
            .field("object_kind", &self.object_kind)
            .finish()
    }
}

pub const WINDOWS_RAW_INPUT_ADAPTER_VERSION: &str = "windows-sendinput-single-step/v1";
pub const MACOS_RAW_INPUT_ADAPTER_VERSION: &str = "macos-cgevent-single-step/v1";

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ComputerUseAdapterKind {
    WindowsUia,
    WindowsRawInput,
    MacosBackgroundInput,
    MacosAccessibility,
    OfficeExcel,
    OfficePowerPoint,
    IworkNumbers,
    IworkPages,
    IworkKeynote,
    FileSystem,
    Terminal,
    ScreenCapture,
    SystemDiagnostics,
    BrowserExtension,
    OutlookNewMailto,
    OfficeWord,
    LinuxAtspi,
    LinuxWaylandOutput,
    NativeApplication,
    DocumentConversion,
    MacosRawInput,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ComputerUseAdapterRef {
    pub kind: ComputerUseAdapterKind,
    pub version: String,
}

// ============================ Read-only observation ============================

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct DesktopSessionInspectParams {
    pub include_active_application: bool,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct DesktopSessionInspectOutput {
    pub session: ObjectRef,
    pub os: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_application: Option<ObjectRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_application_name: Option<String>,
    /// Complete list of currently attached screenshot targets. No pixels.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub displays: Vec<ScreenCaptureDisplay>,
    /// Enumeration failure is distinct from a successfully observed empty list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_list_error: Option<String>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ScreenCaptureDisplay {
    /// Opaque reference; copy this exact value into desktop_capture_screen.display.
    pub display: String,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
}

/// UI reading scope; menus are opt-in and can be requested independently.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum UiInspectScope {
    #[default]
    Content,
    Menus,
    All,
}

/// A single pattern matches individual native fields and control-type aliases.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct UiInspectQuery {
    /// Worker-issued native element identity; independent of snapshot/grant expiry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default = "crate::default_regex")]
    pub regex: bool,
    #[serde(default)]
    pub case_sensitive: bool,
    /// Case-insensitive role alternatives (OR within `roles`, AND with `queries` / `element_id`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<String>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum UiWaitCondition {
    Appeared,
    Enabled,
    ToggleIs,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct UiWait {
    pub condition: UiWaitCondition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desired: Option<bool>,
    #[serde(default = "default_wait_ms")]
    pub timeout_ms: u32,
}

const fn default_wait_ms() -> u32 {
    2000
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum UiWaitStatus {
    Matched,
    TimedOut,
    Indeterminate,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct UiWaitReport {
    pub status: UiWaitStatus,
    pub samples: u32,
    pub visited_nodes: u32,
    pub read_bytes: u32,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct UiInspectParams {
    /// Host-bound lifecycle checks. Never exposed as model input.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retirement_candidates: Vec<UiRetirementTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<UiWait>,
    /// Explicit opt-in to bounded enumeration when no selection is supplied.
    #[serde(default)]
    pub allow_unfiltered: bool,
    /// Fold large collection subtrees; query and element_only override this.
    #[serde(default)]
    pub overview: bool,
    #[serde(default)]
    pub query: Option<UiInspectQuery>,
    /// Return only the selected element when true; otherwise inspect its subtree.
    #[serde(default)]
    pub element_only: bool,
    /// Select ordinary UI, menus only, or both.
    #[serde(default)]
    pub scope: UiInspectScope,
    /// Inspect only the current keyboard-focused element within the bounded scope.
    #[serde(default)]
    pub focused_only: bool,
    pub root: Option<ObjectRef>,
    pub max_depth: u16,
    pub max_nodes: u32,
    pub max_bytes: u32,
}

/// Application activation state, independent of individual window minimization.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ApplicationState {
    Foreground,
    Background,
    Hidden,
}

impl ApplicationState {
    pub fn from_native_flags(hidden: bool, active: bool) -> Self {
        if hidden {
            Self::Hidden
        } else if active {
            Self::Foreground
        } else {
            Self::Background
        }
    }
}

/// Visible bounds in original window screenshot pixels, with a top-left origin.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct UiNodeBounds {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum UiLocationStatus {
    Available,
    Hidden,
    OutsideVisibleArea,
    Unavailable,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct UiNodeLocation {
    pub status: UiLocationStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<ObjectRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<UiNodeBounds>,
}

impl UiNodeLocation {
    pub fn is_default_unavailable(&self) -> bool {
        self.status == UiLocationStatus::Unavailable
            && self.window.is_none()
            && self.bounds.is_none()
    }
}

impl Default for UiNodeLocation {
    fn default() -> Self {
        Self {
            status: UiLocationStatus::Unavailable,
            window: None,
            bounds: None,
        }
    }
}

/// Native evidence for the enabled property, independent of action support.
#[derive(
    Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum UiEnabledState {
    Enabled,
    Disabled,
    Unsupported,
    Unknown,
}

impl UiEnabledState {
    pub fn from_bool(value: bool) -> Self {
        if value { Self::Enabled } else { Self::Disabled }
    }

    /// Only positive native evidence may substitute for an unavailable property.
    pub fn check_action(
        self,
        adapter: Option<ComputerUseAdapterKind>,
        protected: bool,
        supported: bool,
    ) -> Result<(), &'static str> {
        if protected {
            return Err("Protected control");
        }
        match self {
            Self::Disabled => return Err("Control is disabled"),
            Self::Unknown => return Err("Control enabled state is unknown"),
            Self::Unsupported
                if !matches!(
                    adapter,
                    Some(
                        ComputerUseAdapterKind::MacosAccessibility
                            | ComputerUseAdapterKind::WindowsUia
                    )
                ) =>
            {
                return Err("Control enabled state is unknown");
            }
            _ => {}
        }
        if !supported {
            return Err("Control does not support this action");
        }
        Ok(())
    }
}

/// Shape of a focused text control's selection. Never carries the selected text or offsets.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum UiTextSelection {
    Caret,
    Range,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct UiRangeValue {
    pub value: f64,
    pub minimum: f64,
    pub maximum: f64,
    pub read_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub small_change: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub large_change: Option<f64>,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum UiExpansionState {
    Collapsed,
    Expanded,
    PartiallyExpanded,
    Leaf,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
pub struct UiNodeProjection {
    #[serde(
        default,
        skip_serializing_if = "UiNodeLocation::is_default_unavailable"
    )]
    pub location: UiNodeLocation,
    /// Present on application catalog nodes when native state is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub application_state: Option<ApplicationState>,
    /// Direct or visible child items folded out of this overview collection node.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub collapsed_children: u32,
    /// Device-bounded, non-sensitive named ancestor labels from outer container to parent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ancestor_path: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_id: Option<String>,
    pub object_ref: ObjectRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_index: Option<u32>,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Never contains a password/secure-field value. Adapters omit the value
    /// and set `is_protected` instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    pub is_protected: bool,
    pub enabled: UiEnabledState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toggle_state: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<UiRangeValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expansion: Option<UiExpansionState>,
    /// Native control focus in this observation, independent of the foreground application.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focused: Option<bool>,
    /// Native item selection, independent of toggle state and text ranges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_selection: Option<UiTextSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editable: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_actions: Vec<UiSemanticActionKind>,
}

/// A short-lived window reference surfaced only so the authenticated owner can
/// choose the exact window that a later screenshot may contain. The title is
/// display metadata; only `object_ref` is authoritative.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct UiWindowProjection {
    pub object_ref: ObjectRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

pub const MAX_ANCESTOR_DEPTH: u32 = 32;
pub const MAX_ANCESTOR_LABELS: u32 = 8;
pub const MAX_CONTEXT_ANCESTORS: u32 = 3;

/// A display range whose reference is only valid as a subsequent UI query root.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct UiContextAncestor {
    pub object_ref: ObjectRef,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Indices are local to one observation. Focus denotes the separate focus node.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum UiContextItem {
    Node(u32),
    Ancestor(u32),
    Focus,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct UiContextEdge {
    pub child: UiContextItem,
    pub parent: UiContextItem,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
pub struct UiInspectOutput {
    /// Confirmed subset of the request's lifecycle checks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retirements: Vec<UiRetirementTarget>,
    /// Opaque native owner for all controls in this observation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub application_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<UiWaitReport>,
    pub adapter: ComputerUseAdapterRef,
    pub nodes: Vec<UiNodeProjection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub application_state: Option<ApplicationState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_node: Option<Box<UiNodeProjection>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_ancestors: Vec<UiContextAncestor>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_edges: Vec<UiContextEdge>,
    /// macOS AX windows that the owner may explicitly attach to Device
    /// Agent context. Empty on adapters that do not implement a window
    /// selector.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owner_selectable_windows: Vec<UiWindowProjection>,
    pub truncated: bool,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct LiveDocumentInspectParams {
    /// Optional fresh edge-issued target. `None` requests the current object;
    /// native locators and paths are never accepted from the caller.
    pub target: Option<ObjectRef>,
    pub max_bytes: u32,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct DocumentFileInspectParams {
    pub file: Option<ObjectRef>,
    pub slide_number: Option<u32>,
    pub max_bytes: u32,
}

/// Explicit file batch selection, independent of any active Office document.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct SpreadsheetCopyInspectParams {
    /// Filled by the central host from the authoritative owner selection.
    pub file: Option<ObjectRef>,
    pub sheet_name: String,
    pub address: String,
    pub max_bytes: u32,
}

impl SpreadsheetCopyInspectParams {
    pub fn validate_selection(&self) -> Result<(), &'static str> {
        if self
            .file
            .as_ref()
            .is_some_and(|f| f.object_kind != ObjectKind::File)
            || self.sheet_name.is_empty()
            || self.sheet_name.chars().count() > 31
            || self
                .sheet_name
                .chars()
                .any(|c| c.is_control() || "[]:*?/\\".contains(c))
            || !(1024..=65536).contains(&self.max_bytes)
        {
            return Err("invalid Excel batch file, sheet or output budget");
        }
        let split = self
            .address
            .bytes()
            .take_while(u8::is_ascii_uppercase)
            .count();
        if split == 0 || split > 3 || split == self.address.len() {
            return Err("Excel batch requires a canonical A1 cell address");
        }
        let (column, row) = self.address.split_at(split);
        let column = column
            .bytes()
            .fold(0u32, |n, c| n * 26 + u32::from(c - b'A' + 1));
        if row.starts_with('0')
            || !row.bytes().all(|c| c.is_ascii_digit())
            || column > 16384
            || row.parse::<u32>().ok().is_none_or(|r| r > 1_048_576)
        {
            return Err("Excel batch cell address exceeds worksheet bounds");
        }
        Ok(())
    }
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum LiveDocumentProjection {
    Spreadsheet {
        document: ObjectRef,
        worksheet: ObjectRef,
        range: ObjectRef,
        sheet_name: String,
        table_name: String,
        address: String,
        value: String,
        formula: Option<String>,
        formatted_value: String,
    },
    Document {
        document: ObjectRef,
        body_text: String,
        body_sha256: String,
    },
    Presentation {
        presentation: ObjectRef,
        slide: ObjectRef,
        slide_number: i64,
        title: String,
        presenter_notes: String,
    },
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct LiveDocumentInspectOutput {
    pub snapshot_id: String,
    pub adapter: ComputerUseAdapterRef,
    pub projection: LiveDocumentProjection,
    /// Present only when the provider opened an explicit owner-selected native
    /// file instead of the interactive front document.
    pub batch_source: Option<BatchDocumentSourceProjection>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct BatchDocumentSourceProjection {
    pub file: ObjectRef,
    pub display_name: String,
    pub byte_len: u64,
    pub sha256: String,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct VerifiedSessionFile {
    pub file_name: String,
    pub size_bytes: u64,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FileDirectoryResolveParams {
    /// Resolve only the parent identity for one exclusive create.
    CreationParent {
        path: String,
        name: String,
    },
    Path {
        path: String,
    },
    /// The parent's approved canonical path is a scheduling hint for macOS.
    Child {
        parent: ObjectRef,
        parent_path: String,
        name: String,
    },
    /// Resolve an existing device upload directory for a conversation and stat
    /// each expected leaf file without following symlinks or hashing content.
    AgentSession {
        session_key: String,
        expected_files: Vec<String>,
    },
}

impl From<&str> for FileDirectoryResolveParams {
    fn from(path: &str) -> Self {
        Self::Path { path: path.into() }
    }
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct FileDirectoryResolveOutput {
    pub canonical_path: String,
    pub directory: ObjectRef,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verified_files: Vec<VerifiedSessionFile>,
}

pub const MAX_RELATIVE_PATH_BYTES: usize = 1024;
pub const MAX_RELATIVE_PATH_SEGMENTS: usize = 32;
pub const MAX_INSPECT_FILES_DEPTH: u8 = 8;
pub const MAX_FILE_SEARCH_DEPTH: u8 = 16;
pub const MAX_FILE_SEARCH_MATCHES: u32 = 200;
pub const MAX_FILE_SEARCH_OUTPUT_BYTES: u32 = 64 * 1024;
pub const MAX_FILE_SEARCH_QUERY_BYTES: usize = 512;

/// Validates a model- or caller-supplied POSIX relative path inside an
/// approved conversation directory. Rejects empty paths, leading/trailing `/`,
/// empty `//` segments, `\`, `:`, NUL/control chars, `.`/`..` segments, and
/// segments ending with `.` or space (Windows normalization / 8.3 bypass guards).
pub fn validate_relative_path(path: &str) -> Result<Vec<&str>, &'static str> {
    if path.is_empty() || path.len() > MAX_RELATIVE_PATH_BYTES {
        return Err("relative_path must be 1..=1024 UTF-8 bytes");
    }
    if path.starts_with('/') || path.ends_with('/') {
        return Err("relative_path must not start or end with '/'");
    }
    if path
        .chars()
        .any(|c| c == '\0' || c.is_control() || c == '\\' || c == ':')
    {
        return Err("relative_path contains forbidden characters");
    }
    let segments: Vec<&str> = path.split('/').collect();
    if segments.len() > MAX_RELATIVE_PATH_SEGMENTS {
        return Err("relative_path exceeds 32 segments");
    }
    for seg in &segments {
        if seg.is_empty() || *seg == "." || *seg == ".." {
            return Err("relative_path contains invalid path segment");
        }
        if seg.ends_with('.') || seg.ends_with(' ') {
            return Err("relative_path segment must not end with '.' or space");
        }
    }
    Ok(segments)
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct DirectoryQuery {
    pub query: String,
    pub regex: bool,
    pub case_sensitive: bool,
    pub query_target: DirectoryQueryTarget,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum DirectoryQueryTarget {
    #[default]
    Name,
    RelativePath,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct FileMetadataInspectParams {
    pub roots: Vec<ObjectRef>,
    pub max_entries: u32,
    pub max_bytes: u32,
    /// List immediate children when a selected root is a directory. The edge
    /// never follows a child directory and never accepts a model-provided path.
    #[serde(default)]
    pub enumerate_directories: bool,
    /// Optional, case-insensitive file extensions (including the leading dot)
    /// used to filter immediate file children. Directories are omitted when
    /// any file filter is active. The edge validates this list again.
    #[serde(default)]
    pub file_extensions: Vec<String>,
    #[serde(default)]
    pub min_file_bytes: Option<u64>,
    #[serde(default)]
    pub max_file_bytes: Option<u64>,
    /// Inclusive RFC3339 modification-time bounds for immediate file children.
    #[serde(default)]
    pub modified_after: Option<String>,
    #[serde(default)]
    pub modified_before: Option<String>,
    pub query: Option<DirectoryQuery>,
    /// Opt into bounded best-effort pagination of one selected directory.
    #[serde(default)]
    pub paginate: bool,
    /// Device-issued opaque continuation, never a path or directory selector.
    #[serde(default)]
    pub cursor: Option<String>,
    /// Optional relative subdirectory inside the approved root (`/`-separated).
    #[serde(default)]
    pub relative_path: Option<String>,
    /// Optional BFS depth (`1..=8`, defaults to `1`). When `> 1`, returns
    /// metadata-only subtree entries without minting per-file handles.
    #[serde(default)]
    pub max_depth: Option<u8>,
    /// Include built-in noisy build/dependency directories when traversing `max_depth > 1`.
    #[serde(default)]
    pub include_ignored_dirs: bool,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct FileMetadataProjection {
    pub object_ref: ObjectRef,
    pub display_name: String,
    pub is_directory: bool,
    pub byte_len: Option<u64>,
    pub modified_at: Option<String>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct DirectoryEntryProjection {
    /// Lossless direct-child name; absent when the native name cannot be represented
    /// or when browsing a nested/recursive subtree (`object_ref` omitted).
    #[serde(default)]
    pub exact_name: Option<String>,
    /// POSIX relative path from the approved root directory (`dN`), when applicable.
    #[serde(default)]
    pub relative_path: Option<String>,
    /// Device-issued regular-file identity; never authorizes reading or writing.
    pub object_ref: Option<ObjectRef>,
    pub parent_snapshot_id: String,
    pub display_name: String,
    pub is_directory: bool,
    pub byte_len: Option<u64>,
    pub modified_at: Option<String>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct FileMetadataInspectOutput {
    pub snapshot_id: String,
    pub entries: Vec<FileMetadataProjection>,
    /// Metadata-only, immediate children of explicitly selected directories.
    /// A regular-file reference may be supplied by supported native adapters;
    /// subsequent content reads and mutations require their own exact grants.
    #[serde(default)]
    pub directory_entries: Vec<DirectoryEntryProjection>,
    pub truncated: bool,
    /// Present on every best-effort page, including the final page.
    #[serde(default)]
    pub pagination_id: Option<String>,
    #[serde(default)]
    pub pagination_consistency: Option<String>,
    #[serde(default)]
    pub next_cursor: Option<String>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub enum TerminalOutputSelection {
    Pin {
        reference: ObjectRef,
        selection_id: String,
    },
    Release {
        selection_id: String,
    },
}

impl TerminalOutputSelection {
    pub fn selection_id(&self) -> &str {
        match self {
            Self::Pin { selection_id, .. } | Self::Release { selection_id } => selection_id,
        }
    }
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct TerminalOutputInspectParams {
    /// One host-owned attachment ID per selected immutable output.
    pub selection_ids: Vec<String>,
    pub roots: Vec<ObjectRef>,
    pub max_bytes: u32,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct TerminalOutputProjection {
    pub snapshot_id: String,
    pub display_summary: String,
    pub content: String,
    pub redaction_count: u32,
    /// This is a bounded recent suffix, never a complete terminal transcript.
    pub recent_tail: bool,
    /// Older bytes were discarded by the terminal capture cache.
    pub source_truncated: bool,
    /// This read's byte allowance omitted some captured bytes.
    pub read_truncated: bool,
    /// Either source capture or this read was incomplete.
    pub truncated: bool,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct TerminalOutputInspectOutput {
    pub entries: Vec<TerminalOutputProjection>,
    pub truncated: bool,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct FileContentReadParams {
    #[serde(default)]
    pub file: Option<ObjectRef>,
    #[serde(default)]
    pub directory: Option<ObjectRef>,
    #[serde(default)]
    pub relative_path: Option<String>,
    pub max_bytes: u32,
    pub selection: TextReadSelection,
}

impl FileContentReadParams {
    pub fn for_file(file: ObjectRef, max_bytes: u32, selection: TextReadSelection) -> Self {
        Self {
            file: Some(file),
            directory: None,
            relative_path: None,
            max_bytes,
            selection,
        }
    }

    pub fn for_directory_relative(
        directory: ObjectRef,
        relative_path: String,
        max_bytes: u32,
        selection: TextReadSelection,
    ) -> Self {
        Self {
            file: None,
            directory: Some(directory),
            relative_path: Some(relative_path),
            max_bytes,
            selection,
        }
    }

    pub fn target_valid(&self) -> bool {
        let by_file =
            self.file.is_some() && self.directory.is_none() && self.relative_path.is_none();
        let by_dir = self.file.is_none()
            && self
                .directory
                .as_ref()
                .is_some_and(|d| d.object_kind == ObjectKind::Directory)
            && self
                .relative_path
                .as_deref()
                .is_some_and(|path| validate_relative_path(path).is_ok());
        by_file ^ by_dir
    }
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct TextLineRange {
    pub start_line: u64,
    pub end_line: u64,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum TextSegmentEnd {
    Complete,
    Eof,
    OutOfRange,
    Budget,
    PartialLine,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct TextReadSegment {
    pub requested: TextLineRange,
    pub returned: Option<TextLineRange>,
    pub text: String,
    pub reason: TextSegmentEnd,
    pub next_start_byte: Option<u64>,
}

/// Which part of a text file one read returns. Every read reports the whole
/// file's size, line count and SHA-256.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TextReadSelection {
    /// From the start of the file.
    Whole,
    /// Lines from `start_line` (1-based); without `max_lines`, as many as
    /// fit the output budget.
    Lines {
        start_line: u64,
        max_lines: Option<u64>,
    },
    Ranges {
        ranges: Vec<TextLineRange>,
    },
    /// Continue inside one long line from a UTF-8 boundary byte offset.
    Bytes {
        start_byte: u64,
    },
    /// Line matches with surrounding context.
    Search {
        query: String,
        regex: bool,
        case_sensitive: bool,
        context_lines: u32,
        max_matches: u32,
    },
}

/// Largest file a text tool reads, edits, deletes, backs up or restores.
pub const MAX_TEXT_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Most UTF-8 bytes one text read returns.
pub const DEFAULT_TEXT_READ_OUTPUT_BYTES: u32 = 16 * 1024;
pub const MAX_TEXT_READ_OUTPUT_BYTES: u32 = 32 * 1024;
/// Most edits one text update applies.
pub const MAX_TEXT_EDITS: usize = 32;
/// Most UTF-8 bytes of any one edit field or a full replacement; the
/// canonical tool input budget is the effective bound.
pub const MAX_TEXT_CHANGE_FIELD_BYTES: usize = 64 * 1024;

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct TextReadMatch {
    /// 1-based line of the match.
    pub line: u64,
    /// Byte offset of the match in the file.
    pub byte_offset: u64,
    /// The match line with its context lines.
    pub text: String,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct FileContentReadOutput {
    pub file: ObjectRef,
    pub display_name: String,
    /// Relative POSIX path inside the approved root directory when read via `directory + relative_path`.
    #[serde(default)]
    pub relative_path: Option<String>,
    /// The selected window; empty for a search.
    pub content_utf8: String,
    /// Size and SHA-256 of the whole file.
    pub byte_len: u64,
    pub sha256: String,
    /// Lines in the whole file, counted by `\n`; a final newline adds no line.
    pub total_lines: u64,
    /// Lines covered by `content_utf8`; zero when it is empty.
    pub start_line: u64,
    pub end_line: u64,
    /// The selection did not fit the output budget.
    pub truncated: bool,
    /// Where to continue a line cut by the output budget.
    pub next_start_byte: Option<u64>,
    pub matches: Vec<TextReadMatch>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub segments: Vec<TextReadSegment>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct FileContentSearchParams {
    pub directory: ObjectRef,
    #[serde(default)]
    pub relative_path: Option<String>,
    pub query: String,
    pub regex: bool,
    pub case_sensitive: bool,
    #[serde(default)]
    pub file_extensions: Vec<String>,
    pub max_depth: u8,
    pub context_lines: u32,
    pub max_matches: u32,
    pub max_bytes: u32,
    #[serde(default)]
    pub include_ignored_dirs: bool,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct FileSearchHit {
    pub start_line: u64,
    pub line: u64,
    pub text: String,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct FileSearchFileMatches {
    pub relative_path: String,
    pub matches: Vec<FileSearchHit>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct FileContentSearchOutput {
    pub directory_snapshot_id: String,
    pub files: Vec<FileSearchFileMatches>,
    pub files_scanned: u32,
    pub files_matched: u32,
    pub skipped_credential_files: u32,
    pub skipped_binary_or_large_files: u32,
    pub truncated: bool,
    #[serde(default)]
    pub truncation_reason: Option<String>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct SpreadsheetFileInspectParams {
    pub files: Vec<ObjectRef>,
    pub max_workbooks: u32,
    pub max_sheets: u32,
    pub max_rows: u32,
    pub max_columns: u32,
    pub max_bytes: u32,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SpreadsheetCellKind {
    Blank,
    Text,
    Number,
    Boolean,
    Error,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct SpreadsheetCellProjection {
    pub row: u32,
    pub column: u32,
    pub address: String,
    pub kind: SpreadsheetCellKind,
    pub value: String,
    pub formula: Option<String>,
    pub formula_injection_candidate: bool,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct SpreadsheetSheetProjection {
    pub name: String,
    pub observed_rows: u32,
    pub observed_columns: u32,
    pub cells: Vec<SpreadsheetCellProjection>,
    pub truncated: bool,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct SpreadsheetWorkbookProjection {
    pub display_name: String,
    pub format: String,
    pub byte_len: u64,
    pub sha256: String,
    pub sheets: Vec<SpreadsheetSheetProjection>,
    pub unsupported_features: Vec<String>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct SpreadsheetFileInspectOutput {
    pub snapshot_id: String,
    pub workbooks: Vec<SpreadsheetWorkbookProjection>,
    pub truncated: bool,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct SpreadsheetMergeColumnRule {
    pub output_header: String,
    pub source_headers: Vec<String>,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SpreadsheetStatisticOperation {
    Count,
    Sum,
    Average,
    Min,
    Max,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct SpreadsheetStatisticRequest {
    pub operation: SpreadsheetStatisticOperation,
    #[serde(default)]
    pub column: Option<String>,
    #[serde(default)]
    pub group_by: Vec<String>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct SpreadsheetMergePreviewParams {
    pub files: Vec<ObjectRef>,
    pub source_sheet: Option<String>,
    pub header_row: u32,
    pub columns: Vec<SpreadsheetMergeColumnRule>,
    pub dedupe_keys: Vec<String>,
    pub statistics: Vec<SpreadsheetStatisticRequest>,
    pub max_rows: u32,
    pub max_bytes: u32,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct SpreadsheetRowSource {
    pub workbook_sha256: String,
    pub sheet_name: String,
    pub source_row: u32,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct SpreadsheetNamedValue {
    pub name: String,
    pub value: String,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct SpreadsheetStatisticResult {
    pub operation: SpreadsheetStatisticOperation,
    pub column: Option<String>,
    pub group: Vec<SpreadsheetNamedValue>,
    pub value: String,
    pub row_count: u32,
    pub skipped_non_numeric: u32,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct SpreadsheetMergePreviewOutput {
    pub preview_id: String,
    pub input_digests_sha256: Vec<String>,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub lineage: Vec<SpreadsheetRowSource>,
    pub statistics: Vec<SpreadsheetStatisticResult>,
    pub duplicate_rows_removed: u32,
    pub warnings: Vec<String>,
    pub truncated: bool,
}

// ============================ Draft and sealed mutation ============================

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum UiSemanticActionKind {
    Invoke,
    Toggle,
    Select,
    SetValue,
    SetRangeValue,
    SetExpanded,
    Scroll,
    Focus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
#[serde(tag = "kind", content = "params", rename_all = "snake_case")]
pub enum UiSemanticAction {
    Invoke,
    Toggle { desired: bool },
    Select,
    SetValue { value: String },
    SetRangeValue { value: f64 },
    SetExpanded { desired: bool },
    Scroll { horizontal: i32, vertical: i32 },
    Focus,
}

impl UiSemanticAction {
    /// Largest whole number preserved through every JSON model and approval client.
    pub const MAX_SAFE_NUMBER: i64 = 9_007_199_254_740_991;
    pub fn valid_range_target(value: f64) -> bool {
        value.abs() <= Self::MAX_SAFE_NUMBER as f64
    }
}

/// Owner-reviewed application boundary for reusable native UI operations.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct UiApplicationScope {
    pub application: ObjectRef,
    pub actions: Vec<crate::background_input::ApplicationActionKind>,
    /// Resolved from an observed application by the server, never model authority.
    #[serde(default)]
    pub application_name: Option<String>,
}

/// Exact screen geometry observed immediately before one raw-input fallback
/// step. The edge re-resolves the owner-selected display and foreground
/// application, then requires these physical-pixel and DPI facts to remain
/// identical before injecting anything. Coordinates are never interpreted in
/// a stale or model-selected display space.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct RawInputScreenContext {
    pub display: String,
    pub width: u32,
    pub height: u32,
    pub dpi_x: u32,
    pub dpi_y: u32,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum RawInputMouseButton {
    Primary,
    Secondary,
}

/// Closed navigation-key set for the raw-input beta. Arbitrary virtual-key
/// codes and modifier chords are deliberately absent, so this cannot become a
/// hidden command launcher or macro surface.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum RawInputKey {
    Enter,
    Tab,
    Escape,
    Backspace,
    Delete,
    Space,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    Home,
    End,
    PageUp,
    PageDown,
}

/// Modifier keys accepted in bounded [`RawInputStep::Hotkey`] actions.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum RawInputModifier {
    Ctrl,
    Alt,
    Shift,
    Meta,
}

/// One and only one bounded raw-input fallback step. A sealed plan containing
/// this action must contain exactly one action, and completion remains
/// unverified until a later semantic or screen observation proves the intended
/// application state.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(tag = "kind", content = "params", rename_all = "snake_case")]
pub enum RawInputStep {
    Click {
        x: u32,
        y: u32,
        button: RawInputMouseButton,
    },
    DoubleClick {
        x: u32,
        y: u32,
        button: RawInputMouseButton,
    },
    Drag {
        from_x: u32,
        from_y: u32,
        to_x: u32,
        to_y: u32,
        button: RawInputMouseButton,
    },
    Hover {
        x: u32,
        y: u32,
    },
    Hotkey {
        modifiers: Vec<RawInputModifier>,
        key: RawInputKey,
    },
    KeyPress {
        key: RawInputKey,
    },
    TypeText {
        text: String,
    },
    Scroll {
        horizontal: i32,
        vertical: i32,
    },
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct RawInputAction {
    pub screen: RawInputScreenContext,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_id: Option<String>,
    pub step: RawInputStep,
}

impl RawInputAction {
    pub fn validate(&self) -> Result<(), ComputerUseValidationError> {
        validate_raw_input_action(self)
    }
}

/// Provider-neutral bounded mutation surface for a live spreadsheet host.
/// Native selectors, Apple Event codes and scripts are deliberately absent.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(tag = "kind", content = "params", rename_all = "snake_case")]
pub enum SpreadsheetLivePatchAction {
    SetCellValue {
        value: String,
    },
    SetCellFormula {
        formula: String,
    },
    /// Explicit scalar actions are appended; existing wire indices stay fixed.
    /// Advertised only by adapters that preserve the requested storage type.
    SetCellNumber {
        value: String,
    },
    SetCellBoolean {
        value: bool,
    },
}

/// Provider-neutral bounded mutation surface for a live document host.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(tag = "kind", content = "params", rename_all = "snake_case")]
pub enum DocumentLivePatchAction {
    ReplaceBodyText { text: String },
}

/// Provider-neutral bounded mutation surface for a live presentation host.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(tag = "kind", content = "params", rename_all = "snake_case")]
pub enum PresentationLivePatchAction {
    ReplaceSlideTitle { text: String },
    SetPresenterNotes { text: String },
}

/// Create-new destination for a BatchDocument mutation. The source is bound by
/// the action target returned from batch inspection; the output directory is a
/// second fresh file-store reference and the leaf cannot contain a path.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct BatchDocumentOutput {
    pub destination_parent: ObjectRef,
    pub native_file_name: String,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct SpreadsheetCopyPatchAction {
    pub output: BatchDocumentOutput,
    pub action: SpreadsheetLivePatchAction,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct DocumentCopyPatchAction {
    pub output: BatchDocumentOutput,
    pub action: DocumentLivePatchAction,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct PresentationCopyPatchAction {
    pub output: BatchDocumentOutput,
    pub action: PresentationLivePatchAction,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct WordReportWebSource {
    /// Exact plain-text title copied from a server-observed Web Search result.
    pub title: String,
    /// Exact public HTTPS URL copied from the same result.
    pub url: String,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(tag = "kind", content = "params", rename_all = "snake_case")]
pub enum FilePatchAction {
    CreateWorkDirectory {
        parent_path: String,
        name: String,
    },
    /// Create one new UTF-8 artifact relative to an exact edge-issued directory
    /// reference. The worker must use create-new semantics and read the bytes
    /// back through a no-follow handle before reporting success.
    CreateTextArtifact {
        file_name: String,
        content_utf8: String,
    },
    /// Create one new formula-free XLSX from an approved data source.
    CreateSpreadsheetArtifact {
        source: table::TableSource,
        file_name: String,
    },
    /// Create a new XLSX copy from approved data and insert exactly
    /// one formula cell. The caller carries the policy digest produced by the
    /// shared AST validator; the worker recomputes it before writing.
    CreateSpreadsheetFormulaArtifact {
        source: table::TableSource,
        file_name: String,
        target_cell: String,
        formula: String,
        locale: String,
        formula_policy_digest_sha256: String,
    },
    /// Create a macro-free DOCX from structured data, never user-supplied XML.
    CreateWordReportArtifact {
        source: table::TableSource,
        file_name: String,
        title: String,
        /// Optional public sources already matched by the orchestrator against
        /// one prior Web Search result in the same durable run. The worker
        /// accepts only this closed title/URL projection, never raw HTML.
        web_sources: Vec<WordReportWebSource>,
    },
    /// Create one inert local-only communication draft as UTF-8 plain text.
    /// The typed document is validated and rendered by shared trusted logic;
    /// it carries no external account identity or send authority.
    CreateLocalCommunicationDraftArtifact {
        file_name: String,
        draft: crate::communication::LocalDraftDocument,
    },
    UpdateText {
        directory: ObjectRef,
        expected_sha256: String,
        change: TextFileChange,
    },
    Copy {
        destination_parent: ObjectRef,
        new_name: String,
    },
    DeleteText {
        directory: ObjectRef,
        expected_sha256: String,
    },
    /// Restore exactly the frozen entries of one recovery record.
    RestoreChanges {
        recovery_id: String,
        entries: Vec<crate::exec::RestoreChangeEntry>,
    },
    /// Materialize a frozen skill bundle into a newly created unique
    /// subdirectory under one approved conversation directory.
    MaterializeSkillBundle {
        skill_id: String,
        skill_name: String,
        version: u64,
        include_assets: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        paths: Vec<String>,
        bundle_sha256: String,
        file_count: u32,
        asset_count: u32,
        total_bytes: u64,
    },
}

/// Closed UTF-8 edits. No shell, executable patch format, or implicit overwrite.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TextFileChange {
    /// Full replacement, bounded by the canonical tool-input budget.
    Write { content_utf8: String },
    /// Sequential exact edits applied in memory; all or nothing.
    Edit { edits: Vec<TextEdit> },
}

/// One exact edit, matched in the result of the edits before it.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct TextEdit {
    /// Non-empty text to find.
    pub old_text: String,
    pub new_text: String,
    /// Replace every non-overlapping match; otherwise exactly one must match.
    #[serde(default)]
    pub replace_all: bool,
}

/// Device facts, not authorization. A recovery location must be retained even
/// when a mutation crossed the commit point but could not be verified.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum TextFileMutationOperation {
    Update,
    Delete,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct FileRecoveryDescriptor {
    pub recovery_id: String,
    pub created_at_unix_ms: u64,
    pub expires_at_unix_ms: u64,
    pub cleanup_pending: bool,
}
impl FileRecoveryDescriptor {
    pub fn is_valid(&self) -> bool {
        self.recovery_id.len() == 64
            && self
                .recovery_id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && self.created_at_unix_ms > 0
            && self.expires_at_unix_ms > self.created_at_unix_ms
    }
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct TextFileMutationOutput {
    pub operation: TextFileMutationOperation,
    /// The file an update or deletion acted on.
    pub original: ObjectRef,
    /// The approved directory of the dispatched action. A later restore
    /// re-selects this directory by its approval; the device echoes it only.
    pub directory: ObjectRef,
    pub original_file_name: String,
    /// Size and digest of the state before this update or deletion.
    pub original_size_bytes: u64,
    pub original_sha256: Option<String>,
    /// The backup of the state before this operation.
    pub recovery: FileRecoveryDescriptor,
    pub verified: bool,
    /// Verified content SHA-256 after a successful update.
    pub updated_sha256: Option<String>,
    // Reference registration may fail after a successful filesystem commit.
    pub updated_file: Option<CreatedFileArtifactOutput>,
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_file_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && value != "."
        && value != ".."
        && !value
            .chars()
            .any(|c| c.is_control() || c == '/' || c == '\\')
}

impl TextFileMutationOutput {
    pub fn validate_for(
        &self,
        target: &ObjectRef,
        action: &FilePatchAction,
    ) -> Result<(), ComputerUseValidationError> {
        let invalid = || {
            ComputerUseValidationError::InvalidContextReference(
                "text mutation receipt does not match approved action",
            )
        };
        action.validate_text_mutation()?;
        let directory = match action {
            FilePatchAction::UpdateText { directory, .. }
            | FilePatchAction::DeleteText { directory, .. } => directory,
            _ => return Err(invalid()),
        };
        if &self.directory != directory {
            return Err(invalid());
        }
        let writes = match action {
            FilePatchAction::UpdateText {
                expected_sha256, ..
            } => {
                if self.operation != TextFileMutationOperation::Update
                    || target.object_kind != ObjectKind::File
                    || self.original_sha256.as_ref() != Some(expected_sha256)
                {
                    return Err(invalid());
                }
                true
            }
            FilePatchAction::DeleteText {
                expected_sha256, ..
            } => {
                if self.operation != TextFileMutationOperation::Delete
                    || target.object_kind != ObjectKind::File
                    || self.original_sha256.as_ref() != Some(expected_sha256)
                    || self.updated_sha256.is_some()
                {
                    return Err(invalid());
                }
                false
            }
            _ => return Err(invalid()),
        };
        if &self.original != target
            || !is_file_name(&self.original_file_name)
            || self.original_size_bytes > MAX_TEXT_FILE_BYTES
            || !self.recovery.is_valid()
            || self
                .updated_sha256
                .as_deref()
                .is_some_and(|sha256| !is_sha256(sha256) || !writes || !self.verified)
            || (self.updated_file.is_some() && !(self.verified && writes))
        {
            return Err(invalid());
        }
        if let Some(file) = &self.updated_file {
            file.validate()?;
            if file.media_type != "text/plain;charset=utf-8"
                || file.size_bytes > MAX_TEXT_FILE_BYTES
                || file.file == *target
                || self.updated_sha256.as_ref() != Some(&file.digest_sha256)
            {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

impl FilePatchAction {
    pub fn validate_restore_changes(&self) -> Result<(), ComputerUseValidationError> {
        let Self::RestoreChanges {
            recovery_id,
            entries,
        } = self
        else {
            return Err(ComputerUseValidationError::InvalidContextReference(
                "not a restore",
            ));
        };
        crate::exec::validate_restore_changes(recovery_id, entries).map_err(|_| {
            ComputerUseValidationError::InvalidContextReference("invalid restore entries")
        })
    }

    pub fn validate_text_mutation(&self) -> Result<(), ComputerUseValidationError> {
        let invalid =
            || ComputerUseValidationError::InvalidContextReference("invalid exact text mutation");
        let (directory, digest, change) = match self {
            Self::UpdateText {
                directory,
                expected_sha256,
                change,
            } => (directory, Some(expected_sha256), Some(change)),
            Self::DeleteText {
                directory,
                expected_sha256,
            } => (directory, Some(expected_sha256), None),
            _ => return Ok(()),
        };
        if directory.object_kind != ObjectKind::Directory
            || directory.token.is_empty()
            || directory.snapshot_id.is_empty()
            || digest.is_some_and(|digest| !is_sha256(digest))
        {
            return Err(invalid());
        }
        match change {
            Some(TextFileChange::Write { content_utf8 })
                if content_utf8.len() > MAX_TEXT_CHANGE_FIELD_BYTES =>
            {
                Err(invalid())
            }
            Some(TextFileChange::Edit { edits })
                if edits.is_empty()
                    || edits.len() > MAX_TEXT_EDITS
                    || edits.iter().any(|edit| {
                        edit.old_text.is_empty()
                            || edit.old_text.len() > MAX_TEXT_CHANGE_FIELD_BYTES
                            || edit.new_text.len() > MAX_TEXT_CHANGE_FIELD_BYTES
                    }) =>
            {
                Err(invalid())
            }
            _ => Ok(()),
        }
    }

    pub fn validate_materialize_skill_bundle(&self) -> Result<(), ComputerUseValidationError> {
        let Self::MaterializeSkillBundle {
            skill_id,
            skill_name,
            version,
            paths,
            bundle_sha256,
            file_count,
            asset_count,
            total_bytes,
            ..
        } = self
        else {
            return Ok(());
        };
        let invalid = || {
            ComputerUseValidationError::InvalidContextReference(
                "invalid skill bundle materialization",
            )
        };
        if skill_id.is_empty()
            || skill_id.len() > 64
            || skill_name.is_empty()
            || skill_name.len() > 64
            || *version == 0
            || !is_sha256(bundle_sha256)
            || *file_count == 0
            || *file_count > 512
            || *asset_count > *file_count
            || *total_bytes == 0
            || *total_bytes > MAX_STAGED_ACTION_PAYLOAD_BYTES as u64
            || paths.len() > 384
            || paths.iter().any(|p| validate_relative_path(p).is_err())
        {
            return Err(invalid());
        }
        Ok(())
    }
}

// Wire enum: variants stay inline so serde, wincode and OpenAPI shapes are unchanged.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
#[serde(tag = "adapter", content = "action", rename_all = "snake_case")]
pub enum ComputerActionKind {
    RawInput(RawInputAction),
    BackgroundInput {
        application: ObjectRef,
        input: crate::background_input::BackgroundInputAction,
        geometry: Option<crate::background_input::WindowInputGeometry>,
    },
    SpreadsheetLive(SpreadsheetLivePatchAction),
    DocumentLive(DocumentLivePatchAction),
    PresentationLive(PresentationLivePatchAction),
    SpreadsheetCopy(SpreadsheetCopyPatchAction),
    DocumentCopy(DocumentCopyPatchAction),
    PresentationCopy(PresentationCopyPatchAction),
    File(FilePatchAction),
    Browser(BrowserActionRequest),
    Communication(OutlookNewComposeHandoffRequest),
    UiInApplication {
        application: ObjectRef,
        action: UiSemanticAction,
    },
    WaylandOutputInput(WaylandOutputInputAction),
    LaunchApplication(crate::application_launch::LaunchApprovalBinding),
    DocumentConversion(crate::document_conversion::DocumentConvertAction),
}

impl ComputerActionKind {
    pub fn semantic_ui(&self) -> Option<(&UiSemanticAction, &ObjectRef)> {
        match self {
            Self::UiInApplication {
                application,
                action,
            } => Some((action, application)),
            _ => None,
        }
    }

    #[must_use]
    pub const fn required_capability(&self) -> Capability {
        match self {
            Self::UiInApplication { .. } => Capability::DesktopRunUiActionsConfirmed,
            Self::RawInput(_) => Capability::DesktopSendRawInputConfirmed,
            Self::WaylandOutputInput(_) => Capability::DesktopSendOutputInputConfirmed,
            Self::BackgroundInput { .. } => Capability::DesktopSendBackgroundInputConfirmed,
            Self::SpreadsheetLive(_) => Capability::SpreadsheetUpdateLiveConfirmed,
            Self::DocumentLive(_) => Capability::DocumentReplaceLiveBodyConfirmed,
            Self::PresentationLive(_) => Capability::PresentationUpdateLiveConfirmed,
            Self::SpreadsheetCopy(_) => Capability::SpreadsheetUpdateCopyConfirmed,
            Self::DocumentCopy(_) => Capability::DocumentReplaceCopyBodyConfirmed,
            Self::PresentationCopy(_) => Capability::PresentationUpdateCopyConfirmed,
            Self::File(FilePatchAction::Copy { .. }) => Capability::FileCopyConfirmed,
            Self::File(FilePatchAction::CreateWorkDirectory { .. }) => {
                Capability::DirectoryCreateConfirmed
            }
            Self::File(FilePatchAction::CreateTextArtifact { .. }) => {
                Capability::FileCreateTextConfirmed
            }
            Self::File(
                FilePatchAction::CreateSpreadsheetArtifact { .. }
                | FilePatchAction::CreateSpreadsheetFormulaArtifact { .. },
            ) => Capability::SpreadsheetCreateFileConfirmed,
            Self::File(FilePatchAction::CreateWordReportArtifact { .. }) => {
                Capability::DocumentCreateReportConfirmed
            }
            Self::File(FilePatchAction::CreateLocalCommunicationDraftArtifact { .. }) => {
                Capability::DraftCreateLocalConfirmed
            }
            Self::File(FilePatchAction::DeleteText { .. }) => Capability::FileDeleteTextConfirmed,
            Self::File(
                FilePatchAction::UpdateText { .. } | FilePatchAction::RestoreChanges { .. },
            ) => Capability::FileUpdateTextConfirmed,
            Self::File(FilePatchAction::MaterializeSkillBundle { .. }) => {
                Capability::SkillMaterializeBundleConfirmed
            }
            Self::Browser(request) => match &request.action {
                BrowserAction::TakeSnapshot { .. } | BrowserAction::WaitFor { .. } => {
                    Capability::BrowserObserve
                }
                BrowserAction::OpenPage { .. } | BrowserAction::NavigatePage { .. } => {
                    Capability::BrowserNavigateConfirmed
                }
                BrowserAction::FillForm { .. }
                | BrowserAction::UploadFile { .. }
                | BrowserAction::ActivateElement { .. } => Capability::BrowserInputConfirmed,
            },
            Self::Communication(_) => Capability::DraftPrepareEmailConfirmed,
            Self::LaunchApplication(_) => Capability::AppLaunchConfirmed,
            Self::DocumentConversion(_) => Capability::DocumentConvertConfirmed,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
pub struct ComputerActionStep {
    pub target: ObjectRef,
    pub action: ComputerActionKind,
    pub before_summary: String,
    pub after_intent: String,
    pub verification: String,
}

/// Model/orchestrator-local proposal. This type is never accepted by a worker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ComputerActionDraft {
    pub schema_version: u16,
    pub adapter: ComputerUseAdapterRef,
    pub risk: RiskLevel,
    pub reversible: bool,
    pub data_egress: bool,
    pub actions: Vec<ComputerActionStep>,
}

/// Immutable, exact-owner-approved device execution wire.
/// Frozen orchestration turn identity. This is correlation, never an action grant.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct ComputerActionTurnScope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop: Option<crate::desktop_assistance::DesktopActionBinding>,
    pub conversation_id: String,
    pub turn_id: String,
    pub input_revision: u64,
    pub lease_token: u64,
}
impl ComputerActionTurnScope {
    pub fn validate(&self) -> Result<(), ComputerUseValidationError> {
        if [&self.conversation_id, &self.turn_id]
            .iter()
            .any(|id| id.trim().is_empty() || id.len() > 256 || id.chars().any(char::is_control))
            || self.input_revision == 0
            || self.input_revision > i64::MAX as u64
            || self.lease_token == 0
            || self.lease_token > i64::MAX as u64
        {
            return Err(ComputerUseValidationError::InvalidContextReference(
                "invalid action turn scope",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
pub struct SealedComputerActionPlan {
    pub schema_version: u16,
    pub work_id: String,
    pub action_request_id: String,
    pub execution_generation: String,
    pub device_id: String,
    pub interactive_session_incarnation: String,
    pub adapter: ComputerUseAdapterRef,
    pub approval_id: String,
    pub approved_actor_id: String,
    pub draft_hash: String,
    pub expires_at: String,
    pub timeout_ms: u32,
    pub actions: Vec<ComputerActionStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_scope: Option<ComputerActionTurnScope>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComputerUseValidationError {
    UnsupportedSchemaVersion { actual: u16 },
    EmptyField(&'static str),
    EmptyActionBatch,
    TooManyActions { actual: usize, max: usize },
    MixedSnapshots,
    IncompatibleActionAdapter,
    IncompatibleActionTarget,
    InvalidTimeout { actual: u32, max: u32 },
    OversizedPayload { actual: usize, max: usize },
    TooManyReadinessEntries { actual: usize, max: usize },
    InvalidContextReference(&'static str),
    InspectLimitExceeded(&'static str),
}

impl std::fmt::Display for ComputerUseValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedSchemaVersion { actual } => {
                write!(f, "unsupported Computer Use schema version {actual}")
            }
            Self::EmptyField(field) => write!(f, "Computer Use field `{field}` is empty"),
            Self::EmptyActionBatch => f.write_str("Computer Use action batch is empty"),
            Self::TooManyActions { actual, max } => {
                write!(f, "Computer Use action count {actual} exceeds {max}")
            }
            Self::MixedSnapshots => {
                f.write_str("Computer Use action batch spans multiple observation snapshots")
            }
            Self::IncompatibleActionAdapter => {
                f.write_str("Computer Use action does not match the declared adapter")
            }
            Self::IncompatibleActionTarget => {
                f.write_str("Computer Use action does not match its target object kind")
            }
            Self::InvalidTimeout { actual, max } => {
                write!(f, "Computer Use timeout {actual}ms is outside 1..={max}ms")
            }
            Self::OversizedPayload { actual, max } => {
                write!(
                    f,
                    "Computer Use payload is {actual} bytes; maximum is {max}"
                )
            }
            Self::TooManyReadinessEntries { actual, max } => {
                write!(
                    f,
                    "Computer Use readiness has {actual} entries; maximum is {max}"
                )
            }
            Self::InvalidContextReference(reason) => {
                write!(f, "Computer Use context reference is invalid: {reason}")
            }
            Self::InspectLimitExceeded(field) => {
                write!(
                    f,
                    "Computer Use inspect limit `{field}` exceeds the protocol ceiling"
                )
            }
        }
    }
}

impl std::error::Error for ComputerUseValidationError {}

impl ComputerActionDraft {
    pub fn validate(&self) -> Result<(), ComputerUseValidationError> {
        validate_schema(self.schema_version)?;
        validate_adapter(&self.adapter)?;
        validate_actions(&self.adapter, &self.actions)?;
        validate_encoded_size(self)
    }
}

impl SealedComputerActionPlan {
    pub fn validate(&self) -> Result<(), ComputerUseValidationError> {
        validate_schema(self.schema_version)?;
        if let Some(scope) = &self.turn_scope {
            scope.validate()?;
        }
        for (field, value) in [
            ("work_id", self.work_id.as_str()),
            ("action_request_id", self.action_request_id.as_str()),
            ("execution_generation", self.execution_generation.as_str()),
            ("device_id", self.device_id.as_str()),
            (
                "interactive_session_incarnation",
                self.interactive_session_incarnation.as_str(),
            ),
            ("approval_id", self.approval_id.as_str()),
            ("approved_actor_id", self.approved_actor_id.as_str()),
            ("draft_hash", self.draft_hash.as_str()),
            ("expires_at", self.expires_at.as_str()),
        ] {
            require_non_empty(field, value)?;
        }
        validate_adapter(&self.adapter)?;
        validate_actions(&self.adapter, &self.actions)?;
        for step in &self.actions {
            if let ComputerActionKind::LaunchApplication(binding) = &step.action {
                let subject = binding.subject();
                // Manager's logical device id differs from the wire audience.
                // The durable issuer binds the logical id; daemon admission
                // separately authenticates this plan's transport audience.
                if subject.actor_id != self.approved_actor_id
                    || subject.session_id != self.interactive_session_incarnation
                {
                    return Err(ComputerUseValidationError::InvalidContextReference(
                        "launch approval subject mismatch",
                    ));
                }
            }
            if let ComputerActionKind::Browser(request) = &step.action
                && request.call_id != self.action_request_id
            {
                return Err(ComputerUseValidationError::InvalidContextReference(
                    "browser call_id is not bound to the sealed action request",
                ));
            }
            if let ComputerActionKind::Communication(request) = &step.action
                && request.call_id != self.action_request_id
            {
                return Err(ComputerUseValidationError::InvalidContextReference(
                    "communication call_id is not bound to the sealed action request",
                ));
            }
        }
        if self.timeout_ms == 0 || self.timeout_ms > MAX_COMPUTER_ACTION_TIMEOUT_MS {
            return Err(ComputerUseValidationError::InvalidTimeout {
                actual: self.timeout_ms,
                max: MAX_COMPUTER_ACTION_TIMEOUT_MS,
            });
        }
        validate_encoded_size(self)
    }
}

fn validate_schema(schema_version: u16) -> Result<(), ComputerUseValidationError> {
    if schema_version == COMPUTER_USE_SCHEMA_VERSION {
        Ok(())
    } else {
        Err(ComputerUseValidationError::UnsupportedSchemaVersion {
            actual: schema_version,
        })
    }
}

fn validate_adapter(adapter: &ComputerUseAdapterRef) -> Result<(), ComputerUseValidationError> {
    require_non_empty("adapter.version", &adapter.version)
}

fn validate_actions(
    adapter: &ComputerUseAdapterRef,
    actions: &[ComputerActionStep],
) -> Result<(), ComputerUseValidationError> {
    if actions.is_empty() {
        return Err(ComputerUseValidationError::EmptyActionBatch);
    }
    if actions.len() > MAX_COMPUTER_ACTIONS {
        return Err(ComputerUseValidationError::TooManyActions {
            actual: actions.len(),
            max: MAX_COMPUTER_ACTIONS,
        });
    }
    match &actions[0].action {
        ComputerActionKind::UiInApplication { application, .. } => {
            if actions.len() > MAX_UI_ACTION_STEPS {
                return Err(ComputerUseValidationError::TooManyActions {
                    actual: actions.len(),
                    max: MAX_UI_ACTION_STEPS,
                });
            }
            if actions.iter().any(|step| {
                !matches!(
                    &step.action,
                    ComputerActionKind::UiInApplication { application: b, .. } if b == application
                )
            }) {
                return Err(ComputerUseValidationError::InvalidContextReference(
                    "application batches require 1–20 steps in one application",
                ));
            }
        }
        ComputerActionKind::BackgroundInput { application, .. } => {
            if actions.len() > MAX_BACKGROUND_INPUT_STEPS {
                return Err(ComputerUseValidationError::TooManyActions {
                    actual: actions.len(),
                    max: MAX_BACKGROUND_INPUT_STEPS,
                });
            }
            if actions.iter().any(|step| {
                step.target != actions[0].target
                    || !matches!(
                        &step.action,
                        ComputerActionKind::BackgroundInput { application: b, .. } if b == application
                    )
            }) {
                return Err(ComputerUseValidationError::InvalidContextReference(
                    "application batches require 1–64 steps in one application and one background window",
                ));
            }
        }
        _ => {
            if actions.len() != 1 {
                return Err(ComputerUseValidationError::InvalidContextReference(
                    "single-step computer actions must contain exactly one step",
                ));
            }
        }
    }
    let snapshot_id = actions[0].target.snapshot_id.as_str();
    require_non_empty("object_ref.snapshot_id", snapshot_id)?;
    for step in actions {
        let adapter_matches = office_batch::action_support(adapter, &step.action).unwrap_or({
            matches!(
                (&adapter.kind, &step.action),
                (
                    ComputerUseAdapterKind::WindowsUia
                        | ComputerUseAdapterKind::MacosAccessibility
                        | ComputerUseAdapterKind::LinuxAtspi,
                    ComputerActionKind::UiInApplication { .. }
                ) | (
                    ComputerUseAdapterKind::MacosBackgroundInput,
                    ComputerActionKind::BackgroundInput { .. }
                ) | (
                    ComputerUseAdapterKind::WindowsRawInput | ComputerUseAdapterKind::MacosRawInput,
                    ComputerActionKind::RawInput(_)
                ) | (
                    ComputerUseAdapterKind::LinuxWaylandOutput,
                    ComputerActionKind::WaylandOutputInput(_)
                ) | (
                    ComputerUseAdapterKind::IworkNumbers,
                    ComputerActionKind::SpreadsheetLive(_)
                ) | (
                    ComputerUseAdapterKind::IworkPages,
                    ComputerActionKind::DocumentLive(_)
                ) | (
                    ComputerUseAdapterKind::IworkKeynote,
                    ComputerActionKind::PresentationLive(_)
                ) | (
                    ComputerUseAdapterKind::FileSystem,
                    ComputerActionKind::File(_)
                ) | (
                    ComputerUseAdapterKind::DocumentConversion,
                    ComputerActionKind::DocumentConversion(_)
                ) | (
                    ComputerUseAdapterKind::BrowserExtension,
                    ComputerActionKind::Browser(_)
                ) | (
                    ComputerUseAdapterKind::NativeApplication,
                    ComputerActionKind::LaunchApplication(_)
                ) | (
                    ComputerUseAdapterKind::OutlookNewMailto,
                    ComputerActionKind::Communication(_)
                )
            )
        });
        if !adapter_matches {
            return Err(ComputerUseValidationError::IncompatibleActionAdapter);
        }
        if let Some((action, _)) = step.action.semantic_ui() {
            match action {
                UiSemanticAction::SetRangeValue { .. } | UiSemanticAction::SetExpanded { .. }
                    if adapter.kind != ComputerUseAdapterKind::WindowsUia =>
                {
                    return Err(ComputerUseValidationError::IncompatibleActionAdapter);
                }
                UiSemanticAction::SetRangeValue { value }
                    if !UiSemanticAction::valid_range_target(*value) =>
                {
                    return Err(ComputerUseValidationError::InvalidContextReference(
                        "invalid numeric UI target",
                    ));
                }
                _ => {}
            }
        }
        if let ComputerActionKind::LaunchApplication(binding) = &step.action
            && (actions.len() != 1
                || binding.target() != Some(&step.target)
                || binding
                    .revalidate(binding.subject(), binding.request(), binding.identity())
                    .is_err())
        {
            return Err(ComputerUseValidationError::InvalidContextReference(
                "invalid exact launch binding",
            ));
        }
        if let ComputerActionKind::BackgroundInput {
            application, input, ..
        } = &step.action
        {
            if application.object_kind != ObjectKind::Application
                || application.token.is_empty()
                || application.snapshot_id.is_empty()
            {
                return Err(ComputerUseValidationError::InvalidContextReference(
                    "background input requires an application reference",
                ));
            }
            input
                .validate()
                .map_err(ComputerUseValidationError::InvalidContextReference)?;
        }
        let target_matches = matches!(
            (&step.action, step.target.object_kind),
            (
                ComputerActionKind::UiInApplication { .. },
                ObjectKind::UiElement
            ) | (
                ComputerActionKind::BackgroundInput { .. },
                ObjectKind::Window
            ) | (ComputerActionKind::RawInput(_), ObjectKind::Application)
                | (
                    ComputerActionKind::WaylandOutputInput(_),
                    ObjectKind::DesktopOutput
                )
                | (ComputerActionKind::SpreadsheetLive(_), ObjectKind::Range)
                | (ComputerActionKind::DocumentLive(_), ObjectKind::Document)
                | (ComputerActionKind::PresentationLive(_), ObjectKind::Slide)
                | (ComputerActionKind::SpreadsheetCopy(_), ObjectKind::Range)
                | (ComputerActionKind::DocumentCopy(_), ObjectKind::Document)
                | (ComputerActionKind::PresentationCopy(_), ObjectKind::Slide)
                | (
                    ComputerActionKind::DocumentConversion(_),
                    ObjectKind::Directory
                )
                | (
                    ComputerActionKind::File(
                        FilePatchAction::CreateWorkDirectory { .. }
                            | FilePatchAction::CreateTextArtifact { .. }
                            | FilePatchAction::CreateSpreadsheetArtifact { .. }
                            | FilePatchAction::CreateSpreadsheetFormulaArtifact { .. }
                            | FilePatchAction::CreateWordReportArtifact { .. }
                            | FilePatchAction::CreateLocalCommunicationDraftArtifact { .. }
                            | FilePatchAction::RestoreChanges { .. }
                            | FilePatchAction::MaterializeSkillBundle { .. }
                    ),
                    ObjectKind::Directory
                )
                | (
                    ComputerActionKind::File(
                        FilePatchAction::UpdateText { .. }
                            | FilePatchAction::Copy { .. }
                            | FilePatchAction::DeleteText { .. }
                    ),
                    ObjectKind::File
                )
                | (
                    ComputerActionKind::LaunchApplication(_),
                    ObjectKind::ApplicationLaunchTarget
                )
                | (ComputerActionKind::Browser(_), ObjectKind::BrowserSurface)
                | (
                    ComputerActionKind::Communication(_),
                    ObjectKind::Application
                )
        );
        if !target_matches {
            return Err(ComputerUseValidationError::IncompatibleActionTarget);
        }
        if let ComputerActionKind::UiInApplication { application, .. } = &step.action {
            if application.object_kind != ObjectKind::Application {
                return Err(ComputerUseValidationError::IncompatibleActionTarget);
            }
            for (field, value) in [
                ("application.token", application.token.as_str()),
                ("application.snapshot_id", application.snapshot_id.as_str()),
            ] {
                require_non_empty(field, value)?;
            }
        }
        if let ComputerActionKind::WaylandOutputInput(action) = &step.action {
            action.validate()?;
        }
        if let ComputerActionKind::RawInput(action) = &step.action {
            validate_raw_input_action(action)?;
        }
        if let ComputerActionKind::Browser(request) = &step.action {
            request.validate().map_err(|_| {
                ComputerUseValidationError::InvalidContextReference(
                    "browser action request is invalid",
                )
            })?;
        }
        if let ComputerActionKind::Communication(request) = &step.action {
            request.validate().map_err(|_| {
                ComputerUseValidationError::InvalidContextReference(
                    "communication handoff request is invalid",
                )
            })?;
        }
        validate_live_document_action(&step.action)?;
        if let ComputerActionKind::File(action) = &step.action {
            if let FilePatchAction::RestoreChanges { entries, .. } = action {
                action.validate_restore_changes()?;
                if entries.first().map(|entry| &entry.target) != Some(&step.target) {
                    return Err(ComputerUseValidationError::InvalidContextReference(
                        "restore target differs from first entry",
                    ));
                }
            }
            action.validate_text_mutation()?;
            action.validate_materialize_skill_bundle()?;
        }
        if let ComputerActionKind::DocumentConversion(action) = &step.action {
            action
                .validate()
                .map_err(ComputerUseValidationError::InvalidContextReference)?;
            if action.destination_parent != step.target {
                return Err(ComputerUseValidationError::InvalidContextReference(
                    "document conversion target must match its destination directory",
                ));
            }
        }
        if let Some(output) = batch_document_output(&step.action) {
            if output.destination_parent.object_kind != ObjectKind::Directory {
                return Err(ComputerUseValidationError::InvalidContextReference(
                    "batch document output requires a directory reference",
                ));
            }
            for (field, value) in [
                (
                    "batch_document.destination_parent.token",
                    output.destination_parent.token.as_str(),
                ),
                (
                    "batch_document.destination_parent.snapshot_id",
                    output.destination_parent.snapshot_id.as_str(),
                ),
                (
                    "batch_document.native_file_name",
                    output.native_file_name.as_str(),
                ),
            ] {
                require_non_empty(field, value)?;
            }
            if output.native_file_name.len() > 255 {
                return Err(ComputerUseValidationError::OversizedPayload {
                    actual: output.native_file_name.len(),
                    max: 255,
                });
            }
            if office_batch::is_pptx(adapter)
                && !office_batch::valid_pptx_leaf(&output.native_file_name)
            {
                return Err(ComputerUseValidationError::InvalidContextReference(
                    "batch presentation output must be a safe Windows PPTX leaf name",
                ));
            }
            if office_batch::is_docx(adapter)
                && !office_batch::valid_docx_leaf(&output.native_file_name)
            {
                return Err(ComputerUseValidationError::InvalidContextReference(
                    "batch document output must be a safe Windows DOCX leaf name",
                ));
            }
            if office_batch::is_xlsx(adapter)
                && !office_batch::valid_xlsx_leaf(&output.native_file_name)
            {
                return Err(ComputerUseValidationError::InvalidContextReference(
                    "batch spreadsheet output must be a safe Windows XLSX leaf name",
                ));
            }
        }
        for (field, value) in [
            ("object_ref.token", step.target.token.as_str()),
            ("before_summary", step.before_summary.as_str()),
            ("after_intent", step.after_intent.as_str()),
            ("verification", step.verification.as_str()),
        ] {
            require_non_empty(field, value)?;
        }
        if step.target.snapshot_id != snapshot_id && !step.target.object_kind.is_lifecycle_bound() {
            return Err(ComputerUseValidationError::MixedSnapshots);
        }
    }
    Ok(())
}

fn validate_raw_input_action(action: &RawInputAction) -> Result<(), ComputerUseValidationError> {
    let screen = &action.screen;
    require_non_empty("raw_input.screen.display", &screen.display)?;
    if let Some(observation_id) = action.observation_id.as_deref()
        && (observation_id.trim().is_empty() || observation_id.len() > 128)
    {
        return Err(ComputerUseValidationError::InvalidContextReference(
            "raw input observation_id must be a bounded non-empty identifier",
        ));
    }
    if screen.width == 0
        || screen.height == 0
        || screen.dpi_x == 0
        || screen.dpi_y == 0
        || screen.width > 32_768
        || screen.height > 32_768
        || screen.dpi_x > 960
        || screen.dpi_y > 960
    {
        return Err(ComputerUseValidationError::InvalidContextReference(
            "raw input screen geometry is outside the bounded physical-pixel contract",
        ));
    }
    match &action.step {
        RawInputStep::Click { x, y, .. } | RawInputStep::DoubleClick { x, y, .. }
            if *x < screen.width && *y < screen.height => {}
        RawInputStep::Click { .. } | RawInputStep::DoubleClick { .. } => {
            return Err(ComputerUseValidationError::InvalidContextReference(
                "raw input click is outside the observed display",
            ));
        }
        RawInputStep::Hover { x, y } if *x < screen.width && *y < screen.height => {}
        RawInputStep::Hover { .. } => {
            return Err(ComputerUseValidationError::InvalidContextReference(
                "raw input hover is outside the observed display",
            ));
        }
        RawInputStep::Drag {
            from_x,
            from_y,
            to_x,
            to_y,
            ..
        } if *from_x < screen.width
            && *from_y < screen.height
            && *to_x < screen.width
            && *to_y < screen.height
            && (from_x != to_x || from_y != to_y) => {}
        RawInputStep::Drag { .. } => {
            return Err(ComputerUseValidationError::InvalidContextReference(
                "raw input drag must stay within the observed display and move",
            ));
        }
        RawInputStep::Hotkey { modifiers, key } => {
            if modifiers.is_empty() || modifiers.len() > 3 {
                return Err(ComputerUseValidationError::InvalidContextReference(
                    "raw input hotkey requires between 1 and 3 modifiers",
                ));
            }
            let mut seen = std::collections::BTreeSet::new();
            for modifier in modifiers {
                if !seen.insert(*modifier) {
                    return Err(ComputerUseValidationError::InvalidContextReference(
                        "raw input hotkey modifiers must be unique",
                    ));
                }
            }
            let is_ctrl_alt_delete = seen.contains(&RawInputModifier::Ctrl)
                && seen.contains(&RawInputModifier::Alt)
                && *key == RawInputKey::Delete;
            if is_ctrl_alt_delete {
                return Err(ComputerUseValidationError::InvalidContextReference(
                    "raw input hotkey combination is blocked",
                ));
            }
        }
        RawInputStep::TypeText { text }
            if !text.is_empty()
                && text.len() <= MAX_RAW_INPUT_TEXT_BYTES
                && !text.chars().any(char::is_control) => {}
        RawInputStep::TypeText { .. } => {
            return Err(ComputerUseValidationError::InvalidContextReference(
                "raw input text is empty, oversized, or contains control characters",
            ));
        }
        RawInputStep::Scroll {
            horizontal,
            vertical,
        } if (*horizontal != 0 || *vertical != 0)
            && horizontal.unsigned_abs() <= MAX_RAW_INPUT_SCROLL_DELTA as u32
            && vertical.unsigned_abs() <= MAX_RAW_INPUT_SCROLL_DELTA as u32 => {}
        RawInputStep::Scroll { .. } => {
            return Err(ComputerUseValidationError::InvalidContextReference(
                "raw input scroll is empty or outside the bounded delta",
            ));
        }
        RawInputStep::KeyPress { .. } => {}
    }
    Ok(())
}

fn validate_live_document_action(
    action: &ComputerActionKind,
) -> Result<(), ComputerUseValidationError> {
    let (actual, max) = match action {
        ComputerActionKind::SpreadsheetLive(SpreadsheetLivePatchAction::SetCellNumber {
            value,
        })
        | ComputerActionKind::SpreadsheetCopy(SpreadsheetCopyPatchAction {
            action: SpreadsheetLivePatchAction::SetCellNumber { value },
            ..
        }) => {
            if !office_batch::valid_number_literal(value) {
                return Err(ComputerUseValidationError::InvalidContextReference(
                    "spreadsheet number must be bounded and finite",
                ));
            }
            (value.len(), 128)
        }
        ComputerActionKind::SpreadsheetLive(SpreadsheetLivePatchAction::SetCellValue { value }) => {
            (value.len(), MAX_LIVE_SPREADSHEET_CELL_BYTES)
        }
        ComputerActionKind::SpreadsheetCopy(SpreadsheetCopyPatchAction {
            action: SpreadsheetLivePatchAction::SetCellValue { value },
            ..
        }) => (value.len(), MAX_LIVE_SPREADSHEET_CELL_BYTES),
        ComputerActionKind::SpreadsheetLive(SpreadsheetLivePatchAction::SetCellFormula {
            formula,
        }) => {
            if formula.trim().is_empty() {
                return Err(ComputerUseValidationError::EmptyField(
                    "spreadsheet_live.formula",
                ));
            }
            (formula.len(), MAX_LIVE_SPREADSHEET_FORMULA_BYTES)
        }
        ComputerActionKind::SpreadsheetCopy(SpreadsheetCopyPatchAction {
            action: SpreadsheetLivePatchAction::SetCellFormula { formula },
            ..
        }) => {
            if formula.trim().is_empty() {
                return Err(ComputerUseValidationError::EmptyField(
                    "spreadsheet_copy.formula",
                ));
            }
            (formula.len(), MAX_LIVE_SPREADSHEET_FORMULA_BYTES)
        }
        ComputerActionKind::DocumentLive(DocumentLivePatchAction::ReplaceBodyText { text })
        | ComputerActionKind::PresentationLive(
            PresentationLivePatchAction::ReplaceSlideTitle { text }
            | PresentationLivePatchAction::SetPresenterNotes { text },
        )
        | ComputerActionKind::DocumentCopy(DocumentCopyPatchAction {
            action: DocumentLivePatchAction::ReplaceBodyText { text },
            ..
        })
        | ComputerActionKind::PresentationCopy(PresentationCopyPatchAction {
            action:
                PresentationLivePatchAction::ReplaceSlideTitle { text }
                | PresentationLivePatchAction::SetPresenterNotes { text },
            ..
        }) => (text.len(), MAX_LIVE_DOCUMENT_TEXT_BYTES),
        _ => return Ok(()),
    };
    if actual > max {
        Err(ComputerUseValidationError::OversizedPayload { actual, max })
    } else {
        Ok(())
    }
}

fn batch_document_output(action: &ComputerActionKind) -> Option<&BatchDocumentOutput> {
    match action {
        ComputerActionKind::SpreadsheetCopy(action) => Some(&action.output),
        ComputerActionKind::DocumentCopy(action) => Some(&action.output),
        ComputerActionKind::PresentationCopy(action) => Some(&action.output),
        _ => None,
    }
}

fn require_non_empty(field: &'static str, value: &str) -> Result<(), ComputerUseValidationError> {
    if value.trim().is_empty() {
        Err(ComputerUseValidationError::EmptyField(field))
    } else {
        Ok(())
    }
}

fn validate_encoded_size<T: Serialize>(value: &T) -> Result<(), ComputerUseValidationError> {
    validate_encoded_size_with_limit(value, MAX_COMPUTER_ACTION_PLAN_BYTES)
}

fn validate_encoded_size_with_limit<T: Serialize>(
    value: &T,
    max: usize,
) -> Result<(), ComputerUseValidationError> {
    let actual = serde_json::to_vec(value)
        .map_err(|_| ComputerUseValidationError::OversizedPayload {
            actual: usize::MAX,
            max,
        })?
        .len();
    if actual > max {
        Err(ComputerUseValidationError::OversizedPayload { actual, max })
    } else {
        Ok(())
    }
}

// ============================ Lifecycle ============================

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ComputerActionStartDisposition {
    DefinitelyNotStarted,
    MayHaveStarted,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ComputerActionStarted {
    pub work_id: String,
    pub action_request_id: String,
    pub execution_generation: String,
    pub disposition: ComputerActionStartDisposition,
    /// The worker passed preflight, owns the writer lease, and accepted the
    /// bounded executor. This does not prove native effects or eventual success.
    /// Legacy senders omit this field and therefore provide no acceptance proof.
    #[serde(default)]
    pub executor_accepted: bool,
    pub reason: Option<String>,
}

impl ComputerActionStarted {
    pub fn confirms_executor_acceptance(&self) -> bool {
        self.executor_accepted
            && self.disposition == ComputerActionStartDisposition::MayHaveStarted
            && self.reason.is_none()
    }
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ComputerActionResultClass {
    Verified,
    DefinitelyNotStarted,
    OutcomeUnknown,
    StaleObservation,
    PausedByUser,
    ChangedButUnverified,
    PartiallyApplied,
    RollbackUnsafe,
    NotReady,
    Failed,
    /// Text mutation refused before commit because the observed file version changed.
    VersionConflict,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ComputerActionStepFact {
    pub index: u32,
    pub changed: bool,
    pub verified: bool,
    pub summary: String,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ComputerActionCompleted {
    pub work_id: String,
    pub action_request_id: String,
    pub execution_generation: String,
    pub result: ComputerActionResultClass,
    pub facts: Vec<ComputerActionStepFact>,
    pub message: Option<String>,
    /// Bounded typed output for action families that return semantic state.
    /// File/UI actions leave this absent; raw adapter output is never carried.
    pub output: Option<ComputerActionOutput>,
}

#[allow(clippy::large_enum_variant)]
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ComputerActionOutput {
    Browser(BrowserActionResult),
    CommunicationHandoff(CommunicationDraftHandoff),
    FileArtifact(CreatedFileArtifactOutput),
    WorkDirectory(FileDirectoryResolveOutput),
    TextFileMutation(TextFileMutationOutput),
    RestoreChanges(crate::exec::RestoreChangesOutput),
    TextCreate(TextCreateOutput),
    ApplicationLaunch(crate::application_launch::LaunchApplicationResult),
    DocumentArtifact(crate::document_conversion::DocumentArtifactOutput),
    SkillBundleMaterialized(MaterializedSkillBundleOutput),
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillBundleMaterializeConfirmationDto {
    pub skill_name: String,
    pub skill_version: u64,
    pub target_directory_label: String,
    pub include_assets: bool,
    pub file_count: u32,
    pub asset_count: u32,
    pub total_bytes: u64,
    pub bundle_sha256: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sample_paths: Vec<String>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct MaterializedSkillBundleOutput {
    pub directory: ObjectRef,
    pub subdirectory_name: String,
    pub skill_name: String,
    pub skill_version: u64,
    pub bundle_sha256: String,
    pub file_count: u32,
    pub asset_count: u32,
    pub total_bytes: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sample_paths: Vec<String>,
}

impl MaterializedSkillBundleOutput {
    pub fn validate(&self) -> Result<(), ComputerUseValidationError> {
        let invalid = || {
            ComputerUseValidationError::InvalidContextReference(
                "materialized skill bundle output is invalid",
            )
        };
        if self.directory.object_kind != ObjectKind::Directory
            || self.directory.token.is_empty()
            || self.directory.snapshot_id.is_empty()
            || self.subdirectory_name.is_empty()
            || self.subdirectory_name.len() > 256
            || validate_relative_path(&self.subdirectory_name).is_err()
            || self.skill_name.is_empty()
            || self.skill_name.len() > 64
            || self.skill_version == 0
            || !is_sha256(&self.bundle_sha256)
            || self.file_count == 0
            || self.asset_count > self.file_count
            || self.total_bytes == 0
            || self.total_bytes > MAX_STAGED_ACTION_PAYLOAD_BYTES as u64
            || self.sample_paths.len() > MAX_SKILL_BUNDLE_PREVIEW_PATHS
            || self
                .sample_paths
                .iter()
                .any(|p| validate_relative_path(p).is_err())
        {
            return Err(invalid());
        }
        Ok(())
    }
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct StageComputerActionPayload {
    pub work_id: String,
    pub action_request_id: String,
    pub execution_generation: String,
    pub payload_sha256: String,
    pub total_bytes: u64,
    pub chunk_index: u32,
    pub total_chunks: u32,
    pub chunk_b64: String,
}

impl StageComputerActionPayload {
    pub fn validate(&self) -> Result<(), ComputerUseValidationError> {
        let invalid = || {
            ComputerUseValidationError::InvalidContextReference(
                "invalid staged computer action payload",
            )
        };
        if self.work_id.is_empty()
            || self.action_request_id.is_empty()
            || self.execution_generation.is_empty()
            || !is_sha256(&self.payload_sha256)
            || self.total_bytes == 0
            || self.total_bytes > MAX_STAGED_ACTION_PAYLOAD_BYTES as u64
            || self.total_chunks == 0
            || self.chunk_index >= self.total_chunks
            || self.chunk_b64.is_empty()
            || self.chunk_b64.len() > crate::remote_tool::REMOTE_TOOL_CHUNK_PAYLOAD_LIMIT
        {
            return Err(invalid());
        }
        Ok(())
    }
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct ComputerActionPayloadStaged {
    pub work_id: String,
    pub action_request_id: String,
    pub execution_generation: String,
    pub payload_sha256: String,
    pub chunk_index: u32,
    pub total_chunks: u32,
    pub ready: bool,
}

pub const SKILL_BUNDLE_MAGIC: &[u8; 8] = b"LCXSKB01";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillBundleEntry {
    pub path: String,
    pub is_binary: bool,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SkillBundleEntryRef<'a> {
    pub path: &'a str,
    pub is_binary: bool,
    pub bytes: &'a [u8],
}

pub fn skill_bundle_sha256(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    format!("{:x}", sha2::Sha256::digest(bytes))
}

pub fn encode_skill_bundle(
    entries: &[SkillBundleEntryRef<'_>],
) -> Result<Vec<u8>, ComputerUseValidationError> {
    let invalid =
        || ComputerUseValidationError::InvalidContextReference("invalid skill bundle archive");
    if entries.is_empty() || entries.len() > 512 {
        return Err(invalid());
    }
    let mut sorted = Vec::with_capacity(entries.len());
    for entry in entries {
        validate_relative_path(entry.path).map_err(|_| invalid())?;
        sorted.push(*entry);
    }
    sorted.sort_by(|a, b| a.path.cmp(b.path));
    if sorted.windows(2).any(|pair| pair[0].path == pair[1].path) {
        return Err(invalid());
    }
    let mut total_size: usize = SKILL_BUNDLE_MAGIC.len() + 4;
    for entry in &sorted {
        if entry.path.len() > u16::MAX as usize || entry.bytes.len() > u32::MAX as usize {
            return Err(invalid());
        }
        total_size = total_size
            .checked_add(1 + 2 + entry.path.len() + 4 + entry.bytes.len())
            .filter(|&size| size <= MAX_STAGED_ACTION_PAYLOAD_BYTES)
            .ok_or_else(invalid)?;
    }
    let mut out = Vec::with_capacity(total_size);
    out.extend_from_slice(SKILL_BUNDLE_MAGIC);
    out.extend_from_slice(&(sorted.len() as u32).to_le_bytes());
    for entry in sorted {
        out.push(if entry.is_binary { 1 } else { 0 });
        out.extend_from_slice(&(entry.path.len() as u16).to_le_bytes());
        out.extend_from_slice(entry.path.as_bytes());
        out.extend_from_slice(&(entry.bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(entry.bytes);
    }
    debug_assert_eq!(out.len(), total_size);
    Ok(out)
}

pub fn decode_skill_bundle(
    bytes: &[u8],
) -> Result<Vec<SkillBundleEntry>, ComputerUseValidationError> {
    let invalid =
        || ComputerUseValidationError::InvalidContextReference("invalid skill bundle archive");
    if bytes.len() > MAX_STAGED_ACTION_PAYLOAD_BYTES
        || bytes.len() < SKILL_BUNDLE_MAGIC.len() + 4
        || !bytes.starts_with(SKILL_BUNDLE_MAGIC)
    {
        return Err(invalid());
    }
    let mut cursor = SKILL_BUNDLE_MAGIC.len();
    let count = u32::from_le_bytes(
        bytes[cursor..cursor + 4]
            .try_into()
            .map_err(|_| invalid())?,
    ) as usize;
    cursor += 4;
    if count == 0 || count > 512 {
        return Err(invalid());
    }
    let mut entries = Vec::with_capacity(count);
    let mut prev_path: Option<String> = None;
    for _ in 0..count {
        let flags = *bytes.get(cursor).ok_or_else(invalid)?;
        cursor += 1;
        let is_binary = match flags {
            0 => false,
            1 => true,
            _ => return Err(invalid()),
        };
        let path_len_bytes: [u8; 2] = bytes
            .get(cursor..cursor + 2)
            .ok_or_else(invalid)?
            .try_into()
            .map_err(|_| invalid())?;
        let path_len = u16::from_le_bytes(path_len_bytes) as usize;
        cursor += 2;
        let path_slice = bytes.get(cursor..cursor + path_len).ok_or_else(invalid)?;
        cursor += path_len;
        let path = std::str::from_utf8(path_slice).map_err(|_| invalid())?;
        validate_relative_path(path).map_err(|_| invalid())?;
        if prev_path.as_deref().is_some_and(|prev| prev >= path) {
            return Err(invalid());
        }
        let content_len_bytes: [u8; 4] = bytes
            .get(cursor..cursor + 4)
            .ok_or_else(invalid)?
            .try_into()
            .map_err(|_| invalid())?;
        let content_len = u32::from_le_bytes(content_len_bytes) as usize;
        cursor += 4;
        let content_slice = bytes
            .get(cursor..cursor + content_len)
            .ok_or_else(invalid)?;
        cursor += content_len;
        let path_owned = path.to_owned();
        prev_path = Some(path_owned.clone());
        entries.push(SkillBundleEntry {
            path: path_owned,
            is_binary,
            bytes: content_slice.to_vec(),
        });
    }
    if cursor != bytes.len() {
        return Err(invalid());
    }
    Ok(entries)
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct TextCreateOutput {
    /// Issued only after the published file was read back and verified.
    pub artifact: Option<CreatedFileArtifactOutput>,
    pub recovery: FileRecoveryDescriptor,
}

/// Typed identity for one create-new artifact after the controlled edge has
/// reopened the exact bytes and verified their digest. The opaque file ref is
/// short-lived and device-owned; it lets another reviewed edge Provider consume
/// the same verified object without ever exposing a native path to the model.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct CreatedFileArtifactOutput {
    pub file: ObjectRef,
    pub file_name: String,
    pub media_type: String,
    pub size_bytes: u64,
    pub digest_sha256: String,
    pub content: ContentRef,
}

impl CreatedFileArtifactOutput {
    pub fn validate(&self) -> Result<(), ComputerUseValidationError> {
        if self.file.object_kind != ObjectKind::File
            || self.file.token.is_empty()
            || self.file.snapshot_id.is_empty()
            || self.file_name.is_empty()
            || if self.media_type == office_batch::PPTX_MEDIA_TYPE {
                !office_batch::valid_pptx_leaf(&self.file_name)
            } else if self.media_type == office_batch::DOCX_MEDIA_TYPE && self.file_name.len() > 200
            {
                !office_batch::valid_docx_leaf(&self.file_name)
            } else if self.media_type == office_batch::XLSX_MEDIA_TYPE && self.file_name.len() > 200
            {
                !office_batch::valid_xlsx_leaf(&self.file_name)
            } else {
                self.file_name.len() > 200
            }
            || matches!(self.file_name.as_str(), "." | "..")
            || self.file_name.ends_with(['.', ' '])
            || self
                .file_name
                .chars()
                .any(|character| character.is_control() || "\\/:*?\"<>|".contains(character))
            || self.media_type.is_empty()
            || self.media_type.len() > 256
            || (self.size_bytes == 0 && self.media_type != "text/plain;charset=utf-8")
            || self.digest_sha256.len() != 64
            || !self
                .digest_sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(ComputerUseValidationError::InvalidContextReference(
                "created artifact output is invalid",
            ));
        }
        self.content.validate().map_err(|_| {
            ComputerUseValidationError::InvalidContextReference(
                "created artifact content reference is invalid",
            )
        })?;
        match &self.content {
            ContentRef::Artifact {
                artifact_id,
                sha256,
                size_bytes,
                media_type,
            } if artifact_id == &self.file.token
                && sha256 == &self.digest_sha256
                && size_bytes == &self.size_bytes
                && media_type == &self.media_type =>
            {
                Ok(())
            }
            _ => Err(ComputerUseValidationError::InvalidContextReference(
                "created artifact identity does not match its content reference",
            )),
        }
    }
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ComputerActionCancel {
    pub work_id: String,
    pub action_request_id: String,
    pub execution_generation: String,
    pub reason: String,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ComputerActionStateQuery {
    pub work_id: String,
    pub action_request_id: String,
    pub execution_generation: String,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ComputerActionPhase {
    Approved,
    Dispatching,
    MayHaveStarted,
    CancelRequested,
    Completed,
    OutcomeUnknown,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ComputerActionStateReport {
    pub work_id: String,
    pub action_request_id: String,
    pub execution_generation: String,
    pub phase: ComputerActionPhase,
    pub result: Option<ComputerActionResultClass>,
}

// ============================ Dynamic readiness ============================

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ComputerUseReadinessReason {
    DisabledByLocalCeiling,
    UnsupportedPlatform,
    UnsupportedServerVersion,
    NoInteractiveSession,
    NoDisplaySelected,
    AdapterUnavailable,
    PermissionMissing,
    SupportedInstallationMissing,
    ApplicationNotRunning,
    AdapterMismatch,
    NoActiveDocument,
    HumanWriterActive,
    AiWriterActive,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ComputerUseCapabilityReadiness {
    pub capability: Capability,
    pub adapter: ComputerUseAdapterRef,
    pub supported: bool,
    pub ready: bool,
    pub reason: Option<ComputerUseReadinessReason>,
}

/// Edge-issued object references that freeze an otherwise dynamic capability
/// target for one bounded Agent turn. They remain internal to the
/// signal/manager control plane and are never projected into the browser
/// capability directory.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ComputerUseContextReference {
    pub capability: Capability,
    pub object_ref: ObjectRef,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ComputerUseReadiness {
    pub schema_version: u16,
    pub revision: u64,
    pub observed_at: String,
    pub expires_at: String,
    pub server_api_version: i32,
    pub os: String,
    /// Absolute Home directory of the OS user that owns this interactive
    /// worker. This is runtime guidance for the Agent, never authority.
    pub interactive_user_home: Option<String>,
    pub interactive_session_incarnation: String,
    pub local_ceiling_revision: u64,
    /// Stamped by the host daemon from its current command ceiling.
    #[serde(default)]
    pub unattended_command_execution: bool,
    /// Stamped by the host daemon from its current desktop-action no-review switch.
    /// Completely independent of `unattended_command_execution` and `exec_enabled`.
    #[serde(default)]
    pub unattended_desktop_actions: bool,
    /// Stamped by the host daemon from its current whole-output input no-review switch.
    /// Completely independent of `unattended_command_execution` and `unattended_desktop_actions`.
    #[serde(default)]
    pub unattended_output_input: bool,
    /// Whether this worker can run commands in the write sandbox, probed once
    /// at worker start. No default: a missing report must not read as
    /// supported or unsupported by accident.
    pub exec_sandbox: crate::exec::ExecSandboxSupport,
    /// The account this worker runs commands as. No default: a missing
    /// report must never read as an unprivileged identity.
    pub exec_identity: crate::exec::ExecIdentity,
    pub capabilities: Vec<ComputerUseCapabilityReadiness>,
    #[serde(default)]
    pub context_references: Vec<ComputerUseContextReference>,
}

impl ComputerUseReadiness {
    pub fn validate(&self) -> Result<(), ComputerUseValidationError> {
        validate_schema(self.schema_version)?;
        for (field, value) in [
            ("observed_at", self.observed_at.as_str()),
            ("expires_at", self.expires_at.as_str()),
            ("os", self.os.as_str()),
            (
                "interactive_session_incarnation",
                self.interactive_session_incarnation.as_str(),
            ),
        ] {
            require_non_empty(field, value)?;
        }
        if self.capabilities.len() > MAX_COMPUTER_USE_READINESS_ENTRIES {
            return Err(ComputerUseValidationError::TooManyReadinessEntries {
                actual: self.capabilities.len(),
                max: MAX_COMPUTER_USE_READINESS_ENTRIES,
            });
        }
        if self.context_references.len() > MAX_COMPUTER_USE_READINESS_ENTRIES {
            return Err(ComputerUseValidationError::TooManyReadinessEntries {
                actual: self.context_references.len(),
                max: MAX_COMPUTER_USE_READINESS_ENTRIES,
            });
        }
        let mut referenced = std::collections::HashSet::new();
        for reference in &self.context_references {
            for (field, value) in [
                ("context_ref.token", reference.object_ref.token.as_str()),
                (
                    "context_ref.snapshot_id",
                    reference.object_ref.snapshot_id.as_str(),
                ),
            ] {
                require_non_empty(field, value)?;
            }
            if !referenced.insert(reference.capability)
                || !self
                    .capabilities
                    .iter()
                    .any(|entry| entry.capability == reference.capability && entry.ready)
            {
                return Err(ComputerUseValidationError::InvalidContextReference(
                    "capability is duplicated or not ready",
                ));
            }
            let live_target_matches = match reference.capability {
                Capability::DesktopInspectUi => {
                    reference.object_ref.object_kind == ObjectKind::DesktopSession
                }
                Capability::SpreadsheetInspectLive | Capability::SpreadsheetUpdateLiveConfirmed => {
                    reference.object_ref.object_kind == ObjectKind::Range
                }
                Capability::DocumentInspectLive | Capability::DocumentReplaceLiveBodyConfirmed => {
                    reference.object_ref.object_kind == ObjectKind::Document
                }
                Capability::PresentationInspectLive
                | Capability::PresentationUpdateLiveConfirmed => {
                    reference.object_ref.object_kind == ObjectKind::Slide
                }
                _ => true,
            };
            if !live_target_matches {
                return Err(ComputerUseValidationError::InvalidContextReference(
                    "live document capability requires its typed current object",
                ));
            }
            if matches!(
                reference.capability,
                Capability::BrowserObserve
                    | Capability::BrowserNavigateConfirmed
                    | Capability::BrowserInputConfirmed
            ) && reference.object_ref.object_kind != ObjectKind::BrowserSurface
            {
                return Err(ComputerUseValidationError::InvalidContextReference(
                    "browser capability requires a browser surface object",
                ));
            }
            if reference.capability == Capability::DraftPrepareEmailConfirmed
                && reference.object_ref.object_kind != ObjectKind::Application
            {
                return Err(ComputerUseValidationError::InvalidContextReference(
                    "Outlook handoff capability requires an application object",
                ));
            }
        }
        for entry in &self.capabilities {
            validate_adapter(&entry.adapter)?;
            if entry.ready && (!entry.supported || entry.reason.is_some()) {
                return Err(ComputerUseValidationError::EmptyField(
                    "ready capability must be supported and have no reason",
                ));
            }
            if !entry.ready && entry.reason.is_none() {
                return Err(ComputerUseValidationError::EmptyField(
                    "unready capability reason",
                ));
            }
        }
        validate_encoded_size_with_limit(self, MAX_COMPUTER_USE_READINESS_BYTES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(token: &str) -> ObjectRef {
        ObjectRef {
            token: token.to_string(),
            snapshot_id: "snapshot-1".to_string(),
            object_kind: ObjectKind::UiElement,
        }
    }

    fn step(token: &str) -> ComputerActionStep {
        ComputerActionStep {
            target: object(token),
            action: ComputerActionKind::UiInApplication {
                application: ObjectRef {
                    object_kind: ObjectKind::Application,
                    ..object("app")
                },
                action: UiSemanticAction::Invoke,
            },
            before_summary: "button is idle".to_string(),
            after_intent: "invoke the button".to_string(),
            verification: "button state changes".to_string(),
        }
    }

    fn plan() -> SealedComputerActionPlan {
        SealedComputerActionPlan {
            turn_scope: None,
            schema_version: COMPUTER_USE_SCHEMA_VERSION,
            work_id: "work-1".to_string(),
            action_request_id: "action-1".to_string(),
            execution_generation: "generation-1".to_string(),
            device_id: "device-1".to_string(),
            interactive_session_incarnation: "session-1".to_string(),
            adapter: ComputerUseAdapterRef {
                kind: ComputerUseAdapterKind::WindowsUia,
                version: "1".to_string(),
            },
            approval_id: "approval-1".to_string(),
            approved_actor_id: "owner-1".to_string(),
            draft_hash: "sha256:draft".to_string(),
            expires_at: "2026-08-23T12:00:00Z".to_string(),
            timeout_ms: 10_000,
            actions: vec![step("token-1")],
        }
    }

    fn raw_plan(step: RawInputStep) -> SealedComputerActionPlan {
        let mut sealed = plan();
        sealed.adapter = ComputerUseAdapterRef {
            kind: ComputerUseAdapterKind::WindowsRawInput,
            version: "1".into(),
        };
        sealed.actions = vec![ComputerActionStep {
            target: ObjectRef {
                token: "application-1".into(),
                snapshot_id: "snapshot-1".into(),
                object_kind: ObjectKind::Application,
            },
            action: ComputerActionKind::RawInput(RawInputAction {
                screen: RawInputScreenContext {
                    display: r"\\.\DISPLAY1".into(),
                    width: 1920,
                    height: 1080,
                    dpi_x: 96,
                    dpi_y: 96,
                },
                observation_id: None,
                step,
            }),
            before_summary: "foreground application and screen were observed".into(),
            after_intent: "perform one raw-input fallback step".into(),
            verification: "observe application state again".into(),
        }];
        sealed
    }

    #[test]
    fn preview_and_dispatch_require_supported_adapter_and_safe_number() {
        let mut sealed = plan();
        for (action, valid) in [
            (UiSemanticAction::SetExpanded { desired: true }, true),
            (UiSemanticAction::SetRangeValue { value: 37.5 }, true),
            (
                UiSemanticAction::SetRangeValue {
                    value: f64::INFINITY,
                },
                false,
            ),
            (UiSemanticAction::SetRangeValue { value: f64::NAN }, false),
            (
                UiSemanticAction::SetRangeValue {
                    value: 9_007_199_254_740_992.0,
                },
                false,
            ),
        ] {
            let ComputerActionKind::UiInApplication { action: slot, .. } =
                &mut sealed.actions[0].action
            else {
                unreachable!()
            };
            *slot = action;
            for kind in [
                ComputerUseAdapterKind::WindowsUia,
                ComputerUseAdapterKind::LinuxAtspi,
                ComputerUseAdapterKind::MacosAccessibility,
            ] {
                sealed.adapter.kind = kind;
                assert_eq!(
                    sealed.validate().is_ok(),
                    valid && kind == ComputerUseAdapterKind::WindowsUia
                );
            }
        }
    }

    #[test]
    fn numeric_and_expansion_actions_round_trip_serde_and_wincode() {
        let cfg = wincode::config::Configuration::default();
        for action in [
            UiSemanticAction::SetRangeValue { value: -37.5 },
            UiSemanticAction::SetExpanded { desired: true },
            UiSemanticAction::SetExpanded { desired: false },
        ] {
            let encoded = serde_json::to_string(&action).unwrap();
            assert_eq!(
                serde_json::from_str::<UiSemanticAction>(&encoded).unwrap(),
                action
            );
            let bytes = wincode::config::serialize(&action, cfg).unwrap();
            let decoded: UiSemanticAction = wincode::config::deserialize(&bytes, cfg).unwrap();
            assert_eq!(decoded, action);
        }
        let values = (
            UiRangeValue {
                value: 0.5,
                minimum: -1.,
                maximum: 1.,
                read_only: false,
                small_change: None,
                large_change: Some(0.5),
            },
            UiExpansionState::PartiallyExpanded,
        );
        let data = wincode::config::serialize(&values, cfg).unwrap();
        let decoded: (UiRangeValue, UiExpansionState) =
            wincode::config::deserialize(&data, cfg).unwrap();
        assert_eq!(decoded, values);
    }

    #[test]
    fn document_conversion_seals_only_with_its_exact_directory_and_valid_action() {
        use crate::document_conversion::{
            DOCUMENT_CONVERSION_ADAPTER_VERSION, DocumentConversionKind, DocumentConversionOptions,
            DocumentConvertAction,
        };
        let mut sealed = plan();
        sealed.adapter = ComputerUseAdapterRef {
            kind: ComputerUseAdapterKind::DocumentConversion,
            version: DOCUMENT_CONVERSION_ADAPTER_VERSION.into(),
        };
        sealed.actions[0].target.object_kind = ObjectKind::Directory;
        sealed.actions[0].action = ComputerActionKind::DocumentConversion(DocumentConvertAction {
            source: ObjectRef {
                object_kind: ObjectKind::File,
                ..object("source")
            },
            destination_parent: sealed.actions[0].target.clone(),
            expected_source_sha256: Some("a".repeat(64)),
            output_name: "converted.pdf".into(),
            conversion: DocumentConversionOptions {
                kind: DocumentConversionKind::MarkdownToPdf,
                pages: vec![],
                page_markers: None,
            },
        });
        assert!(sealed.validate().is_ok());
        let mut changed = sealed.clone();
        changed.adapter.kind = ComputerUseAdapterKind::FileSystem;
        assert_eq!(
            changed.validate(),
            Err(ComputerUseValidationError::IncompatibleActionAdapter)
        );
        let mut changed = sealed.clone();
        changed.actions[0].target.token = "another-directory".into();
        assert!(changed.validate().is_err());
        let ComputerActionKind::DocumentConversion(action) = &mut sealed.actions[0].action else {
            unreachable!();
        };
        action.output_name = "../outside.pdf".into();
        assert!(sealed.validate().is_err());
    }

    #[test]
    fn turn_scope_is_optional_for_legacy_json_but_validated_when_present() {
        let mut sealed = plan();
        let legacy = serde_json::to_value(&sealed).unwrap();
        assert!(legacy.get("turn_scope").is_none());
        assert!(
            serde_json::from_value::<SealedComputerActionPlan>(legacy)
                .unwrap()
                .turn_scope
                .is_none()
        );
        let scope = ComputerActionTurnScope {
            desktop: None,
            conversation_id: "conversation".into(),
            turn_id: "turn".into(),
            input_revision: 2,
            lease_token: 3,
        };
        sealed.turn_scope = Some(scope.clone());
        sealed.validate().unwrap();
        assert_eq!(
            serde_json::from_value::<SealedComputerActionPlan>(
                serde_json::to_value(&sealed).unwrap()
            )
            .unwrap(),
            sealed
        );
        for invalid in [
            ComputerActionTurnScope {
                conversation_id: " ".into(),
                ..scope.clone()
            },
            ComputerActionTurnScope {
                turn_id: "x".repeat(257),
                ..scope.clone()
            },
            ComputerActionTurnScope {
                turn_id: "bad\nturn".into(),
                ..scope.clone()
            },
            ComputerActionTurnScope {
                input_revision: 0,
                ..scope.clone()
            },
            ComputerActionTurnScope {
                lease_token: u64::MAX,
                ..scope.clone()
            },
        ] {
            sealed.turn_scope = Some(invalid);
            assert!(sealed.validate().is_err());
        }
        let mut unknown = serde_json::to_value(scope).unwrap();
        unknown["authority"] = serde_json::json!("untrusted");
        assert!(serde_json::from_value::<ComputerActionTurnScope>(unknown).is_err());
    }

    #[test]
    fn sealed_plan_round_trips_and_validates() {
        let plan = plan();
        plan.validate().expect("valid plan");
        let encoded = serde_json::to_string(&plan).expect("encode");
        let decoded: SealedComputerActionPlan = serde_json::from_str(&encoded).expect("decode");
        assert_eq!(decoded, plan);
    }

    #[test]
    fn raw_input_is_single_step_bounded_and_uses_independent_capability() {
        let mut sealed = raw_plan(RawInputStep::Click {
            x: 1919,
            y: 1079,
            button: RawInputMouseButton::Primary,
        });
        sealed.validate().expect("bounded raw input plan");
        assert_eq!(
            sealed.actions[0].action.required_capability(),
            Capability::DesktopSendRawInputConfirmed
        );

        if let ComputerActionKind::RawInput(action) = &mut sealed.actions[0].action {
            action.step = RawInputStep::Click {
                x: 1920,
                y: 0,
                button: RawInputMouseButton::Primary,
            };
        }
        assert!(sealed.validate().is_err());

        let mut batched = raw_plan(RawInputStep::KeyPress {
            key: RawInputKey::Enter,
        });
        batched.actions.push(batched.actions[0].clone());
        assert!(batched.validate().is_err());

        let control_text = raw_plan(RawInputStep::TypeText {
            text: "unsafe\ntext".into(),
        });
        assert!(control_text.validate().is_err());

        let overflowing_scroll = raw_plan(RawInputStep::Scroll {
            horizontal: i32::MIN,
            vertical: 0,
        });
        assert!(overflowing_scroll.validate().is_err());
    }

    #[test]
    fn object_ref_debug_redacts_the_opaque_token() {
        let rendered = format!("{:?}", object("secret-token"));
        assert!(!rendered.contains("secret-token"));
        assert!(rendered.contains("[redacted]"));
    }

    #[test]
    fn text_mutations_require_closed_bounded_inputs_and_complete_version() {
        let mut directory = object("directory-token");
        directory.object_kind = ObjectKind::Directory;
        let update = |change| FilePatchAction::UpdateText {
            directory: directory.clone(),
            expected_sha256: "a".repeat(64),
            change,
        };
        let edit = |old_text: &str, new_text: &str| TextEdit {
            old_text: old_text.into(),
            new_text: new_text.into(),
            replace_all: false,
        };
        assert!(
            update(TextFileChange::Write {
                content_utf8: String::new()
            })
            .validate_text_mutation()
            .is_ok()
        );
        assert!(
            update(TextFileChange::Write {
                content_utf8: "界".repeat(21_846)
            })
            .validate_text_mutation()
            .is_err()
        );
        assert!(
            update(TextFileChange::Edit {
                edits: vec![edit("old", "new"); MAX_TEXT_EDITS]
            })
            .validate_text_mutation()
            .is_ok()
        );
        for edits in [
            vec![],
            vec![edit("old", "new"); MAX_TEXT_EDITS + 1],
            vec![edit("", "new")],
        ] {
            assert!(
                update(TextFileChange::Edit { edits })
                    .validate_text_mutation()
                    .is_err()
            );
        }
        // An omitted replace_all is the same edit as an explicit false.
        assert_eq!(
            serde_json::from_str::<TextEdit>(r#"{"old_text":"a","new_text":"b"}"#).unwrap(),
            edit("a", "b")
        );
        let deletion = FilePatchAction::DeleteText {
            directory,
            expected_sha256: "partial-read".into(),
        };
        assert!(deletion.validate_text_mutation().is_err());
        assert!(
            serde_json::from_str::<TextFileChange>(
                r#"{"kind":"write","content_utf8":"new","script":"rm"}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<FilePatchAction>(
                r#"{"kind":"apply_text_patch","params":{"patch":"arbitrary program"}}"#
            )
            .is_err()
        );
        assert!(serde_json::from_str::<FilePatchAction>(r#"{"kind":"delete"}"#).is_err());
    }

    #[test]
    fn explicit_executor_acceptance_never_reinterprets_legacy_start_disposition() {
        let legacy = serde_json::json!({
            "work_id":"work", "action_request_id":"action", "execution_generation":"generation",
            "disposition":"may_have_started", "reason":null
        });
        let mut started: ComputerActionStarted = serde_json::from_value(legacy).unwrap();
        assert!(!started.confirms_executor_acceptance());
        started.executor_accepted = true;
        assert!(started.confirms_executor_acceptance());
        let round_trip: ComputerActionStarted =
            serde_json::from_str(&serde_json::to_string(&started).unwrap()).unwrap();
        assert_eq!(round_trip, started);
        started.disposition = ComputerActionStartDisposition::DefinitelyNotStarted;
        assert!(!started.confirms_executor_acceptance());
        started.disposition = ComputerActionStartDisposition::MayHaveStarted;
        started.reason = Some("refused".into());
        assert!(!started.confirms_executor_acceptance());
    }

    #[test]
    fn created_artifact_output_binds_file_ref_to_content_digest() {
        let file = ObjectRef {
            token: "artifact-token-1".into(),
            snapshot_id: "worker-1:1".into(),
            object_kind: ObjectKind::File,
        };
        let mut output = CreatedFileArtifactOutput {
            file: file.clone(),
            file_name: "report.docx".into(),
            media_type: "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
                .into(),
            size_bytes: 42,
            digest_sha256: "d".repeat(64),
            content: ContentRef::Artifact {
                artifact_id: file.token,
                sha256: "d".repeat(64),
                size_bytes: 42,
                media_type:
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.document".into(),
            },
        };
        output.validate().unwrap();
        output.digest_sha256 = "e".repeat(64);
        assert!(output.validate().is_err());
    }

    #[test]
    fn empty_text_artifact_keeps_a_verified_reusable_reference() {
        let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let mut output = CreatedFileArtifactOutput {
            file: ObjectRef {
                token: "empty-file".into(),
                snapshot_id: "worker:1".into(),
                object_kind: ObjectKind::File,
            },
            file_name: "empty.txt".into(),
            media_type: "text/plain;charset=utf-8".into(),
            size_bytes: 0,
            digest_sha256: digest.into(),
            content: ContentRef::Artifact {
                artifact_id: "empty-file".into(),
                sha256: digest.into(),
                size_bytes: 0,
                media_type: "text/plain;charset=utf-8".into(),
            },
        };
        output.validate().unwrap();
        output.digest_sha256 = "a".repeat(64);
        assert!(output.validate().is_err());
        output.digest_sha256 = digest.into();
        output.media_type = "application/zip".into();
        assert!(output.validate().is_err());
    }

    #[test]
    fn lifecycle_bound_ui_steps_allow_distinct_observation_snapshots() {
        let mut same_target = plan();
        same_target.actions.push(step("token-1"));
        same_target
            .validate()
            .expect("one target may have multiple typed steps");

        let mut mixed = plan();
        let mut other = step("token-2");
        other.target.snapshot_id = "snapshot-2".to_string();
        mixed.actions.push(other);
        mixed
            .validate()
            .expect("native UI identities are independent of observation snapshots");
        if let ComputerActionKind::UiInApplication { application, .. } =
            &mut mixed.actions[1].action
        {
            application.token = "another-app".into();
        }
        assert!(mixed.validate().is_err());
    }

    #[test]
    fn mutation_capability_is_derived_from_the_typed_action() {
        assert_eq!(
            ComputerActionKind::UiInApplication {
                application: ObjectRef {
                    object_kind: ObjectKind::Application,
                    ..object("app")
                },
                action: UiSemanticAction::Focus
            }
            .required_capability(),
            Capability::DesktopRunUiActionsConfirmed
        );
        assert_eq!(
            ComputerActionKind::File(FilePatchAction::DeleteText {
                directory: ObjectRef {
                    object_kind: ObjectKind::Directory,
                    token: "directory".into(),
                    snapshot_id: "snapshot".into(),
                },
                expected_sha256: "a".repeat(64),
            })
            .required_capability(),
            Capability::FileDeleteTextConfirmed
        );
    }

    #[test]
    fn draft_adapter_and_target_must_match_the_typed_action() {
        let mut draft = ComputerActionDraft {
            schema_version: COMPUTER_USE_SCHEMA_VERSION,
            adapter: ComputerUseAdapterRef {
                kind: ComputerUseAdapterKind::IworkNumbers,
                version: "iwork/v1".into(),
            },
            risk: RiskLevel::Medium,
            reversible: true,
            data_egress: false,
            actions: vec![step("token-1")],
        };
        assert_eq!(
            draft.validate(),
            Err(ComputerUseValidationError::IncompatibleActionAdapter)
        );
        draft.actions[0].action =
            ComputerActionKind::SpreadsheetLive(SpreadsheetLivePatchAction::SetCellValue {
                value: "text".into(),
            });
        assert_eq!(
            draft.validate(),
            Err(ComputerUseValidationError::IncompatibleActionTarget)
        );
        draft.actions[0].target.object_kind = ObjectKind::Range;
        draft.validate().unwrap();
    }

    #[test]
    fn iwork_adapters_accept_only_their_provider_neutral_actions_and_targets() {
        let cases = [
            (
                ComputerUseAdapterKind::IworkNumbers,
                ObjectKind::Range,
                ComputerActionKind::SpreadsheetLive(SpreadsheetLivePatchAction::SetCellValue {
                    value: "42".into(),
                }),
                Capability::SpreadsheetUpdateLiveConfirmed,
            ),
            (
                ComputerUseAdapterKind::IworkPages,
                ObjectKind::Document,
                ComputerActionKind::DocumentLive(DocumentLivePatchAction::ReplaceBodyText {
                    text: "body".into(),
                }),
                Capability::DocumentReplaceLiveBodyConfirmed,
            ),
            (
                ComputerUseAdapterKind::IworkKeynote,
                ObjectKind::Slide,
                ComputerActionKind::PresentationLive(
                    PresentationLivePatchAction::SetPresenterNotes {
                        text: "notes".into(),
                    },
                ),
                Capability::PresentationUpdateLiveConfirmed,
            ),
        ];
        for (adapter_kind, object_kind, action, capability) in cases {
            let mut draft = ComputerActionDraft {
                schema_version: COMPUTER_USE_SCHEMA_VERSION,
                adapter: ComputerUseAdapterRef {
                    kind: adapter_kind,
                    version: "iwork-scripting-bridge/v1".into(),
                },
                risk: RiskLevel::Medium,
                reversible: true,
                data_egress: false,
                actions: vec![ComputerActionStep {
                    target: ObjectRef {
                        object_kind,
                        ..object("iwork-target")
                    },
                    action,
                    before_summary: "exact prior value digest".into(),
                    after_intent: "apply bounded typed patch".into(),
                    verification: "exact semantic read-back".into(),
                }],
            };
            assert_eq!(draft.actions[0].action.required_capability(), capability);
            draft.validate().unwrap();
            draft.adapter.kind = ComputerUseAdapterKind::MacosAccessibility;
            assert_eq!(
                draft.validate(),
                Err(ComputerUseValidationError::IncompatibleActionAdapter)
            );
        }
    }

    #[test]
    fn live_document_actions_are_bounded_and_formula_must_be_non_empty() {
        let mut draft = ComputerActionDraft {
            schema_version: COMPUTER_USE_SCHEMA_VERSION,
            adapter: ComputerUseAdapterRef {
                kind: ComputerUseAdapterKind::IworkNumbers,
                version: "iwork-scripting-bridge/v1".into(),
            },
            risk: RiskLevel::Medium,
            reversible: true,
            data_egress: false,
            actions: vec![ComputerActionStep {
                target: ObjectRef {
                    object_kind: ObjectKind::Range,
                    ..object("numbers-cell")
                },
                action: ComputerActionKind::SpreadsheetLive(
                    SpreadsheetLivePatchAction::SetCellFormula {
                        formula: "   ".into(),
                    },
                ),
                before_summary: "prior cell digest".into(),
                after_intent: "set formula".into(),
                verification: "formula and formatted value read-back".into(),
            }],
        };
        assert_eq!(
            draft.validate(),
            Err(ComputerUseValidationError::EmptyField(
                "spreadsheet_live.formula"
            ))
        );
        draft.actions[0].action =
            ComputerActionKind::SpreadsheetLive(SpreadsheetLivePatchAction::SetCellValue {
                value: "x".repeat(MAX_LIVE_SPREADSHEET_CELL_BYTES + 1),
            });
        assert_eq!(
            draft.validate(),
            Err(ComputerUseValidationError::OversizedPayload {
                actual: MAX_LIVE_SPREADSHEET_CELL_BYTES + 1,
                max: MAX_LIVE_SPREADSHEET_CELL_BYTES,
            })
        );
    }

    #[test]
    fn batch_document_plan_requires_a_safe_native_leaf_and_directory_output() {
        let destination = ObjectRef {
            object_kind: ObjectKind::Directory,
            ..object("output-directory")
        };
        let mut draft = ComputerActionDraft {
            schema_version: COMPUTER_USE_SCHEMA_VERSION,
            adapter: ComputerUseAdapterRef {
                kind: ComputerUseAdapterKind::IworkNumbers,
                version: "iwork-scripting-bridge/v1".into(),
            },
            risk: RiskLevel::Medium,
            reversible: true,
            data_egress: false,
            actions: vec![ComputerActionStep {
                target: ObjectRef {
                    object_kind: ObjectKind::Range,
                    ..object("numbers-cell")
                },
                action: ComputerActionKind::SpreadsheetCopy(SpreadsheetCopyPatchAction {
                    output: BatchDocumentOutput {
                        destination_parent: destination,
                        native_file_name: "reviewed-copy.numbers".into(),
                    },
                    action: SpreadsheetLivePatchAction::SetCellValue { value: "42".into() },
                }),
                before_summary: "selected source digest and prior cell value".into(),
                after_intent: "create a new native Numbers copy".into(),
                verification: "native reopen plus private XLSX export".into(),
            }],
        };
        assert_eq!(
            draft.validate(),
            Err(ComputerUseValidationError::IncompatibleActionAdapter)
        );
        draft.adapter = ComputerUseAdapterRef {
            kind: ComputerUseAdapterKind::OfficeExcel,
            version: office_batch::XLSX_ADAPTER_VERSION.into(),
        };
        if let ComputerActionKind::SpreadsheetCopy(action) = &mut draft.actions[0].action {
            action.output.native_file_name = "reviewed-copy.xlsx".into();
        }
        draft.validate().unwrap();

        if let ComputerActionKind::SpreadsheetCopy(action) = &mut draft.actions[0].action {
            action.output.destination_parent.object_kind = ObjectKind::File;
        }
        assert_eq!(
            draft.validate(),
            Err(ComputerUseValidationError::InvalidContextReference(
                "batch document output requires a directory reference"
            ))
        );
        if let ComputerActionKind::SpreadsheetCopy(action) = &mut draft.actions[0].action {
            action.output.destination_parent.object_kind = ObjectKind::Directory;
            action.output.native_file_name = "../overwrite.xlsx".into();
        }
        assert_eq!(
            draft.validate(),
            Err(ComputerUseValidationError::InvalidContextReference(
                "batch spreadsheet output must be a safe Windows XLSX leaf name"
            ))
        );
        if let ComputerActionKind::SpreadsheetCopy(action) = &mut draft.actions[0].action {
            action.output.native_file_name = format!("{}.xlsx", "x".repeat(251));
        }
        assert!(matches!(
            draft.validate(),
            Err(ComputerUseValidationError::OversizedPayload { max: 255, .. })
        ));
    }

    #[test]
    fn readiness_requires_explicit_unavailable_reason() {
        let readiness = ComputerUseReadiness {
            schema_version: COMPUTER_USE_SCHEMA_VERSION,
            revision: 1,
            observed_at: "2026-08-23T11:00:00Z".to_string(),
            expires_at: "2026-08-23T11:01:00Z".to_string(),
            server_api_version: 1,
            os: "windows".to_string(),
            interactive_user_home: None,
            interactive_session_incarnation: "session-1".to_string(),
            local_ceiling_revision: 1,
            unattended_command_execution: false,
            unattended_desktop_actions: false,
            unattended_output_input: false,
            exec_sandbox: crate::exec::ExecSandboxSupport::Supported,
            exec_identity: crate::exec::ExecIdentity {
                elevated: false,
                system: false,
                root: false,
            },
            capabilities: vec![ComputerUseCapabilityReadiness {
                capability: Capability::DesktopInspectUi,
                adapter: ComputerUseAdapterRef {
                    kind: ComputerUseAdapterKind::WindowsUia,
                    version: "1".to_string(),
                },
                supported: true,
                ready: false,
                reason: None,
            }],
            context_references: Vec::new(),
        };
        assert!(readiness.validate().is_err());
        let mut previous = readiness;
        previous.schema_version = 2;
        assert!(matches!(
            previous.validate(),
            Err(ComputerUseValidationError::UnsupportedSchemaVersion { actual: 2 })
        ));
    }

    #[test]
    fn readiness_binds_a_ready_live_capability_to_an_exact_document_ref() {
        let mut document = object("office-document-token");
        document.object_kind = ObjectKind::Document;
        let mut readiness = ComputerUseReadiness {
            schema_version: COMPUTER_USE_SCHEMA_VERSION,
            revision: 1,
            observed_at: "2026-08-23T11:00:00Z".into(),
            expires_at: "2026-08-23T11:01:00Z".into(),
            server_api_version: 1,
            os: "macos".into(),
            interactive_user_home: None,
            interactive_session_incarnation: "session-1".into(),
            local_ceiling_revision: 1,
            unattended_command_execution: false,
            unattended_desktop_actions: false,
            unattended_output_input: false,
            exec_sandbox: crate::exec::ExecSandboxSupport::Unsupported(
                crate::exec::ExecSandboxUnsupportedReason::NotImplemented,
            ),
            exec_identity: crate::exec::ExecIdentity {
                elevated: true,
                system: false,
                root: false,
            },
            capabilities: vec![ComputerUseCapabilityReadiness {
                capability: Capability::DocumentInspectLive,
                adapter: ComputerUseAdapterRef {
                    kind: ComputerUseAdapterKind::IworkPages,
                    version: "iwork/v1".into(),
                },
                supported: true,
                ready: true,
                reason: None,
            }],
            context_references: vec![ComputerUseContextReference {
                capability: Capability::DocumentInspectLive,
                object_ref: document,
            }],
        };
        readiness.validate().unwrap();
        // The sandbox capability and identity are required on the wire.
        let encoded = serde_json::to_value(&readiness).unwrap();
        assert_eq!(
            encoded["exec_sandbox"],
            serde_json::json!({"state":"unsupported","reason":"not_implemented"})
        );
        for field in ["exec_sandbox", "exec_identity"] {
            let mut missing = encoded.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(
                serde_json::from_value::<ComputerUseReadiness>(missing).is_err(),
                "{field}"
            );
        }
        readiness.context_references[0].object_ref.object_kind = ObjectKind::File;
        assert!(readiness.validate().is_err());
    }

    #[test]
    fn extended_raw_input_steps_validate_bounds_and_modifiers() {
        let valid_double = raw_plan(RawInputStep::DoubleClick {
            x: 10,
            y: 20,
            button: RawInputMouseButton::Primary,
        });
        assert!(valid_double.validate().is_ok());

        let oob_double = raw_plan(RawInputStep::DoubleClick {
            x: 1920,
            y: 20,
            button: RawInputMouseButton::Primary,
        });
        assert!(oob_double.validate().is_err());

        let valid_hover = raw_plan(RawInputStep::Hover { x: 100, y: 200 });
        assert!(valid_hover.validate().is_ok());

        let valid_drag = raw_plan(RawInputStep::Drag {
            from_x: 10,
            from_y: 10,
            to_x: 200,
            to_y: 150,
            button: RawInputMouseButton::Primary,
        });
        assert!(valid_drag.validate().is_ok());

        let zero_drag = raw_plan(RawInputStep::Drag {
            from_x: 10,
            from_y: 10,
            to_x: 10,
            to_y: 10,
            button: RawInputMouseButton::Primary,
        });
        assert!(zero_drag.validate().is_err());

        let valid_hotkey = raw_plan(RawInputStep::Hotkey {
            modifiers: vec![RawInputModifier::Ctrl, RawInputModifier::Shift],
            key: RawInputKey::Tab,
        });
        assert!(valid_hotkey.validate().is_ok());

        let empty_hotkey = raw_plan(RawInputStep::Hotkey {
            modifiers: vec![],
            key: RawInputKey::Enter,
        });
        assert!(empty_hotkey.validate().is_err());

        let dup_hotkey = raw_plan(RawInputStep::Hotkey {
            modifiers: vec![RawInputModifier::Ctrl, RawInputModifier::Ctrl],
            key: RawInputKey::Tab,
        });
        assert!(dup_hotkey.validate().is_err());

        let too_many_hotkey = raw_plan(RawInputStep::Hotkey {
            modifiers: vec![
                RawInputModifier::Ctrl,
                RawInputModifier::Alt,
                RawInputModifier::Shift,
                RawInputModifier::Meta,
            ],
            key: RawInputKey::Tab,
        });
        assert!(too_many_hotkey.validate().is_err());

        let blocked_hotkey = raw_plan(RawInputStep::Hotkey {
            modifiers: vec![RawInputModifier::Ctrl, RawInputModifier::Alt],
            key: RawInputKey::Delete,
        });
        assert!(blocked_hotkey.validate().is_err());
    }

    #[test]
    fn sealed_browser_action_binds_surface_adapter_capability_and_server_call_id() {
        use crate::browser_control::{
            BROWSER_CONTROL_SCHEMA_VERSION, BrowserAction, BrowserActionRequest,
            BrowserNavigationTarget, BrowserOrigin, BrowserOriginKind,
        };
        let mut sealed = plan();
        sealed.action_request_id = "browser-call-1".into();
        sealed.adapter = ComputerUseAdapterRef {
            kind: ComputerUseAdapterKind::BrowserExtension,
            version: "lcxbox-browser-extension/1".into(),
        };
        sealed.actions = vec![ComputerActionStep {
            target: ObjectRef {
                token: "browser-surface-token".into(),
                snapshot_id: "browser-connection-1".into(),
                object_kind: ObjectKind::BrowserSurface,
            },
            action: ComputerActionKind::Browser(BrowserActionRequest {
                schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
                call_id: "browser-call-1".into(),
                action: BrowserAction::OpenPage {
                    target: BrowserNavigationTarget {
                        url: "https://example.com/compose".into(),
                        origin: BrowserOrigin {
                            kind: BrowserOriginKind::Https,
                            host_ascii: "example.com".into(),
                            port: 443,
                        },
                    },
                },
            }),
            before_summary: "bound browser surface".into(),
            after_intent: "open exact page".into(),
            verification: "return typed page ref".into(),
        }];
        sealed.validate().unwrap();
        assert_eq!(
            sealed.actions[0].action.required_capability(),
            Capability::BrowserNavigateConfirmed
        );

        let ComputerActionKind::Browser(request) = &mut sealed.actions[0].action else {
            unreachable!()
        };
        request.call_id = "model-chosen-call".into();
        assert!(matches!(
            sealed.validate(),
            Err(ComputerUseValidationError::InvalidContextReference(_))
        ));
    }
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl Default for UiInspectQuery {
    fn default() -> Self {
        Self {
            element_id: None,
            query: None,
            regex: true,
            case_sensitive: false,
            roles: vec![],
        }
    }
}
impl UiInspectQuery {
    pub fn has_filters(&self) -> bool {
        self.element_id.is_some() || self.query.is_some() || !self.roles.is_empty()
    }
}

pub fn validate_role_filters(roles: &[String]) -> bool {
    roles.len() <= 8
        && roles
            .iter()
            .all(|role| !role.trim().is_empty() && role.len() <= 64)
}

pub const MAX_UI_RETIREMENT_CANDIDATES: usize = 16;

/// An opaque application instance and, optionally, its specific window.
/// A window's destruction does not imply that the process has exited.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct UiRetirementTarget {
    pub application: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
}

impl UiInspectParams {
    /// Drops empty role filters so they do not disable `overview`.
    pub fn normalize(&mut self) {
        if let Some(q) = &mut self.query {
            q.roles.retain(|role| !role.trim().is_empty());
            if !q.has_filters() && q.regex && !q.case_sensitive {
                self.query = None;
            }
        }
    }

    pub fn validate_selection(&self) -> Result<(), &'static str> {
        if !self.retirement_candidates.is_empty()
            && (self.wait.is_some()
                || self.retirement_candidates.len() > MAX_UI_RETIREMENT_CANDIDATES
                || self.retirement_candidates.iter().any(|target| {
                    std::iter::once(&target.application)
                        .chain(target.window.iter())
                        .any(|token| token.is_empty() || token.len() > 128)
                }))
        {
            return Err("invalid desktop UI lifecycle checks");
        }
        if self.query.as_ref().is_some_and(|q| {
            crate::validate_device_query(q.query.as_deref(), q.regex, q.case_sensitive).is_err()
                || !validate_role_filters(&q.roles)
                || [&q.element_id]
                    .into_iter()
                    .flatten()
                    .any(|v| v.trim().is_empty() || v.len() > 512)
        }) {
            return Err(
                "query accepts one nonblank pattern of at most 2048 bytes; roles accepts at most 8 nonempty strings of at most 64 bytes; element_id must be nonblank and at most 512 bytes",
            );
        }
        let query = self.query.as_ref().is_some_and(UiInspectQuery::has_filters);
        if self.focused_only {
            let valid_root = self.root.as_ref().is_none_or(|root| {
                matches!(
                    root.object_kind,
                    ObjectKind::Application | ObjectKind::Window
                )
            });
            if self.element_only
                || self.allow_unfiltered
                || self.scope != UiInspectScope::Content
                || self.wait.is_some()
                || query
                || !valid_root
            {
                return Err(
                    "focused_only requires scope=content, element_only=false, allow_unfiltered=false, wait=null, no query/roles/element_id, and root=null, application, or window",
                );
            }
        }
        if let Some(wait) = &self.wait {
            let has_roles = self.query.as_ref().is_some_and(|q| !q.roles.is_empty());
            let valid_target = match wait.condition {
                UiWaitCondition::Appeared => {
                    !self.element_only
                        && self.root.as_ref().is_some_and(|root| {
                            matches!(
                                root.object_kind,
                                ObjectKind::Application | ObjectKind::Window
                            )
                        })
                        && self
                            .query
                            .as_ref()
                            .is_some_and(|q| q.element_id.is_none() && q.query.is_some())
                }
                UiWaitCondition::Enabled | UiWaitCondition::ToggleIs => {
                    self.element_only
                        && self.root.is_none()
                        && self
                            .query
                            .as_ref()
                            .is_some_and(|q| q.element_id.is_some() && q.query.is_none())
                }
            };
            if !valid_target
                || has_roles
                || self.focused_only
                || self.allow_unfiltered
                || self.scope != UiInspectScope::Content
                || !(500..=3000).contains(&wait.timeout_ms)
                || wait.desired.is_some() != (wait.condition == UiWaitCondition::ToggleIs)
            {
                return Err(
                    "wait requires content scope, timeout_ms 500–3000 and a precise target without roles or focused_only. appeared needs application/window root_id and exactly one query. enabled and toggle_is need element_id and element_only=true, without query or root_id. Only toggle_is takes a required boolean desired.",
                );
            }
        }
        if self.element_only {
            let target = self.query.as_ref().and_then(|q| q.element_id.as_ref());
            let valid = match self.root.as_ref().map(|root| root.object_kind) {
                Some(ObjectKind::Window | ObjectKind::UiElement) => true,
                Some(ObjectKind::Application) | None => target.is_some(),
                _ => false,
            };
            if !valid || self.query.as_ref().is_some_and(|q| q.query.is_some()) {
                return Err(
                    "element_only needs element_id or a window/control root, without a text query. An application root requires element_id.",
                );
            }
        }
        let exact_element = self.element_only
            && self
                .root
                .as_ref()
                .is_some_and(|r| r.object_kind == ObjectKind::UiElement);
        let narrowed_overview = self.overview
            && self.root.as_ref().is_some_and(|r| {
                matches!(r.object_kind, ObjectKind::Window | ObjectKind::UiElement)
            });
        if !query
            && !exact_element
            && !self.focused_only
            && !narrowed_overview
            && !self.allow_unfiltered
        {
            return Err(
                r#"Search conditions are required. Use a targeted query (anchor the regex with ^ and $ for whole fields), roles, focused_only=true, element_id, or overview=true on a window/control root. To read one known control, provide its complete UI element root and element_only=true. Only if a broader listing is necessary, explicitly set allow_unfiltered=true; normal bounds and overview behavior still apply. No UI was read."#,
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod required_ui_search_tests {
    use super::*;
    #[test]
    fn wait_needs_one_complete_target_and_an_explicit_boolean_for_toggle() {
        let mut input = serde_json::json!({"query":{"element_id":"target"},"element_only":true,"max_nodes":24,"max_bytes":4096,"max_depth":4,"wait":{"condition":"toggle_is","desired":false}});
        let parse = |input: &serde_json::Value| {
            serde_json::from_value::<UiInspectParams>(input.clone()).unwrap()
        };
        let valid = |input: &serde_json::Value| parse(input).validate_selection().is_ok();
        assert!(valid(&input));
        assert_eq!(parse(&input).wait.unwrap().timeout_ms, 2000);
        input["wait"]["condition"] = serde_json::json!("enabled");
        assert!(!valid(&input));
        input["wait"].as_object_mut().unwrap().remove("desired");
        for timeout in [499, 500, 3000, 3001] {
            input["wait"]["timeout_ms"] = serde_json::json!(timeout);
            assert_eq!(valid(&input), (500..=3000).contains(&timeout));
        }
        input["wait"] = serde_json::json!({"condition":"appeared"});
        assert!(!valid(&input));
        input["element_only"] = serde_json::json!(false);
        input["query"] = serde_json::json!({"query":"Apply"});
        assert!(!valid(&input));
        input["root"] =
            serde_json::json!({"object_kind":"window","token":"window","snapshot_id":"identity"});
        assert!(valid(&input));
        input["query"]["query"] = serde_json::json!(" ");
        assert!(!valid(&input));
        input["query"]["query"] = serde_json::json!("Apply");
        input["scope"] = serde_json::json!("menus");
        assert!(!valid(&input));
        input["wait"]["script"] = serde_json::json!("ignored");
        assert!(serde_json::from_value::<UiInspectParams>(input).is_err());
    }

    #[test]
    fn only_a_real_filter_or_single_element_read_avoids_enumeration_opt_in() {
        let mut params = UiInspectParams {
            retirement_candidates: vec![],
            wait: None,
            allow_unfiltered: false,
            overview: true,
            query: None,
            element_only: false,
            scope: UiInspectScope::Menus,
            focused_only: false,
            root: None,
            max_depth: 12,
            max_nodes: 1,
            max_bytes: 1024,
        };
        assert!(params.validate_selection().is_err());
        params.query = Some(UiInspectQuery::default());
        assert!(params.validate_selection().is_err());
        params.query.as_mut().unwrap().query = Some("Add".into());
        assert!(params.validate_selection().is_ok());
        params.query = None;
        params.root = Some(ObjectRef {
            token: "t".into(),
            snapshot_id: "s".into(),
            object_kind: ObjectKind::Application,
        });
        params.element_only = true;
        assert!(params.validate_selection().is_err());
        params.root.as_mut().unwrap().object_kind = ObjectKind::UiElement;
        assert!(params.validate_selection().is_ok());
        params.element_only = false;
        // Narrowed Window/UiElement roots with overview=true allow omitting allow_unfiltered.
        assert!(params.validate_selection().is_ok());
        params.overview = false;
        assert!(params.validate_selection().is_err());
        params.allow_unfiltered = true;
        assert!(params.validate_selection().is_ok());
        params.query = Some(UiInspectQuery {
            query: Some(" ".into()),
            ..Default::default()
        });
        assert!(params.validate_selection().is_err());
    }

    #[test]
    fn focused_only_roles_normalization_and_action_limits_enforce_contracts() {
        let win = || ObjectRef {
            token: "w".into(),
            snapshot_id: "s".into(),
            object_kind: ObjectKind::Window,
        };
        let mut focused = UiInspectParams {
            retirement_candidates: vec![],
            wait: None,
            allow_unfiltered: false,
            overview: true,
            query: None,
            element_only: false,
            scope: UiInspectScope::Content,
            focused_only: true,
            root: Some(win()),
            max_depth: 12,
            max_nodes: 32,
            max_bytes: 8192,
        };
        assert!(focused.validate_selection().is_ok());
        focused.scope = UiInspectScope::Menus;
        assert!(focused.validate_selection().is_err());
        focused.scope = UiInspectScope::Content;
        focused.root = Some(ObjectRef {
            object_kind: ObjectKind::DesktopSession,
            ..win()
        });
        assert!(focused.validate_selection().is_err());
        focused.root = Some(ObjectRef {
            object_kind: ObjectKind::UiElement,
            ..win()
        });
        assert!(focused.validate_selection().is_err());
        focused.root = None;
        focused.query = Some(UiInspectQuery {
            query: None,
            regex: true,
            case_sensitive: false,
            roles: vec!["  ".into()],
            element_id: None,
        });
        focused.normalize();
        assert!(focused.query.is_none());
        assert!(focused.validate_selection().is_ok());

        // roles cannot combine with wait, and max 8 / <=64 bytes.
        let mut with_roles = UiInspectParams {
            retirement_candidates: vec![],
            wait: Some(UiWait {
                condition: UiWaitCondition::Appeared,
                desired: None,
                timeout_ms: 1000,
            }),
            allow_unfiltered: false,
            overview: true,
            query: Some(UiInspectQuery {
                element_id: None,
                query: Some("Save".into()),
                regex: true,
                case_sensitive: false,
                roles: vec!["AXButton".into()],
            }),
            element_only: false,
            scope: UiInspectScope::Content,
            focused_only: false,
            root: Some(win()),
            max_depth: 12,
            max_nodes: 32,
            max_bytes: 8192,
        };
        assert!(with_roles.validate_selection().is_err());
        with_roles.wait = None;
        assert!(with_roles.validate_selection().is_ok());
        with_roles.query.as_mut().unwrap().roles = vec!["AXButton".into(); 9];
        assert!(with_roles.validate_selection().is_err());

        // wincode round-trip for updated inspect params and node projection.
        let cfg = wincode::config::Configuration::default();
        with_roles.query.as_mut().unwrap().roles = vec!["AXButton".into()];
        let bytes = wincode::config::serialize(&with_roles, cfg).unwrap();
        let decoded: UiInspectParams = wincode::config::deserialize(&bytes, cfg).unwrap();
        assert_eq!(decoded, with_roles);
        let node = UiNodeProjection {
            location: UiNodeLocation::default(),
            application_state: None,
            collapsed_children: 3,
            ancestor_path: vec!["Insert".into(), "Table".into()],
            native_id: None,
            object_ref: win(),
            parent_index: None,
            role: "AXMenuItem".into(),
            name: Some("Row".into()),
            value: None,
            is_protected: false,
            enabled: UiEnabledState::Enabled,
            toggle_state: None,
            range: None,
            expansion: None,
            focused: None,
            selected: None,
            text_selection: None,
            editable: None,
            supported_actions: vec![],
        };
        let sparse = serde_json::to_value(&node).unwrap();
        for field in ["focused", "selected", "text_selection", "editable"] {
            assert!(sparse.get(field).is_none());
        }
        for (selection, expected) in [
            (UiTextSelection::Caret, "caret"),
            (UiTextSelection::Range, "range"),
        ] {
            let observed = UiNodeProjection {
                role: "TextField".into(),
                focused: Some(true),
                selected: Some(false),
                text_selection: Some(selection),
                editable: Some(false),
                ..node.clone()
            };
            let json = serde_json::to_value(&observed).unwrap();
            assert_eq!(json["text_selection"], expected);
            assert_eq!(json["editable"], false);
            assert_eq!(
                serde_json::from_value::<UiNodeProjection>(json).unwrap(),
                observed
            );
            let bytes = wincode::config::serialize(&observed, cfg).unwrap();
            let decoded: UiNodeProjection = wincode::config::deserialize(&bytes, cfg).unwrap();
            assert_eq!(decoded, observed);
        }
        use UiEnabledState::*;
        for enabled in [Enabled, Disabled, Unsupported, Unknown] {
            let node = UiNodeProjection {
                enabled,
                ..node.clone()
            };
            let json = serde_json::to_value(&node).unwrap();
            assert_eq!(
                serde_json::from_value::<UiNodeProjection>(json).unwrap(),
                node
            );
            for adapter in [
                ComputerUseAdapterKind::MacosAccessibility,
                ComputerUseAdapterKind::WindowsUia,
                ComputerUseAdapterKind::LinuxAtspi,
            ] {
                for protected in [true, false] {
                    for supported in [true, false] {
                        assert_eq!(
                            enabled
                                .check_action(Some(adapter), protected, supported)
                                .is_ok(),
                            !protected
                                && supported
                                && (enabled == Enabled
                                    || (enabled == Unsupported
                                        && adapter != ComputerUseAdapterKind::LinuxAtspi))
                        );
                    }
                }
            }
            let n_bytes = wincode::config::serialize(&node, cfg).unwrap();
            let n_decoded: UiNodeProjection = wincode::config::deserialize(&n_bytes, cfg).unwrap();
            assert_eq!(n_decoded, node);
        }
        let mut invalid = serde_json::to_value(&node).unwrap();
        invalid.as_object_mut().unwrap().remove("enabled");
        assert!(serde_json::from_value::<UiNodeProjection>(invalid.clone()).is_err());
        for bad in [
            serde_json::json!(false),
            serde_json::json!(true),
            serde_json::json!(null),
            serde_json::json!("other"),
        ] {
            invalid["enabled"] = bad;
            assert!(serde_json::from_value::<UiNodeProjection>(invalid.clone()).is_err());
        }

        // validate_actions strictly enforces 20 for UI and 64 for BackgroundInput.
        let app = ObjectRef {
            token: "app".into(),
            snapshot_id: "snap".into(),
            object_kind: ObjectKind::Application,
        };
        let el = ObjectRef {
            token: "el".into(),
            snapshot_id: "snap".into(),
            object_kind: ObjectKind::UiElement,
        };
        let ui_step = ComputerActionStep {
            target: el,
            action: ComputerActionKind::UiInApplication {
                application: app.clone(),
                action: UiSemanticAction::Invoke,
            },
            before_summary: "b".into(),
            after_intent: "a".into(),
            verification: "v".into(),
        };
        assert!(
            validate_actions(
                &ComputerUseAdapterRef {
                    kind: ComputerUseAdapterKind::MacosAccessibility,
                    version: "v1".into(),
                },
                &vec![ui_step.clone(); MAX_UI_ACTION_STEPS],
            )
            .is_ok()
        );
        assert!(matches!(
            validate_actions(
                &ComputerUseAdapterRef {
                    kind: ComputerUseAdapterKind::MacosAccessibility,
                    version: "v1".into(),
                },
                &vec![ui_step; MAX_UI_ACTION_STEPS + 1],
            ),
            Err(ComputerUseValidationError::TooManyActions {
                actual: 21,
                max: 20
            })
        ));
        let bg_step = ComputerActionStep {
            target: win(),
            action: ComputerActionKind::BackgroundInput {
                application: app,
                input: crate::background_input::BackgroundInputAction::KeyPress {
                    key: "Tab".into(),
                    modifiers: vec![],
                },
                geometry: None,
            },
            before_summary: "b".into(),
            after_intent: "a".into(),
            verification: "v".into(),
        };
        assert!(
            validate_actions(
                &ComputerUseAdapterRef {
                    kind: ComputerUseAdapterKind::MacosBackgroundInput,
                    version: "v1".into(),
                },
                &vec![bg_step.clone(); MAX_BACKGROUND_INPUT_STEPS],
            )
            .is_ok()
        );
        assert!(matches!(
            validate_actions(
                &ComputerUseAdapterRef {
                    kind: ComputerUseAdapterKind::MacosBackgroundInput,
                    version: "v1".into(),
                },
                &vec![bg_step; MAX_BACKGROUND_INPUT_STEPS + 1],
            ),
            Err(ComputerUseValidationError::TooManyActions {
                actual: 65,
                max: 64
            })
        ));
    }
}

#[cfg(test)]
mod application_state_tests {
    use super::*;
    #[test]
    fn hidden_takes_priority_over_activation_and_wire_values_are_explicit() {
        for (hidden, active, expected) in [
            (true, true, "hidden"),
            (true, false, "hidden"),
            (false, true, "foreground"),
            (false, false, "background"),
        ] {
            let state = ApplicationState::from_native_flags(hidden, active);
            assert_eq!(serde_json::to_value(state).unwrap(), expected);
            assert_eq!(
                serde_json::from_value::<ApplicationState>(serde_json::json!(expected)).unwrap(),
                state
            );
        }
    }
}

#[cfg(test)]
mod relative_path_and_search_tests {
    use super::*;

    #[test]
    fn validate_relative_path_accepts_clean_posix_paths_and_blocks_escapes() {
        assert_eq!(
            validate_relative_path("src/worker/agent.rs").unwrap(),
            vec!["src", "worker", "agent.rs"]
        );
        assert_eq!(
            validate_relative_path("README.md").unwrap(),
            vec!["README.md"]
        );
        for bad in [
            "",
            "/",
            "/etc/passwd",
            "src/",
            "src//lib.rs",
            "src\\lib.rs",
            "C:secret.txt",
            "notes.txt:stream",
            ".",
            "..",
            "src/../secret",
            "src/./lib.rs",
            "src/file.",
            "src/file ",
            "src\0/lib.rs",
            "src\n/lib.rs",
        ] {
            assert!(validate_relative_path(bad).is_err(), "{bad:?}");
        }
        let deep = vec!["a"; MAX_RELATIVE_PATH_SEGMENTS + 1].join("/");
        assert!(validate_relative_path(&deep).is_err());
        let long = "a".repeat(MAX_RELATIVE_PATH_BYTES + 1);
        assert!(validate_relative_path(&long).is_err());
    }

    #[test]
    fn search_and_relative_read_params_round_trip_serde_and_wincode() {
        let dir = ObjectRef {
            token: "dir-tok".into(),
            snapshot_id: "snap-1".into(),
            object_kind: ObjectKind::Directory,
        };
        let search = FileContentSearchParams {
            directory: dir.clone(),
            relative_path: Some("src".into()),
            query: "fn main".into(),
            regex: false,
            case_sensitive: true,
            file_extensions: vec![".rs".into()],
            max_depth: 8,
            context_lines: 2,
            max_matches: 50,
            max_bytes: 32 * 1024,
            include_ignored_dirs: false,
        };
        let cfg = wincode::config::Configuration::default();
        let bytes = wincode::config::serialize(&search, cfg).unwrap();
        let decoded: FileContentSearchParams = wincode::config::deserialize(&bytes, cfg).unwrap();
        assert_eq!(decoded, search);

        let read_dir = FileContentReadParams::for_directory_relative(
            dir,
            "src/lib.rs".into(),
            4096,
            TextReadSelection::Whole,
        );
        assert!(read_dir.target_valid());
        let r_bytes = wincode::config::serialize(&read_dir, cfg).unwrap();
        let r_decoded: FileContentReadParams = wincode::config::deserialize(&r_bytes, cfg).unwrap();
        assert_eq!(r_decoded, read_dir);

        let mut bad = read_dir;
        bad.file = Some(ObjectRef {
            token: "file-tok".into(),
            snapshot_id: "snap-2".into(),
            object_kind: ObjectKind::File,
        });
        assert!(!bad.target_valid());
    }

    #[test]
    fn materialize_skill_bundle_and_staged_payload_validation_enforces_bounds() {
        let dir = ObjectRef {
            token: "dir-tok".into(),
            snapshot_id: "snap-1".into(),
            object_kind: ObjectKind::Directory,
        };
        let draft = ComputerActionDraft {
            schema_version: COMPUTER_USE_SCHEMA_VERSION,
            adapter: ComputerUseAdapterRef {
                kind: ComputerUseAdapterKind::FileSystem,
                version: "file-ops/v1".into(),
            },
            risk: RiskLevel::Medium,
            reversible: true,
            data_egress: false,
            actions: vec![ComputerActionStep {
                target: dir.clone(),
                action: ComputerActionKind::File(FilePatchAction::MaterializeSkillBundle {
                    skill_id: "sk1".into(),
                    skill_name: "canvas-design".into(),
                    version: 3,
                    include_assets: true,
                    paths: vec!["assets/font.ttf".into()],
                    bundle_sha256: "a".repeat(64),
                    file_count: 2,
                    asset_count: 1,
                    total_bytes: 1024,
                }),
                before_summary: "empty target directory".into(),
                after_intent: "materialize skill bundle".into(),
                verification: "confirm subdirectory created".into(),
            }],
        };
        draft.validate().unwrap();
        assert_eq!(
            draft.actions[0].action.required_capability(),
            Capability::SkillMaterializeBundleConfirmed
        );

        let mut bad_draft = draft.clone();
        bad_draft.actions[0].action =
            ComputerActionKind::File(FilePatchAction::MaterializeSkillBundle {
                skill_id: "sk1".into(),
                skill_name: "canvas-design".into(),
                version: 3,
                include_assets: true,
                paths: vec!["../escape".into()],
                bundle_sha256: "a".repeat(64),
                file_count: 2,
                asset_count: 1,
                total_bytes: 1024,
            });
        assert!(bad_draft.validate().is_err());

        let out = MaterializedSkillBundleOutput {
            directory: dir,
            subdirectory_name: ".skill-bundles/canvas-design-v3-abc12345".into(),
            skill_name: "canvas-design".into(),
            skill_version: 3,
            bundle_sha256: "a".repeat(64),
            file_count: 2,
            asset_count: 1,
            total_bytes: 1024,
            sample_paths: vec!["SKILL.md".into(), "assets/font.ttf".into()],
        };
        out.validate().unwrap();

        let stage = StageComputerActionPayload {
            work_id: "w1".into(),
            action_request_id: "req1".into(),
            execution_generation: "gen1".into(),
            payload_sha256: "b".repeat(64),
            total_bytes: 1024,
            chunk_index: 0,
            total_chunks: 1,
            chunk_b64: "QQ==".into(),
        };
        stage.validate().unwrap();
        let json = serde_json::to_string(&StageComputerActionPayload {
            chunk_b64: "A".repeat(crate::remote_tool::REMOTE_TOOL_CHUNK_PAYLOAD_LIMIT),
            ..stage.clone()
        })
        .unwrap();
        assert!(json.len() < crate::remote_tool::SIGNALING_FRAME_LIMIT);

        let bad_stage = StageComputerActionPayload {
            chunk_index: 1,
            total_chunks: 1,
            ..stage
        };
        assert!(bad_stage.validate().is_err());
    }

    #[test]
    fn skill_bundle_codec_round_trips_and_rejects_malformed_streams() {
        let encoded = encode_skill_bundle(&[
            SkillBundleEntryRef {
                path: "assets/font.ttf",
                is_binary: true,
                bytes: b"\x00\x01\x00\x00font",
            },
            SkillBundleEntryRef {
                path: "SKILL.md",
                is_binary: false,
                bytes: b"# Design\nUse Inter.",
            },
        ])
        .unwrap();
        let decoded = decode_skill_bundle(&encoded).unwrap();
        assert_eq!(decoded.len(), 2);
        // Sorted deterministically by ascending relative path.
        assert_eq!(decoded[0].path, "SKILL.md");
        assert!(!decoded[0].is_binary);
        assert_eq!(decoded[0].bytes, b"# Design\nUse Inter.");
        assert_eq!(decoded[1].path, "assets/font.ttf");
        assert!(decoded[1].is_binary);
        assert_eq!(decoded[1].bytes, b"\x00\x01\x00\x00font");
        assert_eq!(skill_bundle_sha256(&encoded).len(), 64);

        // Reject duplicates and path traversal.
        assert!(
            encode_skill_bundle(&[
                SkillBundleEntryRef {
                    path: "SKILL.md",
                    is_binary: false,
                    bytes: b"a",
                },
                SkillBundleEntryRef {
                    path: "SKILL.md",
                    is_binary: false,
                    bytes: b"b",
                },
            ])
            .is_err()
        );
        assert!(
            encode_skill_bundle(&[SkillBundleEntryRef {
                path: "../evil",
                is_binary: false,
                bytes: b"x",
            }])
            .is_err()
        );

        // Reject oversized stream (> MAX_STAGED_ACTION_PAYLOAD_BYTES).
        let huge = vec![0u8; MAX_STAGED_ACTION_PAYLOAD_BYTES];
        assert!(
            encode_skill_bundle(&[SkillBundleEntryRef {
                path: "big.bin",
                is_binary: true,
                bytes: &huge,
            }])
            .is_err()
        );

        // Reject trailing bytes, bad magic, bad flags, and out-of-order entries.
        let mut with_tail = encoded.clone();
        with_tail.push(0);
        assert!(decode_skill_bundle(&with_tail).is_err());

        let mut bad_magic = encoded.clone();
        bad_magic[0] = b'X';
        assert!(decode_skill_bundle(&bad_magic).is_err());

        let mut bad_flag = encoded.clone();
        bad_flag[SKILL_BUNDLE_MAGIC.len() + 4] = 2;
        assert!(decode_skill_bundle(&bad_flag).is_err());

        // Manually swap paths to violate ascending order.
        let mut unordered = Vec::new();
        unordered.extend_from_slice(SKILL_BUNDLE_MAGIC);
        unordered.extend_from_slice(&2_u32.to_le_bytes());
        for path in ["b.txt", "a.txt"] {
            unordered.push(0);
            unordered.extend_from_slice(&(path.len() as u16).to_le_bytes());
            unordered.extend_from_slice(path.as_bytes());
            unordered.extend_from_slice(&1_u32.to_le_bytes());
            unordered.push(b'x');
        }
        assert!(decode_skill_bundle(&unordered).is_err());
    }

    #[test]
    fn agent_session_directory_resolve_serde_round_trips() {
        let params = FileDirectoryResolveParams::AgentSession {
            session_key: "chat-0123456789abcdef".into(),
            expected_files: vec!["large.bin".into()],
        };
        let encoded = serde_json::to_string(&params).unwrap();
        let decoded: FileDirectoryResolveParams = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, params);

        let base = serde_json::json!({
            "canonical_path": "/tmp/sessions/chat-1",
            "directory": {
                "token": "tok",
                "snapshot_id": "snap",
                "object_kind": "directory"
            }
        });
        let without_files: FileDirectoryResolveOutput = serde_json::from_value(base).unwrap();
        assert!(without_files.verified_files.is_empty());
        let reencoded = serde_json::to_value(&without_files).unwrap();
        assert!(reencoded.get("verified_files").is_none());

        let with_files = FileDirectoryResolveOutput {
            verified_files: vec![VerifiedSessionFile {
                file_name: "large.bin".into(),
                size_bytes: 123_456_789,
            }],
            ..without_files
        };
        let round_tripped: FileDirectoryResolveOutput =
            serde_json::from_value(serde_json::to_value(&with_files).unwrap()).unwrap();
        assert_eq!(round_tripped, with_files);
    }

    #[test]
    fn object_ref_has_three_keys_rejects_legacy_expiry_and_round_trips_wincode() {
        let reference = ObjectRef {
            token: "tok-1".into(),
            snapshot_id: "snap-1".into(),
            object_kind: ObjectKind::Window,
        };
        let encoded = serde_json::to_value(&reference).unwrap();
        assert_eq!(
            encoded,
            serde_json::json!({
                "token": "tok-1",
                "snapshot_id": "snap-1",
                "object_kind": "window"
            })
        );
        let decoded: ObjectRef = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, reference);

        let legacy = serde_json::json!({
            "token": "tok-1",
            "snapshot_id": "snap-1",
            "object_kind": "window",
            "expires_at": "2030-01-01T00:00:00Z"
        });
        assert!(serde_json::from_value::<ObjectRef>(legacy).is_err());

        let bytes = wincode::serialize(&reference).unwrap();
        let wincode_decoded: ObjectRef = wincode::deserialize(&bytes).unwrap();
        assert_eq!(wincode_decoded, reference);
    }

    #[test]
    fn ui_outputs_omit_defaults_while_keeping_is_protected_explicit() {
        let node = UiNodeProjection {
            location: UiNodeLocation::default(),
            application_state: None,
            collapsed_children: 0,
            ancestor_path: vec![],
            native_id: None,
            object_ref: ObjectRef {
                token: "btn-1".into(),
                snapshot_id: "snapshot-1".into(),
                object_kind: ObjectKind::UiElement,
            },
            parent_index: None,
            role: "button".into(),
            name: None,
            value: None,
            is_protected: false,
            enabled: UiEnabledState::Enabled,
            toggle_state: None,
            range: None,
            expansion: None,
            focused: None,
            selected: None,
            text_selection: None,
            editable: None,
            supported_actions: vec![],
        };
        let node_json = serde_json::to_value(&node).unwrap();
        let node_map = node_json.as_object().unwrap();
        for omitted in [
            "location",
            "parent_index",
            "name",
            "value",
            "supported_actions",
            "element_id",
        ] {
            assert!(!node_map.contains_key(omitted), "unexpected key: {omitted}");
        }
        assert_eq!(
            node_map.get("is_protected"),
            Some(&serde_json::json!(false))
        );
        let decoded_node: UiNodeProjection = serde_json::from_value(node_json).unwrap();
        assert_eq!(decoded_node, node);

        let inspect = UiInspectOutput {
            retirements: vec![],
            application_token: None,
            wait: None,
            adapter: ComputerUseAdapterRef {
                kind: ComputerUseAdapterKind::MacosAccessibility,
                version: "v1".into(),
            },
            nodes: vec![node],
            application_state: None,
            focus_node: None,
            context_ancestors: vec![],
            context_edges: vec![],
            owner_selectable_windows: vec![],
            truncated: false,
        };
        let inspect_json = serde_json::to_value(&inspect).unwrap();
        assert!(inspect_json.get("snapshot_id").is_none());
        assert!(inspect_json.get("owner_selectable_windows").is_none());

        let session = DesktopSessionInspectOutput {
            session: ObjectRef {
                token: "s-1".into(),
                snapshot_id: "snap-1".into(),
                object_kind: ObjectKind::DesktopSession,
            },
            os: "macos".into(),
            active_application: None,
            active_application_name: None,
            displays: vec![],
            display_list_error: None,
        };
        let session_json = serde_json::to_value(&session).unwrap();
        for omitted in [
            "interactive_session_incarnation",
            "active_application",
            "active_application_name",
            "displays",
            "display_list_error",
        ] {
            assert!(
                session_json.get(omitted).is_none(),
                "unexpected key: {omitted}"
            );
        }
    }

    #[test]
    fn screen_capture_and_selection_validations_omit_expiry_and_optional_defaults() {
        let capture = crate::ScreenCaptureOutput {
            frame_observation: Some(crate::ScreenFrameObservation {
                observation_id: "obs-1".into(),
                output_reference: None,
                stream_generation: 1,
                received_at_unix_ms: 100,
                receipt_age_ms: 1,
                source_timestamp_ns: None,
                freshness: crate::ScreenFrameFreshness::Fresh,
            }),
            display: "d-1".into(),
            format: crate::ImageFormat::Png,
            width: 100,
            height: 100,
            dpi_x: 72,
            dpi_y: 72,
            window: None,
            window_geometry: None,
            image: vec![1, 2, 3],
            truncated: false,
        };
        let capture_json = serde_json::to_value(&capture).unwrap();
        assert!(capture_json.get("window").is_none());
        assert!(
            capture_json["frame_observation"]
                .get("source_timestamp_ns")
                .is_none()
        );

        let window_update = crate::ai_agent::AiAgentObjectContextUpdate {
            conversation_id: "c-1".into(),
            client_request_id: "r-1".into(),
            conversation_target: crate::ai_agent::AiAgentConversationTarget::FixedDevice,
            operation: crate::ai_agent::AiAgentObjectContextOperation::AttachWindow {
                object_ref: ObjectRef {
                    token: "w-1".into(),
                    snapshot_id: "snap-1".into(),
                    object_kind: ObjectKind::Window,
                },
                display_summary: "Finder".into(),
            },
        };
        assert!(window_update.validate().is_ok());
    }
}
