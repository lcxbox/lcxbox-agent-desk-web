//! Session-owned model aliases. Native identities and authorization stay intact.

mod desktop;
use std::collections::{BTreeMap, BTreeSet};

use desk_agent_protocol::{
    AgentError, AgentErrorKind,
    computer_use::{ObjectKind, ObjectRef},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::chat::{ChatMessage, ChatRole, ToolCall};

#[derive(Clone, Default, Serialize)]
pub struct UiReferenceState {
    desktop: Box<desktop::Desktop>,
    counters: BTreeMap<String, u64>,
    entries: BTreeMap<String, ReferenceEntry>,
    pub(crate) files: Box<crate::file_handles::FileHandles>,
    #[serde(skip)]
    native_index: BTreeMap<(String, String), BTreeSet<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) enum ReferenceSource {
    Message(String),
    Attachment {
        id: String,
        message: String,
    },
    /// Durable record marker: keeps a record alias expandable after the
    /// message that first showed it leaves the conversation.
    Record,
    /// Stable per-session device marker: keeps a device alias (`devN`) stable
    /// across directory observations, context pruning, and device removals.
    Device(String),
}

impl PartialEq for UiReferenceState {
    fn eq(&self, other: &Self) -> bool {
        self.counters == other.counters
            && self.entries == other.entries
            && self.files == other.files
            && self.desktop == other.desktop
    }
}

impl Eq for UiReferenceState {}

impl<'de> Deserialize<'de> for UiReferenceState {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Stored {
            #[serde(default)]
            desktop: Box<desktop::Desktop>,
            #[serde(default)]
            files: Box<crate::file_handles::FileHandles>,
            counters: BTreeMap<String, u64>,
            entries: BTreeMap<String, ReferenceEntry>,
        }
        let stored = Stored::deserialize(deserializer)?;
        let mut state = Self {
            desktop: stored.desktop,
            counters: stored.counters,
            files: stored.files,
            entries: stored.entries,
            native_index: BTreeMap::new(),
        };
        state.rebuild_indexes();
        state.files.rebuild_index();
        Ok(state)
    }
}

impl std::fmt::Debug for UiReferenceState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UiReferenceState")
            .field("entries", &self.entries.len())
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ReferenceEntry {
    prefix: String,
    native_id: String,
    reference: Value,
    sources: BTreeSet<ReferenceSource>,
}

fn invalid(message: &str) -> AgentError {
    AgentError {
        kind: AgentErrorKind::InvalidInput,
        message: message.into(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

/// The single alias prefix for each UI and document object kind.
pub(crate) fn object_kind_prefix(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::DesktopSession => "s",
        ObjectKind::Application => "a",
        ObjectKind::Window => "w",
        ObjectKind::UiElement => "e",
        ObjectKind::DesktopOutput => "o",
        ObjectKind::Document => "doc",
        ObjectKind::Worksheet => "ws",
        ObjectKind::Range => "r",
        ObjectKind::Presentation => "pr",
        ObjectKind::Slide => "sl",
        ObjectKind::Shape => "sh",
        ObjectKind::File => "f",
        ObjectKind::Directory => "d",
        ObjectKind::TerminalOutput => "term",
        ObjectKind::BrowserSurface => "bs",
        ObjectKind::ApplicationLaunchTarget => "al",
    }
}

fn native_reference(value: &Value) -> Option<(&'static str, String)> {
    if value.get("token").is_some()
        && value.get("object_kind").is_some()
        && value.get("snapshot_id").is_some()
        && value.get("expires_at").is_some()
        && let Ok(reference) = serde_json::from_value::<ObjectRef>(value.clone())
    {
        return Some((object_kind_prefix(reference.object_kind), reference.token));
    }
    if value.get("adapter").is_some()
        && value.get("page_incarnation").is_some()
        && let Ok(page) = serde_json::from_value::<
            desk_agent_protocol::browser_control::BrowserPageRef,
        >(value.clone())
    {
        return Some(("p", page.page_id));
    }
    if value.get("element_revision").is_some()
        && let Ok(element) = serde_json::from_value::<
            desk_agent_protocol::browser_control::BrowserElementRef,
        >(value.clone())
    {
        return Some(("b", element.element_id));
    }
    None
}

pub(crate) fn is_business_content(field: &str) -> bool {
    matches!(
        field,
        "rows"
            | "cells"
            | "values"
            | "data"
            | "body"
            | "body_plain_text"
            | "content"
            | "content_utf8"
            | "arguments"
            | "note"
            | "answer"
            | "report"
    )
}

fn visit_references(value: &Value, visitor: &mut impl FnMut(&Value)) {
    crate::document_model_ids::visit_live_references(value, visitor);
    if native_reference(value).is_some() {
        visitor(value);
        return;
    }
    match value {
        Value::Object(object) => object
            .iter()
            .filter(|(field, _)| !is_business_content(field))
            .for_each(|(_, v)| visit_references(v, visitor)),
        Value::Array(array) => array.iter().for_each(|v| visit_references(v, visitor)),
        _ => {}
    }
}

/// Result fields the model copies into later calls. Each holds the message id
/// of a verified result and is presented to the model as a `res` alias.
const RESULT_OUTPUT_FIELDS: [&str; 2] = ["search_result_id", "handoff_result_id"];

fn visit_result_selectors(value: &mut Value, visitor: &mut impl FnMut(&mut Value)) {
    for field in ["web_search_result_id", "handoff_result_id"] {
        if let Some(id) = value.get_mut(field) {
            visitor(id);
        }
    }
}

/// Server-issued selectors the model copies by field name, with the alias
/// prefixes each field accepts. A field holds one id or an array of ids.
const SELECTOR_FIELDS: [(&str, &[&str]); 5] = [
    ("subagent_id", &["ag"]),
    ("task_id", &["task", "j"]),
    ("task_ids", &["task"]),
    ("background_task_id", &["j"]),
    ("preview_id", &["v"]),
];

/// The id strings of a selector field value: one string or an array of them.
fn selector_ids(value: &Value) -> Vec<&str> {
    match value {
        Value::String(id) => vec![id.as_str()],
        Value::Array(ids) => ids.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

fn selector_ids_mut(value: &mut Value) -> Vec<&mut Value> {
    match value {
        Value::String(_) => vec![value],
        Value::Array(ids) => ids.iter_mut().filter(|id| id.is_string()).collect(),
        _ => Vec::new(),
    }
}

fn selector_prefix(native: &str) -> Option<&'static str> {
    use crate::native_ids::{Kind, is};
    [
        (Kind::SubAgent, "ag"),
        (Kind::Task, "task"),
        (Kind::BackgroundAction, "j"),
        (Kind::ExecRequest, "j"),
        (Kind::InteractiveExecRequest, "j"),
        (Kind::Preview, "v"),
    ]
    .into_iter()
    .find(|(kind, _)| is(*kind, native))
    .map(|(_, prefix)| prefix)
}

/// Schedule list and proposal receipts are server-labelled tool results.
fn is_schedule_result(message: &ChatMessage) -> bool {
    message.role == ChatRole::Tool
        && message.data_envelope.as_ref().is_some_and(|label| {
            label.provenance.source_provider_id == crate::dynamic_run::RUN_CONTROL_PROVIDER_ID
                && matches!(
                    crate::model_message_labels::ServerResultSource::parse(
                        &label.provenance.source_tool_name
                    ),
                    Some(
                        crate::model_message_labels::ServerResultSource::ScheduleQuery
                            | crate::model_message_labels::ServerResultSource::ScheduleProposal
                    )
                )
        })
}

/// Durable record fields shown to the model and their alias prefixes.
const RECORD_FIELDS: &[(&str, &str)] = &[("schedule_id", "sc"), ("memory_id", "mem")];
/// Attachment ids are registered only from server-built delivery slots and
/// stored screenshots, never by scanning result fields.
const ATTACHMENT_PREFIX: &str = "att";
/// Message ids are registered from checkpoint facts, history pages and goal
/// markers, all built by the server.
const MESSAGE_PREFIX: &str = "msg";
/// Every durable record alias prefix, used for recycling and alias shapes.
const RECORD_PREFIXES: &[&str] = &["sc", "mem", ATTACHMENT_PREFIX, MESSAGE_PREFIX];

/// Conversation history pages are server-labelled run control results.
pub(crate) fn is_history_result(message: &ChatMessage) -> bool {
    message.role == ChatRole::Tool
        && message.data_envelope.as_ref().is_some_and(|label| {
            label.provenance.source_provider_id == crate::dynamic_run::RUN_CONTROL_PROVIDER_ID
                && label.provenance.source_tool_name
                    == crate::conversation_history::LOAD_CONVERSATION_HISTORY_TOOL_NAME
        })
}

/// Visits the message ids of a history page.
fn visit_history_ids(value: &mut Value, visitor: &mut impl FnMut(&mut Value)) {
    if let Some(messages) = value.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages {
            if let Some(id) = message.get_mut("message_id") {
                visitor(id);
            }
        }
    }
    if let Some(id) = value.get_mut("next_before_message_id") {
        visitor(id);
    }
}
/// Per-prefix limit for record aliases whose showing messages are gone.
const MAX_RECORD_ALIASES: usize = 256;

fn record_alias_shape(id: &str) -> bool {
    RECORD_PREFIXES.iter().any(|prefix| {
        id.strip_prefix(prefix)
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// Visits record ids at their known result locations: top-level fields, the
/// `memory` object and entries of `tasks` or `memories` lists. The visitor may
/// return an alias to replace the id.
fn visit_record_ids(value: &mut Value, visitor: &mut impl FnMut(&str, &str) -> Option<String>) {
    fn fields(value: &mut Value, visitor: &mut impl FnMut(&str, &str) -> Option<String>) {
        let Some(object) = value.as_object_mut() else {
            return;
        };
        for (field, _) in RECORD_FIELDS {
            if let Some(id) = object.get_mut(*field)
                && let Some(native) = id.as_str()
                && let Some(alias) = visitor(field, native)
            {
                *id = Value::String(alias);
            }
        }
    }
    fields(value, visitor);
    if let Some(memory) = value.get_mut("memory") {
        fields(memory, visitor);
    }
    for list in ["tasks", "memories"] {
        if let Some(items) = value.get_mut(list).and_then(Value::as_array_mut) {
            for item in items {
                fields(item, visitor);
            }
        }
    }
    for list in ["missing_ids", "omitted_ids"] {
        if let Some(items) = value.get_mut(list).and_then(Value::as_array_mut) {
            for id in items {
                if let Some(native) = id.as_str()
                    && crate::native_ids::is(crate::native_ids::Kind::Memory, native)
                    && let Some(alias) = visitor("memory_id", native)
                {
                    *id = Value::String(alias);
                }
            }
        }
    }
}

fn selector_alias_shape(id: &str) -> bool {
    ["ag", "task", "j", "v"].into_iter().any(|prefix| {
        id.strip_prefix(prefix)
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    })
}

fn visit_selector_values(value: &Value, visitor: &mut impl FnMut(&str)) {
    match value {
        Value::Object(object) => {
            for (field, child) in object {
                let ids = if SELECTOR_FIELDS.iter().any(|(name, _)| name == field) {
                    selector_ids(child)
                } else {
                    Vec::new()
                };
                if !ids.is_empty() {
                    ids.into_iter().for_each(&mut *visitor);
                } else if !is_business_content(field) {
                    visit_selector_values(child, visitor);
                }
            }
        }
        Value::Array(values) => values
            .iter()
            .for_each(|v| visit_selector_values(v, visitor)),
        _ => {}
    }
}

fn result_alias_shape(id: &str) -> bool {
    id.strip_prefix("res")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

const CURSOR_PREFIX: &str = "cur";
pub(crate) const DEVICE_PREFIX: &str = "dev";

pub(crate) fn is_device_alias_shape(id: &str) -> bool {
    id.strip_prefix(DEVICE_PREFIX)
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

impl UiReferenceState {
    pub(crate) fn next_alias(&mut self, prefix: &str) -> Result<String, AgentError> {
        let counter = self.counters.entry(prefix.into()).or_default();
        *counter = counter
            .checked_add(1)
            .ok_or_else(|| invalid("Conversation reference sequence exhausted"))?;
        Ok(format!("{prefix}{counter}"))
    }

    fn rebuild_indexes(&mut self) {
        self.native_index.clear();
        for (id, entry) in &self.entries {
            self.native_index
                .entry((entry.prefix.clone(), entry.native_id.clone()))
                .or_default()
                .insert(id.clone());
        }
    }

    /// One native id may have several incarnations; only an entry with the
    /// same complete reference is the same alias.
    fn exact_alias(&self, prefix: &str, native: &str, value: &Value) -> Option<&String> {
        self.native_index
            .get(&(prefix.to_owned(), native.to_owned()))?
            .iter()
            .find(|id| {
                self.entries
                    .get(*id)
                    .is_some_and(|entry| entry.reference == *value)
            })
    }

    pub(crate) fn register(&mut self, value: &Value, source: &str) -> Result<(), AgentError> {
        let Some((prefix, native_id)) = native_reference(value) else {
            return Ok(());
        };
        self.register_reference(prefix, native_id, value, source)
    }

    fn register_reference(
        &mut self,
        prefix: &str,
        native_id: String,
        value: &Value,
        source: &str,
    ) -> Result<(), AgentError> {
        self.register_entry(
            prefix,
            native_id,
            value,
            ReferenceSource::Message(source.into()),
        )
    }

    fn register_entry(
        &mut self,
        prefix: &str,
        native_id: String,
        value: &Value,
        source: ReferenceSource,
    ) -> Result<(), AgentError> {
        if let Some(id) = self.exact_alias(prefix, &native_id, value).cloned() {
            self.entries
                .get_mut(&id)
                .expect("derived reference index")
                .sources
                .insert(source);
            return Ok(());
        }
        let id = self.next_alias(prefix)?;
        self.native_index
            .entry((prefix.into(), native_id.clone()))
            .or_default()
            .insert(id.clone());
        self.entries.insert(
            id,
            ReferenceEntry {
                prefix: prefix.into(),
                native_id,
                reference: value.clone(),
                sources: BTreeSet::from([source]),
            },
        );
        Ok(())
    }

    pub(crate) fn change_alias(
        &mut self,
        device: &str,
        record: &str,
    ) -> Result<String, AgentError> {
        let reference = serde_json::json!([device, record]);
        self.register_entry("c", record.into(), &reference, ReferenceSource::Record)?;
        Ok(self
            .exact_alias("c", record, &reference)
            .expect("registered change")
            .clone())
    }

    /// Registers a stable per-session alias (`devN`) for a device's public
    /// reference. Existing aliases are reused without changing their number.
    pub fn ensure_device_alias(&mut self, public_reference: &str) -> Result<String, AgentError> {
        self.ensure_device_alias_with_binding(public_reference, None)
            .map(|(alias, _)| alias)
    }

    fn ensure_device_alias_with_binding(
        &mut self,
        public_reference: &str,
        binding_id: Option<&str>,
    ) -> Result<(String, bool), AgentError> {
        if let Some(id) = self
            .alias(DEVICE_PREFIX, public_reference, None)
            .map(str::to_owned)
        {
            let mut changed = false;
            if let Some(binding_id) = binding_id
                && let Some(entry) = self.entries.get_mut(&id)
                && entry.reference.get("binding_id").and_then(Value::as_str) != Some(binding_id)
            {
                entry.reference["binding_id"] = Value::String(binding_id.into());
                changed = true;
            }
            return Ok((id, changed));
        }
        let mut reference = serde_json::json!({ "target_ref": public_reference });
        if let Some(binding_id) = binding_id {
            reference["binding_id"] = Value::String(binding_id.into());
        }
        self.register_entry(
            DEVICE_PREFIX,
            public_reference.into(),
            &reference,
            ReferenceSource::Device(public_reference.into()),
        )?;
        let id = self
            .alias(DEVICE_PREFIX, public_reference, None)
            .expect("registered device alias")
            .to_owned();
        Ok((id, true))
    }

    /// Ensures every current request device has a stable `devN` alias. Does not
    /// remove aliases of previously observed devices.
    pub(crate) fn observe_request_devices(
        &mut self,
        devices: &[crate::request_devices::RequestDevice],
        source_instance_id: Option<&str>,
    ) -> Result<bool, AgentError> {
        let mut changed = false;
        for device in devices {
            let binding = source_instance_id.map(|instance| {
                crate::native_ids::stable(
                    crate::native_ids::Kind::AgentDeviceBinding,
                    &(instance, device.target_ref.as_str()),
                )
            });
            let (_, added) =
                self.ensure_device_alias_with_binding(&device.target_ref, binding.as_deref())?;
            changed |= added;
            changed |= self.desktop_identity(device);
        }
        Ok(changed)
    }

    /// Returns the session alias (`devN`) for a device's public reference, if registered.
    pub fn device_alias(&self, public_reference: &str) -> Option<&str> {
        self.alias(DEVICE_PREFIX, public_reference, None)
    }

    /// Returns the session alias (`devN`) matching either a device's public
    /// reference or its OSS `AgentDeviceBinding` id.
    pub(crate) fn device_alias_for_source(&self, device_ref: &str) -> Option<&str> {
        if let Some(alias) = self.device_alias(device_ref) {
            return Some(alias);
        }
        self.entries.iter().find_map(|(id, entry)| {
            (entry.prefix == DEVICE_PREFIX
                && entry.reference.get("binding_id").and_then(Value::as_str) == Some(device_ref))
            .then_some(id.as_str())
        })
    }

    /// Resolves a `devN` alias to its public reference, if registered.
    pub fn resolve_device_alias(&self, alias: &str) -> Option<&str> {
        self.entries
            .get(alias)
            .filter(|entry| entry.prefix == DEVICE_PREFIX)
            .map(|entry| entry.native_id.as_str())
    }

    /// Snapshot of `devN -> public_reference` for ingress normalization.
    pub fn device_alias_map(&self) -> BTreeMap<String, String> {
        self.entries
            .iter()
            .filter(|(_, entry)| entry.prefix == DEVICE_PREFIX)
            .map(|(alias, entry)| (alias.clone(), entry.native_id.clone()))
            .collect()
    }

    /// Snapshot of `public_reference -> devN` for display formatting.
    pub fn native_to_device_alias_map(&self) -> BTreeMap<String, String> {
        self.entries
            .iter()
            .filter(|(_, entry)| entry.prefix == DEVICE_PREFIX)
            .map(|(alias, entry)| (entry.native_id.clone(), alias.clone()))
            .collect()
    }

    /// Replaces native public device references with `devN` in tool-contract
    /// device fields (`target_ref`, `device_refs[]`, and nested grant inputs).
    pub(crate) fn alias_device_arguments(&self, tool: &str, value: &mut Value) {
        let Some(object) = value.as_object_mut() else {
            return;
        };
        if let Some(target) = object.get_mut("target_ref")
            && let Some(alias) = target.as_str().and_then(|native| self.device_alias(native))
        {
            *target = Value::String(alias.into());
        }
        if let Some(refs) = object.get_mut("device_refs").and_then(Value::as_array_mut) {
            for item in refs {
                if let Some(alias) = item.as_str().and_then(|native| self.device_alias(native)) {
                    *item = Value::String(alias.into());
                }
            }
        }
        if tool == crate::permission_tools::REQUEST_CAPABILITY_GRANTS_TOOL_NAME
            && let Some(items) = object.get_mut("items").and_then(Value::as_array_mut)
        {
            for item in items {
                if let Some(target) = item.pointer_mut("/exact_input/target_ref")
                    && let Some(alias) =
                        target.as_str().and_then(|native| self.device_alias(native))
                {
                    *target = Value::String(alias.into());
                }
            }
        }
    }

    /// Replaces native public device references with `devN` inside subagent
    /// receipt `devices[]` arrays.
    fn project_subagent_devices(&self, value: &mut Value) {
        fn replace_list(state: &UiReferenceState, value: &mut Value) {
            if let Some(devices) = value.get_mut("devices").and_then(Value::as_array_mut) {
                for item in devices {
                    if let Some(alias) = item.as_str().and_then(|native| state.device_alias(native))
                    {
                        *item = Value::String(alias.into());
                    }
                }
            }
        }
        replace_list(self, value);
        if let Some(items) = value.get_mut("subagents").and_then(Value::as_array_mut) {
            for item in items {
                replace_list(self, item);
            }
        }
    }

    /// Accepted device observations and server-issued selectors allocate aliases.
    /// Ordering follows the result structure; request projection allocates no IDs.
    pub fn observe(&mut self, history: &[ChatMessage]) -> Result<bool, AgentError> {
        let before = self.entries.clone();
        let mut desktop_changed = false;
        let verified = crate::result_model_ids::verified_results(history, 0);
        for message in history {
            let source = message.trusted_tool_result();
            let browser = crate::agent_loop::verified_browser_result(source).is_some();
            let native = message.role == ChatRole::Tool
                && message.tool_call_id.as_ref().is_some_and(|id| {
                    history.iter().flat_map(|m| &m.tool_calls).any(|call| {
                        call.id == *id
                            && matches!(
                                call.name.as_str(),
                                crate::tool_names::INSPECT_DESKTOP_UI
                                    | crate::tool_names::INSPECT_DESKTOP_SESSION
                                    | crate::tool_names::READ_CURRENT_SCREEN
                            )
                    })
                });
            let new_desktop = native && self.desktop_position(&message.message_id);
            desktop_changed |= new_desktop;
            let accepted = message.tool_call_id.as_ref().and_then(|id| {
                verified
                    .iter()
                    .find(|(call, _)| call.id == *id)
                    .map(|(call, _)| call.name.as_str())
            });
            let data_tool = crate::agent_data_model::tool(source).filter(|tool| {
                history.iter().flat_map(|m| &m.tool_calls).any(|call| {
                    Some(&call.id) == message.tool_call_id.as_ref() && call.name == *tool
                })
            });
            if is_schedule_result(message)
                && let Ok(value) = serde_json::from_str::<Value>(&message.text)
            {
                self.observe_records(&value, &message.message_id)?;
                continue;
            }
            if !native && !browser && accepted.is_none() && data_tool.is_none() {
                continue;
            }
            let Ok(value) = crate::image_input::structured_tool_result(&source.text) else {
                continue;
            };
            let mut error = None;
            visit_references(&value, &mut |reference| {
                if error.is_none()
                    && !(accepted.is_some_and(crate::file_handles::file_tool)
                        && native_reference(reference)
                            .is_some_and(|(prefix, _)| matches!(prefix, "f" | "d")))
                {
                    error = self.register(reference, &message.message_id).err();
                }
            });
            if let Some(error) = error {
                return Err(error);
            }
            if new_desktop
                && message.tool_ok != Some(false)
                && (message.tool_status.is_none() || message.is_tool_evidence())
            {
                desktop_changed |= self.observe_desktop(
                    ReferenceSource::Message(message.message_id.clone()),
                    &message.message_id,
                    &value,
                    source.tool_call_id.as_deref(),
                    source.data_envelope.as_ref(),
                );
            }
            if data_tool.is_some() {
                self.observe_records(&value, &message.message_id)?;
                self.observe_conversations(
                    &value,
                    ReferenceSource::Message(message.message_id.clone()),
                )?;
            }
            if let Some(tool) = accepted {
                self.observe_cursors(
                    tool,
                    &value,
                    ReferenceSource::Message(message.message_id.clone()),
                )?;
            }
        }
        self.observe_results(history)?;
        self.observe_selectors(history)?;
        self.observe_attachment_slots(history)?;
        self.observe_history_pages(history)?;
        Ok(desktop_changed || self.entries != before)
    }

    /// Subagent, task, background task and preview ids issued in results
    /// receive short aliases.
    fn observe_selectors(&mut self, history: &[ChatMessage]) -> Result<(), AgentError> {
        for message in history {
            // Runtime delegation state exists only in a request projection; it
            // reuses existing aliases and never allocates one.
            let carries = matches!(message.role, ChatRole::Tool | ChatRole::UntrustedOutput)
                || crate::subagent::model_ids::is_receipt(message);
            if !carries {
                continue;
            }
            let Ok(value) = crate::image_input::structured_tool_result(&message.text) else {
                continue;
            };
            let mut found = Vec::new();
            visit_selector_values(&value, &mut |native| {
                if let Some(prefix) = selector_prefix(native) {
                    found.push((prefix, native.to_owned()));
                }
            });
            for (prefix, native) in found {
                self.register_entry(
                    prefix,
                    native.clone(),
                    &serde_json::json!({"selector": native}),
                    ReferenceSource::Message(message.message_id.clone()),
                )?;
            }
        }
        Ok(())
    }

    /// Replace selector aliases in known id fields with their native ids.
    pub(crate) fn expand_selector_ids(&self, value: &mut Value) -> Result<(), AgentError> {
        if let Some(requests) = value.get_mut("requests").and_then(Value::as_array_mut) {
            for request in requests {
                self.expand_selector_ids(request)?;
            }
        }
        let Some(object) = value.as_object_mut() else {
            return Ok(());
        };
        for (field, prefixes) in SELECTOR_FIELDS {
            let Some(value) = object.get_mut(field) else {
                continue;
            };
            for id in selector_ids_mut(value) {
                let selected = id.as_str().unwrap_or_default();
                // Server-issued selectors stay valid after their result leaves
                // the conversation; the native id names a durable record.
                match self.entries.get(selected) {
                    Some(entry) if prefixes.contains(&entry.prefix.as_str()) => {
                        *id = Value::String(entry.native_id.clone());
                    }
                    Some(_) => {
                        return Err(invalid(
                            "ID has the wrong type; copy it from the matching result",
                        ));
                    }
                    None if selector_alias_shape(selected) => {
                        return Err(invalid(
                            "ID is unavailable in this conversation; copy it from a current result",
                        ));
                    }
                    None => {}
                }
            }
        }
        Ok(())
    }

    /// Present recorded selectors with the aliases the model saw.
    pub(crate) fn alias_selector_ids(&self, value: &mut Value) {
        if let Some(requests) = value.get_mut("requests").and_then(Value::as_array_mut) {
            for request in requests {
                self.alias_selector_ids(request);
            }
        }
        let Some(object) = value.as_object_mut() else {
            return;
        };
        self.alias_selector_fields(object);
    }

    fn alias_selector_fields(&self, object: &mut serde_json::Map<String, Value>) {
        for (field, _) in SELECTOR_FIELDS {
            let Some(value) = object.get_mut(field) else {
                continue;
            };
            for id in selector_ids_mut(value) {
                if let Some(alias) = id.as_str().and_then(|native| {
                    selector_prefix(native).and_then(|prefix| self.alias(prefix, native, None))
                }) {
                    *id = Value::String(alias.into());
                }
            }
        }
    }

    /// A result alias names the verified message whose projection offers it.
    fn observe_results(&mut self, history: &[ChatMessage]) -> Result<(), AgentError> {
        for message in history {
            if !matches!(message.role, ChatRole::Tool | ChatRole::UntrustedOutput) {
                continue;
            }
            // Registering an already observed result only re-adds its source.
            let id = &message.message_id;
            if self
                .exact_alias("res", id, &serde_json::json!({"result_message_id": id}))
                .is_some_and(|alias| {
                    self.entries[alias]
                        .sources
                        .contains(&ReferenceSource::Message(id.clone()))
                })
            {
                continue;
            }
            let mut projected = message.clone();
            crate::result_model_ids::project_result_message(&mut projected, Some(self));
            let Ok(value) = serde_json::from_str::<Value>(&projected.text) else {
                continue;
            };
            if RESULT_OUTPUT_FIELDS
                .iter()
                .any(|field| value.get(*field).and_then(Value::as_str) == Some(&message.message_id))
            {
                self.register_entry(
                    "res",
                    message.message_id.clone(),
                    &serde_json::json!({"result_message_id": message.message_id}),
                    ReferenceSource::Message(message.message_id.clone()),
                )?;
            }
        }
        Ok(())
    }

    /// Replace result aliases with the message ids that result resolution reads.
    pub(crate) fn expand_result_ids(&self, value: &mut Value) -> Result<(), AgentError> {
        let mut error = None;
        visit_result_selectors(value, &mut |id| {
            let Some(selected) = id.as_str() else {
                return;
            };
            match self.entries.get(selected) {
                Some(entry) if entry.prefix == "res" && !entry.sources.is_empty() => {
                    *id = Value::String(entry.native_id.clone());
                }
                Some(entry) if entry.prefix != "res" => {
                    error.get_or_insert(invalid(
                        "Result ID has the wrong type; copy the result ID from the verified result",
                    ));
                }
                Some(_) => {
                    error.get_or_insert(invalid(
                        "Result ID is unavailable in this conversation; copy it from a current verified result",
                    ));
                }
                None if result_alias_shape(selected) => {
                    error.get_or_insert(invalid(
                        "Result ID is unavailable in this conversation; copy it from a current verified result",
                    ));
                }
                None => {}
            }
        });
        error.map_or(Ok(()), Err)
    }

    /// Present recorded result selectors with the aliases the model saw.
    pub(crate) fn alias_result_ids(&self, value: &mut Value) {
        visit_result_selectors(value, &mut |id| {
            if let Some(alias) = id
                .as_str()
                .and_then(|native| self.alias("res", native, None))
            {
                *id = Value::String(alias.into());
            }
        });
    }

    fn cursor_paths(tool: &str) -> &'static [&'static str] {
        match tool {
            crate::tool_names::INSPECT_FILES => &["/ReadContext/FileMetadataInspect/next_cursor"],
            "read_service_status" => &["/ReadContext/ServiceStatus/next_cursor", "/next_cursor"],
            "list_applications" => &["/next_cursor", "/ReadContext/ApplicationList/next_cursor"],
            "list_subagents" => &["/next_cursor"],
            "read_conversation_attachment" => &["/cursor"],
            _ => &[],
        }
    }

    fn observe_cursors(
        &mut self,
        tool: &str,
        value: &Value,
        source: ReferenceSource,
    ) -> Result<(), AgentError> {
        for path in Self::cursor_paths(tool) {
            if let Some(cursor) = value.pointer(path).and_then(Value::as_str)
                && !cursor.is_empty()
            {
                let reference = serde_json::json!({"cursor":cursor,"tool_name":tool});
                self.register_entry(CURSOR_PREFIX, cursor.into(), &reference, source.clone())?;
            }
        }
        Ok(())
    }

    fn observe_conversations(
        &mut self,
        value: &Value,
        source: ReferenceSource,
    ) -> Result<(), AgentError> {
        let mut ids = BTreeSet::new();
        crate::agent_data_model::conversations(value, &mut |id| {
            ids.insert(id.to_owned());
        });
        for id in ids {
            self.register_entry(
                "cv",
                id.clone(),
                &serde_json::json!({"conversation_id":id}),
                source.clone(),
            )?;
        }
        Ok(())
    }

    /// Resolve only the query selector; the original model call and its digest stay intact.
    pub fn resolve_conversation_request(
        &self,
        request: &desk_agent_protocol::ai_agent::history::ConversationSearchRequest,
    ) -> Result<desk_agent_protocol::ai_agent::history::ConversationSearchRequest, AgentError> {
        let mut request = request.clone();
        for id in &mut request.conversation_ids {
            if id.strip_prefix("cv").is_some_and(|digits| {
                !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
            }) {
                let mut value = Value::String(id.clone());
                self.expand_id(&mut value, &["cv"], &mut Vec::new())?;
                *id = value.as_str().expect("expanded conversation ID").into();
            }
        }
        Ok(request)
    }

    pub(crate) fn alias_conversation_arguments(&self, tool: &str, value: &mut Value) {
        if tool == "search_conversations"
            && let Some(ids) = value
                .get_mut("conversation_ids")
                .and_then(Value::as_array_mut)
        {
            for id in ids {
                if let Some(alias) = id.as_str().and_then(|id| self.alias("cv", id, None)) {
                    *id = Value::String(alias.into());
                }
            }
        }
    }

    fn project_conversations(&self, value: &mut Value, source: &str) {
        fn ids(state: &UiReferenceState, value: &mut Value, source: &str) {
            for field in ["conversation_id", "root_conversation_id"] {
                if let Some(id) = value.get_mut(field)
                    && let Some(alias) = id
                        .as_str()
                        .and_then(|id| state.alias("cv", id, Some(source)))
                {
                    *id = Value::String(alias.into());
                }
            }
        }
        ids(self, value, source);
        if let Some(hits) = value.get_mut("hits").and_then(Value::as_array_mut) {
            for hit in hits {
                ids(self, hit, source);
            }
        }
    }

    pub(crate) fn observe_attachment(
        &mut self,
        part: &crate::conversation_attachment::batch::PreparedAttachment,
    ) -> Result<bool, AgentError> {
        part.metadata.verify(&part.content)?;
        let Some(envelope) = &part.metadata.source_envelope else {
            return Ok(false);
        };
        if part.metadata.kind != crate::conversation_attachment::ContentKind::Json {
            return Ok(false);
        }
        if envelope.validate().is_err() || part.metadata.storage_truncated {
            return Ok(false);
        }
        let Ok(value) = crate::image_input::structured_tool_result(
            std::str::from_utf8(&part.content)
                .map_err(|_| invalid("Invalid attachment encoding"))?,
        ) else {
            return Ok(false);
        };
        let before = self.entries.clone();
        let source = ReferenceSource::Attachment {
            id: part.metadata.attachment_id.clone(),
            message: part.metadata.message_id.clone(),
        };
        let mut error = None;
        visit_references(&value, &mut |reference| {
            if error.is_none()
                && let Some((prefix, native)) = native_reference(reference)
                && !(crate::file_handles::file_tool(&envelope.provenance.source_tool_name)
                    && matches!(prefix, "f" | "d"))
            {
                error = self
                    .register_entry(prefix, native, reference, source.clone())
                    .err();
            }
        });
        if let Some(error) = error {
            return Err(error);
        }
        if crate::ai_agent::data_tools::is_data_tool(&envelope.provenance.source_tool_name) {
            self.observe_conversations(&value, source.clone())?;
        }
        let desktop = matches!(
            envelope.provenance.source_tool_name.as_str(),
            crate::tool_names::INSPECT_DESKTOP_SESSION | crate::tool_names::INSPECT_DESKTOP_UI
        ) && self.observe_desktop(
            source.clone(),
            &part.metadata.message_id,
            &value,
            part.metadata.source.tool_call_id(),
            Some(envelope),
        );
        self.observe_cursors(&envelope.provenance.source_tool_name, &value, source)?;
        Ok(desktop || self.entries != before)
    }

    pub(crate) fn attachment_cursor_alias(&self, cursor: &str) -> Result<String, AgentError> {
        let value = serde_json::json!({"cursor":cursor,"tool_name":"read_conversation_attachment"});
        if let Some(id) = self.exact_alias(CURSOR_PREFIX, cursor, &value) {
            return Ok(id.clone());
        }
        let next = self
            .counters
            .get(CURSOR_PREFIX)
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| invalid("Conversation reference sequence exhausted"))?;
        Ok(format!("{CURSOR_PREFIX}{next}"))
    }

    pub(crate) fn register_attachment_cursor(
        &mut self,
        attachment: &str,
        message: &str,
        cursor: &str,
    ) -> Result<String, AgentError> {
        let value = serde_json::json!({"cursor":cursor,"tool_name":"read_conversation_attachment"});
        self.register_entry(
            CURSOR_PREFIX,
            cursor.into(),
            &value,
            ReferenceSource::Attachment {
                id: attachment.into(),
                message: message.into(),
            },
        )?;
        self.exact_alias(CURSOR_PREFIX, cursor, &value)
            .cloned()
            .ok_or_else(|| invalid("Attachment cursor was not registered"))
    }

    pub(crate) fn retain_attachment_sources(
        &mut self,
        available: &BTreeSet<String>,
        protected: &BTreeSet<String>,
    ) -> bool {
        let mut changed = false;
        for entry in self.entries.values_mut() {
            let before = entry.sources.len();
            entry.sources.retain(|source| match source {
                ReferenceSource::Attachment { id, .. } => available.contains(id),
                _ => true,
            });
            changed |= before != entry.sources.len();
        }
        let before = self.entries.len();
        self.entries
            .retain(|id, entry| !entry.sources.is_empty() || protected.contains(id));
        if self.entries.len() != before {
            self.rebuild_indexes();
            changed = true;
        }
        changed
    }

    pub(crate) fn has_attachment_sources(&self) -> bool {
        self.entries.values().any(|entry| {
            entry
                .sources
                .iter()
                .any(|source| matches!(source, ReferenceSource::Attachment { .. }))
        })
    }

    pub(crate) fn has_attachment_aliases(&self) -> bool {
        self.has_prefix(ATTACHMENT_PREFIX)
    }

    pub(crate) fn has_prefix(&self, prefix: &str) -> bool {
        self.entries.values().any(|entry| entry.prefix == prefix)
    }

    fn project_cursors(&self, tool: &str, value: &mut Value) {
        for path in Self::cursor_paths(tool) {
            if let Some(id) = value.pointer_mut(path)
                && let Some(native) = id.as_str()
            {
                let reference = serde_json::json!({"cursor":native,"tool_name":tool});
                if let Some(alias) = self.exact_alias(CURSOR_PREFIX, native, &reference) {
                    *id = Value::String(alias.clone());
                }
            }
        }
    }

    /// Retire unreachable mappings without reusing their sequence numbers.
    pub fn retain_sources(
        &mut self,
        sources: &BTreeSet<String>,
        protected: &BTreeSet<String>,
    ) -> bool {
        let mut changed = false;
        self.entries.retain(|id, entry| {
            let before = entry.sources.len();
            entry.sources.retain(|source| match source {
                ReferenceSource::Message(id) => sources.contains(id),
                ReferenceSource::Attachment { .. }
                | ReferenceSource::Record
                | ReferenceSource::Device(_) => true,
            });
            let retained = !entry.sources.is_empty() || protected.contains(id);
            changed |= !retained || before != entry.sources.len();
            retained
        });
        changed |= self.files.retain_messages(sources);
        changed |= self.prune_desktop(sources);
        changed |= self.recycle_records(protected);
        self.rebuild_indexes();
        changed
    }

    /// Actively retire mappings owned exclusively by messages that just moved
    /// into an append-only cold history chunk, advancing `desktop`'s retired
    /// position watermark and preserving all protected aliases/file handles.
    pub fn retire_archived_messages(
        &mut self,
        archived_message_ids: &BTreeSet<String>,
        retired_call_ids: &BTreeSet<String>,
        hot_message_ids: &BTreeSet<String>,
        hot_call_ids: &BTreeSet<String>,
        protected: &BTreeSet<String>,
    ) -> bool {
        let mut changed = false;
        self.entries.retain(|id, entry| {
            let before = entry.sources.len();
            entry.sources.retain(|source| match source {
                ReferenceSource::Message(msg_id) => {
                    !archived_message_ids.contains(msg_id) || hot_message_ids.contains(msg_id)
                }
                ReferenceSource::Attachment { .. }
                | ReferenceSource::Record
                | ReferenceSource::Device(_) => true,
            });
            let retained = !entry.sources.is_empty() || protected.contains(id);
            changed |= !retained || before != entry.sources.len();
            retained
        });
        changed |= self
            .files
            .retire_archived_calls(retired_call_ids, hot_call_ids);
        changed |= self.files.retain_messages(hot_message_ids);
        changed |= self.prune_desktop(hot_message_ids);
        changed |= self.recycle_records(protected);
        self.rebuild_indexes();
        changed
    }

    /// Bounds durable record aliases. Only entries whose showing messages have
    /// all left the conversation are candidates; the oldest unprotected ones
    /// beyond the per-prefix limit are dropped. Dropped aliases are never reused.
    fn recycle_records(&mut self, protected: &BTreeSet<String>) -> bool {
        let mut changed = false;
        for prefix in RECORD_PREFIXES {
            let mut candidates = self
                .entries
                .iter()
                .filter(|(id, entry)| {
                    entry.prefix == *prefix
                        && entry
                            .sources
                            .iter()
                            .all(|source| *source == ReferenceSource::Record)
                        && !protected.contains(*id)
                })
                .filter_map(|(id, _)| Some((id[prefix.len()..].parse::<u64>().ok()?, id.clone())))
                .collect::<Vec<_>>();
            if candidates.len() <= MAX_RECORD_ALIASES {
                continue;
            }
            candidates.sort_unstable();
            for (_, id) in &candidates[..candidates.len() - MAX_RECORD_ALIASES] {
                self.entries.remove(id);
                changed = true;
            }
        }
        changed
    }

    /// Registers a durable record shown by `message`.
    fn register_record(
        &mut self,
        field: &str,
        prefix: &str,
        native: &str,
        message: &str,
    ) -> Result<(), AgentError> {
        let reference = serde_json::json!({ field: native });
        self.register_entry(
            prefix,
            native.into(),
            &reference,
            ReferenceSource::Message(message.into()),
        )?;
        let id = self
            .exact_alias(prefix, native, &reference)
            .cloned()
            .expect("registered record alias");
        self.entries
            .get_mut(&id)
            .expect("derived reference index")
            .sources
            .insert(ReferenceSource::Record);
        Ok(())
    }

    /// Registers an attachment shown by `message`.
    pub(crate) fn register_attachment(
        &mut self,
        native: &str,
        message: &str,
    ) -> Result<(), AgentError> {
        self.register_record("attachment_id", ATTACHMENT_PREFIX, native, message)
    }

    /// Externalized results and command streams name their attachments in
    /// server-built raw result slots.
    fn observe_attachment_slots(&mut self, history: &[ChatMessage]) -> Result<(), AgentError> {
        for message in history {
            for slot in message.raw_result.iter().flat_map(|raw| &raw.slots) {
                self.register_attachment(&slot.attachment_id, &message.message_id)?;
            }
        }
        Ok(())
    }

    /// The self-source distinguishes a child's result from message ids in
    /// summaries, notices and history cursors. Retiring a result retires this source.
    pub(crate) fn observe_evidence(&mut self, history: &[ChatMessage]) -> Result<bool, AgentError> {
        let mut changed = false;
        for message in history.iter().filter(|m| m.is_tool_evidence()) {
            if self.evidence_alias(message).is_none() {
                self.register_record(
                    "message_id",
                    MESSAGE_PREFIX,
                    &message.message_id,
                    &message.message_id,
                )?;
                changed = true;
            }
        }
        Ok(changed)
    }

    pub(crate) fn evidence_alias(&self, message: &ChatMessage) -> Option<&str> {
        self.alias(
            MESSAGE_PREFIX,
            &message.message_id,
            Some(&message.message_id),
        )
    }

    /// Keep structured results parseable and plain text independently labeled.
    /// Only the authorized, redacted model copy receives this reference.
    pub(crate) fn label_evidence(&self, message: &mut ChatMessage) {
        if message.is_tool_evidence()
            && let Some(alias) = self.evidence_alias(message)
        {
            if let Ok(Value::Object(mut object)) = serde_json::from_str(&message.text) {
                object.insert("evidence_ref".into(), Value::String(alias.into()));
                message.replace_identifiers(Value::Object(object).to_string());
                return;
            }
            let prefix = format!("[evidence_ref={alias}]\n");
            if !message.text.starts_with(&prefix) {
                message.replace_identifiers(format!("{prefix}{}", message.text));
            }
        }
    }

    /// History pages name the messages they show and the paging cursor.
    fn observe_history_pages(&mut self, history: &[ChatMessage]) -> Result<(), AgentError> {
        for message in history.iter().filter(|message| is_history_result(message)) {
            let Ok(mut value) = serde_json::from_str::<Value>(&message.text) else {
                continue;
            };
            let mut ids = Vec::new();
            visit_history_ids(&mut value, &mut |id| {
                if let Some(id) = id.as_str() {
                    ids.push(id.to_owned());
                }
            });
            for id in ids {
                self.register_record("message_id", MESSAGE_PREFIX, &id, &message.message_id)?;
            }
        }
        Ok(())
    }

    /// Registers message ids the model sees outside any history message, such
    /// as checkpoint facts and goal markers. Returns whether the table changed.
    pub(crate) fn register_message_ids<'a>(
        &mut self,
        natives: impl IntoIterator<Item = &'a str>,
    ) -> Result<bool, AgentError> {
        let before = self.entries.len();
        for native in natives {
            let reference = serde_json::json!({ "message_id": native });
            if self
                .exact_alias(MESSAGE_PREFIX, native, &reference)
                .is_none()
            {
                self.register_entry(
                    MESSAGE_PREFIX,
                    native.into(),
                    &reference,
                    ReferenceSource::Record,
                )?;
            }
        }
        Ok(self.entries.len() != before)
    }

    /// Aliases of the given message ids, used to protect them from recycling.
    pub(crate) fn message_alias(&self, native: &str) -> Option<&str> {
        self.alias(MESSAGE_PREFIX, native, None)
    }

    pub(crate) fn message_aliases<'a>(
        &self,
        natives: impl IntoIterator<Item = &'a str>,
    ) -> BTreeSet<String> {
        natives
            .into_iter()
            .filter_map(|native| self.alias(MESSAGE_PREFIX, native, None).map(str::to_owned))
            .collect()
    }

    /// Aliases of the given attachment ids, used to protect owner uploads from recycling.
    pub(crate) fn attachment_aliases<'a>(
        &self,
        natives: impl IntoIterator<Item = &'a str>,
    ) -> BTreeSet<String> {
        natives
            .into_iter()
            .filter_map(|native| {
                self.alias(ATTACHMENT_PREFIX, native, None)
                    .map(str::to_owned)
            })
            .collect()
    }

    fn alias_message_id(&self, id: &mut Value) {
        if let Some(alias) = id
            .as_str()
            .and_then(|native| self.alias(MESSAGE_PREFIX, native, None))
        {
            *id = Value::String(alias.into());
        }
    }

    /// Presents message ids by their aliases in checkpoint summaries, history
    /// pages and goal markers. Unregistered ids stay native.
    fn project_message_ids(&self, message: &mut ChatMessage) {
        if message.role == ChatRole::ContextSummary {
            // Compression inputs share the role but are not summaries.
            let Ok(mut summary) =
                serde_json::from_str::<crate::model_context::ContextSummaryV1>(&message.text)
            else {
                return;
            };
            summary.visit_source_message_ids(&mut |id| {
                if let Some(alias) = self.alias(MESSAGE_PREFIX, id, None) {
                    *id = alias.into();
                }
            });
            if let Ok(text) = serde_json::to_string(&summary) {
                message.replace_identifiers(text);
            }
            return;
        }
        if is_history_result(message)
            && let Ok(mut value) = serde_json::from_str::<Value>(&message.text)
        {
            visit_history_ids(&mut value, &mut |id| self.alias_message_id(id));
            message.replace_identifiers(value.to_string());
            return;
        }
        if message.role == ChatRole::SystemEvent
            && let Ok(mut value) = serde_json::from_str::<Value>(&message.text)
            && matches!(
                value["authority"].as_str(),
                Some("server_goal_original" | "server_goal_state")
            )
        {
            if let Some(id) = value.get_mut("source_message_id") {
                self.alias_message_id(id);
            }
            if let Some(ids) = value
                .pointer_mut("/checkpoint/evidence_ids")
                .and_then(Value::as_array_mut)
            {
                ids.iter_mut().for_each(|id| self.alias_message_id(id));
            }
            if let Some(ids) = value
                .pointer_mut("/checkpoint/protected_attachment_ids")
                .and_then(Value::as_array_mut)
            {
                for id in ids {
                    if let Some(alias) =
                        id.as_str().and_then(|native| self.attachment_alias(native))
                    {
                        *id = Value::String(alias.into());
                    }
                }
            }
            message.replace_identifiers(value.to_string());
        }
    }

    /// The alias of an attachment, if one is registered.
    pub(crate) fn attachment_alias(&self, native: &str) -> Option<&str> {
        self.alias(ATTACHMENT_PREFIX, native, None)
    }

    /// Presents the attachments registered for this message by their aliases.
    /// Only server-built locations change: delivery parts, command streams,
    /// the screenshot reference field or its plain-text line.
    fn project_attachments(&self, message: &mut ChatMessage) {
        if !matches!(message.role, ChatRole::Tool | ChatRole::UntrustedOutput) {
            return;
        }
        let source = message.message_id.as_str();
        let alias = |native: &str| self.alias(ATTACHMENT_PREFIX, native, Some(source));
        let registered = self.entries.values().any(|entry| {
            entry.prefix == ATTACHMENT_PREFIX
                && entry
                    .sources
                    .contains(&ReferenceSource::Message(source.into()))
        });
        if !registered {
            return;
        }
        if let Ok(mut value) = crate::image_input::structured_tool_result(&message.text) {
            let mut changed = false;
            let mut replace = |id: Option<&mut Value>| {
                if let Some(id) = id
                    && let Some(alias) = id.as_str().and_then(alias)
                {
                    *id = Value::String(alias.into());
                    changed = true;
                }
            };
            replace(value.get_mut("attachment_id"));
            for list in ["parts", "streams"] {
                if let Some(items) = value.get_mut(list).and_then(Value::as_array_mut) {
                    for item in items {
                        replace(item.pointer_mut("/content/reference/attachment_id"));
                    }
                }
            }
            if changed {
                let omitted = message
                    .text
                    .trim_end()
                    .ends_with(crate::image_input::IMAGE_NOT_RETAINED_PLACEHOLDER);
                let mut text = value.to_string();
                if omitted {
                    text.push('\n');
                    text.push_str(crate::image_input::IMAGE_NOT_RETAINED_PLACEHOLDER);
                }
                message.replace_identifiers(text);
            }
            return;
        }
        const LINE: &str = "Screenshot attachment_id: ";
        let projected = message
            .text
            .split('\n')
            .map(|line| {
                line.strip_prefix(LINE)
                    .and_then(alias)
                    .map_or_else(|| line.to_owned(), |alias| format!("{LINE}{alias}"))
            })
            .collect::<Vec<_>>()
            .join("\n");
        message.replace_identifiers(projected);
    }

    /// Expands record aliases in the top-level record fields of model arguments.
    /// Native ids pass through; an unknown or mistyped alias is rejected.
    pub(crate) fn expand_record_ids(&self, value: &mut Value) -> Result<(), AgentError> {
        let Some(object) = value.as_object_mut() else {
            return Ok(());
        };
        for (field, prefix) in RECORD_FIELDS {
            if let Some(id) = object.get_mut(*field)
                && let Some(selected) = id.as_str()
            {
                *id = Value::String(self.expand_record_id(prefix, selected)?);
            }
        }
        Ok(())
    }

    /// Strict `msgN` alias expansion for `load_conversation_history`.
    /// Rejects raw native message IDs and unregistered aliases.
    pub(crate) fn expand_strict_message_id(&self, id: &str) -> Result<String, AgentError> {
        match self.entries.get(id) {
            Some(entry) if entry.prefix == MESSAGE_PREFIX => Ok(entry.native_id.clone()),
            Some(_) => Err(invalid(
                "ID has the wrong type; copy a message alias such as msg1 from a summary, work_state, or history page",
            )),
            None => Err(invalid(
                "Unknown message alias; pass a registered msgN alias shown in a summary, work_state, or history page",
            )),
        }
    }

    /// Expands one record id of the given prefix.
    pub(crate) fn expand_record_id(&self, prefix: &str, id: &str) -> Result<String, AgentError> {
        match self.entries.get(id) {
            Some(entry) if entry.prefix == prefix => Ok(entry.native_id.clone()),
            Some(_) => Err(invalid(
                "ID has the wrong type; copy it from the matching result",
            )),
            None if record_alias_shape(id) => Err(invalid(
                "ID is unavailable in this conversation; copy it from a current result",
            )),
            None => Ok(id.into()),
        }
    }

    /// Present record ids in a result with the aliases registered for it.
    fn project_records(&self, value: &mut Value, source: &str) {
        visit_record_ids(value, &mut |field, id| {
            let prefix = RECORD_FIELDS.iter().find(|(name, _)| *name == field)?.1;
            self.alias(prefix, id, Some(source)).map(str::to_owned)
        });
    }

    /// Registers records that the model sees outside any conversation message,
    /// such as current memory facts. Returns whether the table changed.
    pub(crate) fn register_records<'a>(
        &mut self,
        field: &str,
        natives: impl Iterator<Item = &'a str>,
    ) -> Result<bool, AgentError> {
        let prefix = RECORD_FIELDS
            .iter()
            .find(|(name, _)| *name == field)
            .expect("known record field")
            .1;
        let before = self.entries.len();
        for native in natives {
            let reference = serde_json::json!({ field: native });
            if self.exact_alias(prefix, native, &reference).is_none() {
                self.register_entry(prefix, native.into(), &reference, ReferenceSource::Record)?;
            }
        }
        Ok(self.entries.len() != before)
    }

    /// Aliases of the given records, used to protect them from recycling.
    pub(crate) fn record_aliases<'a>(
        &self,
        field: &str,
        natives: impl Iterator<Item = &'a str>,
    ) -> BTreeSet<String> {
        let prefix = RECORD_FIELDS
            .iter()
            .find(|(name, _)| *name == field)
            .expect("known record field")
            .1;
        natives
            .filter_map(|native| self.alias(prefix, native, None).map(str::to_owned))
            .collect()
    }

    /// Presents current memory facts with their record aliases.
    pub(crate) fn project_current_memories(&self, message: &mut ChatMessage) {
        if !crate::ai_agent::current_memory::is_projection(message) {
            return;
        }
        let Ok(mut value) = serde_json::from_str::<Value>(&message.text) else {
            return;
        };
        if let Some(memories) = value.get_mut("memories").and_then(Value::as_array_mut) {
            for memory in memories {
                if let Some(id) = memory.get_mut("memory_id")
                    && let Some(alias) = id
                        .as_str()
                        .and_then(|native| self.alias("mem", native, None))
                {
                    *id = Value::String(alias.into());
                }
                if let Some(device) = memory
                    .get("device")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    && let Some(object) = memory.as_object_mut()
                {
                    match self.device_alias_for_source(&device) {
                        Some(alias) => {
                            object.insert("device".into(), Value::String(alias.into()));
                        }
                        None => {
                            object.remove("device");
                        }
                    }
                }
            }
        }
        message.replace_identifiers(value.to_string());
    }

    fn observe_records(&mut self, value: &Value, message: &str) -> Result<(), AgentError> {
        let mut found = Vec::new();
        let mut copy = value.clone();
        visit_record_ids(&mut copy, &mut |field, id| {
            found.push((field.to_owned(), id.to_owned()));
            None
        });
        for (field, native) in found {
            let prefix = RECORD_FIELDS
                .iter()
                .find(|(name, _)| *name == field)
                .expect("visited record field")
                .1;
            self.register_record(&field, prefix, &native, message)?;
        }
        Ok(())
    }

    pub(crate) fn retained_call_aliases(
        &self,
        history: &[ChatMessage],
        requests: &[crate::dynamic_run::PermissionRequest],
    ) -> BTreeSet<String> {
        fn collect(
            state: &UiReferenceState,
            tool: &str,
            value: &Value,
            ids: &mut BTreeSet<String>,
        ) {
            // Recorded calls expand result and selector aliases on recovery.
            let mut copy = value.clone();
            let mut found = Vec::new();
            visit_result_selectors(&mut copy, &mut |id| {
                if let Some(id) = id.as_str() {
                    found.push(id.to_owned());
                }
            });
            for (field, _) in RECORD_FIELDS {
                if let Some(id) = value.get(*field).and_then(Value::as_str) {
                    found.push(id.to_owned());
                }
            }
            if tool == crate::ai_agent::data_tools::READ_MEMORIES
                && let Some(ids) = value.get("memory_ids").and_then(Value::as_array)
            {
                for id in ids.iter().filter_map(Value::as_str) {
                    found.push(id.to_owned());
                }
            }
            if tool == crate::conversation_attachment::READ_ATTACHMENT_TOOL
                && let Some(id) = value.get("attachment_id").and_then(Value::as_str)
            {
                found.push(id.to_owned());
            }
            if tool == crate::subagent::tools::UPDATE_TASK {
                found.extend(
                    selector_ids(&value["evidence_refs"])
                        .into_iter()
                        .map(str::to_owned),
                );
            }
            if tool == crate::conversation_history::LOAD_CONVERSATION_HISTORY_TOOL_NAME {
                for field in [
                    "before_message_id",
                    "around_message_id",
                    "result_message_id",
                ] {
                    if let Some(id) = value.get(field).and_then(Value::as_str) {
                        found.push(id.to_owned());
                    }
                }
            }
            for request in
                std::iter::once(value).chain(value["requests"].as_array().into_iter().flatten())
            {
                for (field, _) in SELECTOR_FIELDS {
                    if let Some(value) = request.get(field) {
                        found.extend(selector_ids(value).into_iter().map(str::to_owned));
                    }
                }
            }
            ids.extend(
                found
                    .into_iter()
                    .filter(|id| state.entries.contains_key(id)),
            );
            let ui = matches!(
                tool,
                crate::tool_names::INSPECT_DESKTOP_UI
                    | crate::tool_names::READ_CURRENT_SCREEN
                    | "execute_ui_actions"
                    | "send_background_input"
                    | "send_raw_input"
                    | "execute_wayland_output_input"
                    | "preview_computer_action"
            ) || crate::browser_model_ids::supports(tool);
            if ui {
                if let Some(alias) = value
                    .pointer("/application_scope/application")
                    .and_then(|reference| state.projected_alias(reference))
                {
                    ids.insert(alias.into());
                }
                if let Some(id) = value
                    .pointer("/application_scope/application_id")
                    .and_then(Value::as_str)
                    && state.entries.contains_key(id)
                {
                    ids.insert(id.into());
                }
                for field in [
                    "application",
                    "target",
                    "root",
                    "window",
                    "page",
                    "element",
                    "composer",
                    "send_control",
                    "to_field",
                    "subject_field",
                    "body_field",
                ] {
                    if let Some(alias) = value
                        .get(field)
                        .and_then(|reference| state.projected_alias(reference))
                    {
                        ids.insert(alias.into());
                    }
                }
                for field in [
                    "application_id",
                    "window_id",
                    "root_id",
                    "output_id",
                    "page_id",
                    "element_id",
                    "composer_id",
                    "send_control_id",
                    "to_field_id",
                    "subject_field_id",
                    "body_field_id",
                ] {
                    if let Some(id) = value.get(field).and_then(Value::as_str)
                        && state.entries.contains_key(id)
                    {
                        ids.insert(id.into());
                    }
                }
                for field in ["steps", "fields"] {
                    if let Some(items) = value.get(field).and_then(Value::as_array) {
                        for item in items {
                            collect(state, tool, item, ids);
                        }
                    }
                }
                if let Some(action) = value.get("action") {
                    collect(state, tool, action, ids);
                }
                if let Some(params) = value.get("params") {
                    collect(state, tool, params, ids);
                }
            }
            if crate::document_model_ids::supports(tool) {
                for field in ["target", "document"] {
                    if let Some(alias) = value
                        .get(field)
                        .and_then(|reference| state.projected_alias(reference))
                    {
                        ids.insert(alias.into());
                    }
                }
                for field in ["target_id", "document_id"] {
                    if let Some(id) = value.get(field).and_then(Value::as_str)
                        && state.entries.contains_key(id)
                    {
                        ids.insert(id.into());
                    }
                }
                if tool == "preview_computer_action"
                    && let Some(actions) = value.get("actions").and_then(Value::as_array)
                {
                    for action in actions {
                        collect(state, tool, action, ids);
                    }
                }
            }
            if tool == "search_conversations"
                && let Some(conversations) = value.get("conversation_ids").and_then(Value::as_array)
            {
                for id in conversations.iter().filter_map(Value::as_str) {
                    if state
                        .entries
                        .get(id)
                        .is_some_and(|entry| entry.prefix == "cv")
                    {
                        ids.insert(id.into());
                    }
                }
            }
            if !UiReferenceState::cursor_paths(tool).is_empty()
                && let Some(id) = value.get("cursor").and_then(Value::as_str)
                && state
                    .entries
                    .get(id)
                    .is_some_and(|entry| entry.prefix == CURSOR_PREFIX)
            {
                ids.insert(id.into());
            }
            // The internal proposal synthesized from a direct call carries
            // that call's resolved input.
            if tool == crate::permission_tools::REQUEST_CAPABILITY_GRANTS_TOOL_NAME
                && let Some(items) = value.get("items").and_then(Value::as_array)
            {
                for item in items {
                    if let Some(alias) = item
                        .pointer("/application_scope/application")
                        .and_then(|reference| state.projected_alias(reference))
                    {
                        ids.insert(alias.into());
                    }
                    if let Some(name) = item["tool_name"].as_str() {
                        collect(state, name, &item["exact_input"], ids);
                    }
                }
            }
        }
        let mut ids = BTreeSet::new();
        for call in history.iter().flat_map(|message| &message.tool_calls) {
            if let Ok(value) = serde_json::from_str::<Value>(&call.arguments_json) {
                collect(self, &call.name, &value, &mut ids);
            }
        }
        for request in requests {
            if matches!(
                request.state,
                crate::dynamic_run::PermissionRequestState::Denied
                    | crate::dynamic_run::PermissionRequestState::Replaced
                    | crate::dynamic_run::PermissionRequestState::Withdrawn
            ) {
                continue;
            }
            for item in &request.items {
                if let Some(input) = item.canonical_input_json.as_deref()
                    && let Ok(value) = serde_json::from_str::<Value>(input)
                {
                    collect(self, &item.tool_name, &value, &mut ids);
                }
            }
        }
        ids
    }

    pub(crate) fn argument_sources(&self, call: &ToolCall) -> Vec<BTreeSet<ReferenceSource>> {
        let mut message = ChatMessage::text("argument-sources", ChatRole::Assistant, "");
        message.tool_calls.push(crate::chat::ToolCallRef {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments_json: call.arguments_json.clone(),
        });
        self.retained_call_aliases(&[message], &[])
            .into_iter()
            .filter_map(|id| self.entries.get(&id).map(|entry| entry.sources.clone()))
            .collect()
    }

    /// A request-local copy where each `(number, original)` pair also lists
    /// `number` as a source of every entry the original message showed, so
    /// review evidence quoted under its number projects the same aliases.
    pub(crate) fn with_evidence_sources(&self, pairs: &[(String, String)]) -> Self {
        let mut state = self.clone();
        state.number_file_evidence(pairs);
        for entry in state.entries.values_mut() {
            let numbers: Vec<_> = pairs
                .iter()
                .filter(|(_, original)| {
                    entry.sources.iter().any(|source| match source {
                        ReferenceSource::Message(id) => id == original,
                        ReferenceSource::Attachment { message, .. } => message == original,
                        ReferenceSource::Record | ReferenceSource::Device(_) => false,
                    })
                })
                .map(|(number, _)| ReferenceSource::Message(number.clone()))
                .collect();
            entry.sources.extend(numbers);
        }
        state
    }

    /// The unique alias of a bare native id among the given prefixes.
    pub fn matches_background_task(&self, name: &str, task_id: &str) -> bool {
        name == task_id || self.unique_alias(&["j"], task_id) == Some(name)
    }

    pub(crate) fn unique_alias(&self, prefixes: &[&str], native_id: &str) -> Option<&str> {
        let mut aliases = prefixes
            .iter()
            .filter_map(|prefix| self.alias(prefix, native_id, None));
        let alias = aliases.next()?;
        aliases.next().is_none().then_some(alias)
    }

    fn alias(&self, prefix: &str, native_id: &str, source: Option<&str>) -> Option<&str> {
        let aliases = self.native_index.get(&(prefix.into(), native_id.into()))?;
        let mut matches = aliases.iter().filter_map(|id| {
            let entry = self.entries.get(id)?;
            source
                .is_none_or(|source| {
                    entry.sources.iter().any(|locator| match locator {
                        ReferenceSource::Message(id) => id == source,
                        ReferenceSource::Attachment { message, .. } => message == source,
                        ReferenceSource::Record | ReferenceSource::Device(_) => false,
                    })
                })
                .then_some((id, entry))
        });
        let first = matches.next()?;
        // Multiple incarnations must never silently bind to the latest one.
        matches.next().is_none().then_some(first.0.as_str())
    }

    pub(crate) fn observation_alias(&self, id: &str, source: &str, prefix: &str) -> bool {
        self.entries.get(id).is_some_and(|entry| {
            entry.prefix == prefix && self.alias(prefix, &entry.native_id, Some(source)) == Some(id)
        })
    }

    pub(crate) fn screenshot_window_alias(&self, window: &Value) -> Option<&str> {
        if let Some(token) = window.get("token") {
            return self
                .exact_alias("w", token.as_str()?, window)
                .map(String::as_str);
        }
        // A repeated projection may already contain a session window alias.
        let (id, entry) = self.entries.get_key_value(window.get("id")?.as_str()?)?;
        (window["kind"] == "window" && entry.prefix == "w").then_some(id.as_str())
    }

    pub(crate) fn observed_reference(&self, alias: &str) -> Option<&Value> {
        self.entries.get(alias).map(|entry| &entry.reference)
    }

    pub(crate) fn projected_alias(&self, value: &Value) -> Option<&str> {
        let (prefix, native) = native_reference(value)?;
        self.exact_alias(prefix, &native, value).map(String::as_str)
    }

    pub(crate) fn shorten_value(&self, value: &mut Value, source: Option<&str>) {
        crate::document_model_ids::map_live_references(value, &mut |reference| {
            self.shorten_value(reference, source)
        });
        if let Some(alias) = self.projected_alias(value).map(str::to_owned)
            && value.get("token").is_some()
        {
            let kind = value["object_kind"].clone();
            *value = serde_json::json!({"id":alias,"kind":kind});
            return;
        }
        match value {
            Value::Object(object) => {
                // Reference-only result fields, never arbitrary strings or IDs.
                let prefix = object
                    .get("kind")
                    .and_then(|kind| ObjectKind::deserialize(kind).ok())
                    .map(object_kind_prefix);
                if let Some(prefix) = prefix
                    && let Some(native) = object.get("id").and_then(Value::as_str)
                    && let Some(alias) = self.alias(prefix, native, source)
                {
                    object.insert("id".into(), Value::String(alias.into()));
                }
                if let Some(reference) = object.get("object_ref") {
                    let alias = self
                        .projected_alias(reference)
                        .or_else(|| {
                            let prefix = match reference["kind"].as_str()? {
                                "application" => "a",
                                "window" => "w",
                                "ui_element" => "e",
                                "desktop_session" => "s",
                                "desktop_output" => "o",
                                _ => return None,
                            };
                            self.alias(prefix, reference["id"].as_str()?, source)
                        })
                        .map(str::to_owned);
                    if let Some(alias) = alias
                        && object.contains_key("element_id")
                    {
                        object.insert("element_id".into(), Value::String(alias));
                    }
                }
                for (key, prefix) in [
                    ("application_id", "a"),
                    ("window_id", "w"),
                    ("root_id", ""),
                    ("output_id", "o"),
                    ("page_id", "p"),
                    ("element_id", "e"),
                    ("element_id", "b"),
                    ("composer_id", "b"),
                    ("send_control_id", "b"),
                    ("to_field_id", "b"),
                    ("subject_field_id", "b"),
                    ("body_field_id", "b"),
                ] {
                    if let Some(native) = object.get(key).and_then(Value::as_str) {
                        let alias = if prefix.is_empty() {
                            ["e", "w", "a", "s"]
                                .into_iter()
                                .find_map(|p| self.alias(p, native, source))
                        } else {
                            self.alias(prefix, native, source)
                        };
                        if let Some(alias) = alias {
                            object.insert(key.into(), Value::String(alias.into()));
                        }
                    }
                }
                self.alias_selector_fields(object);
                for field in RESULT_OUTPUT_FIELDS {
                    if let Some(id) = object.get_mut(field)
                        && let Some(alias) = id
                            .as_str()
                            .and_then(|native| self.alias("res", native, None))
                    {
                        *id = Value::String(alias.into());
                    }
                }
                for (field, child) in object.iter_mut() {
                    if !is_business_content(field) {
                        self.shorten_value(child, source);
                    }
                }
            }
            Value::Array(values) => values
                .iter_mut()
                .for_each(|v| self.shorten_value(v, source)),
            _ => {}
        }
    }

    pub(crate) fn project_message(&self, message: &mut ChatMessage) {
        self.project_attachments(message);
        self.project_message_ids(message);
        if message
            .attachment_read
            .as_ref()
            .is_some_and(|receipt| receipt.released)
            && let Ok(mut value) = serde_json::from_str::<Value>(&message.text)
            && let Some(receipt) = value.get_mut("attachment_read")
        {
            for path in ["/attachment_id", "/selection/attachment_id"] {
                if let Some(id) = receipt.pointer_mut(path)
                    && let Some(alias) =
                        id.as_str().and_then(|native| self.attachment_alias(native))
                {
                    *id = Value::String(alias.into());
                }
            }
            if let Some(selection) = receipt.get_mut("selection") {
                if let Some(fields) = selection.as_object_mut() {
                    fields.remove("query");
                }
                self.project_cursors(
                    crate::conversation_attachment::READ_ATTACHMENT_TOOL,
                    selection,
                );
            }
            message.replace_identifiers(value.to_string());
        }
        let source = message.message_id.clone();
        let delegation = crate::subagent::model_ids::is_runtime(message);
        if (delegation || crate::subagent::model_ids::is_receipt(message))
            && let Ok(mut value) = crate::image_input::structured_tool_result(&message.text)
        {
            let body = if delegation && value.get("runtime_delegation_state").is_some() {
                value.get_mut("runtime_delegation_state")
            } else {
                Some(&mut value)
            };
            if let Some(body) = body {
                crate::subagent::model_ids::omit_internal_selectors(body);
                self.project_subagent_devices(body);
                self.shorten_value(body, None);
            }
            message.replace_identifiers(value.to_string());
        }
        if matches!(message.role, ChatRole::SystemEvent)
            && crate::runtime_context::is_runtime(message)
            && let Ok(mut value) = serde_json::from_str::<Value>(&message.text)
        {
            self.shorten_value(&mut value, None);
            message.replace_identifiers(value.to_string());
        }
        if matches!(message.role, ChatRole::Tool | ChatRole::UntrustedOutput)
            && let Ok(mut value) = crate::image_input::structured_tool_result(&message.text)
            && (value.pointer("/ReadContext").is_some()
                || self.entries.values().any(|entry| {
                    entry.prefix != ATTACHMENT_PREFIX
                        && entry.sources.iter().any(|origin| match origin {
                            ReferenceSource::Message(id) => id == &source,
                            ReferenceSource::Attachment { message, .. } => message == &source,
                            ReferenceSource::Record | ReferenceSource::Device(_) => false,
                        })
                }))
        {
            if is_schedule_result(message) {
                self.project_records(&mut value, &source);
                message.replace_identifiers(value.to_string());
                return;
            }
            if crate::agent_data_model::tool(message).is_some() {
                self.project_records(&mut value, &source);
                self.project_conversations(&mut value, &source);
            }
            self.shorten_value(&mut value, Some(&source));
            if let Some(envelope) = &message.data_envelope {
                self.project_cursors(&envelope.provenance.source_tool_name, &mut value);
            }
            let omitted = message
                .text
                .trim_end()
                .ends_with(crate::image_input::IMAGE_NOT_RETAINED_PLACEHOLDER);
            let mut text = value.to_string();
            if omitted {
                text.push('\n');
                text.push_str(crate::image_input::IMAGE_NOT_RETAINED_PLACEHOLDER);
            }
            message.replace_identifiers(text);
        }
    }

    /// Expand only known tool reference fields, then validate the exact native
    /// identity after the existing source/geometry/browser resolution.
    pub(crate) fn expand_call(
        &self,
        call: &ToolCall,
    ) -> Result<(ToolCall, Vec<Value>), AgentError> {
        let mut value: Value = serde_json::from_str(&call.arguments_json)
            .map_err(|_| invalid("Tool arguments must be JSON"))?;
        let ui_tool = matches!(
            call.name.as_str(),
            crate::tool_names::INSPECT_DESKTOP_UI
                | crate::tool_names::READ_CURRENT_SCREEN
                | "execute_ui_actions"
                | "send_background_input"
                | "send_raw_input"
                | "execute_wayland_output_input"
        ) || crate::browser_model_ids::supports(&call.name)
            || crate::document_model_ids::supports(&call.name);
        if ui_tool {
            let mut native = false;
            visit_references(&value, &mut |_| native = true);
            if native {
                return Err(invalid(
                    "Use observed short UI IDs in tool arguments; native reference objects are supplied by the server.",
                ));
            }
        }
        let mut expected = Vec::new();
        self.expand_arguments(&call.name, &mut value, &mut expected)?;
        Ok((
            ToolCall {
                arguments_json: value.to_string(),
                ..call.clone()
            },
            expected,
        ))
    }

    pub(crate) fn alias_native_arguments(&self, value: &mut Value) {
        let alias = self.projected_alias(value).map(str::to_owned);
        if let Some(alias) = alias {
            if value.get("task_id").is_some() {
                return;
            }
            let key = if value.get("token").is_some() {
                "token"
            } else if value.get("element_id").is_some() {
                "element_id"
            } else {
                "page_id"
            };
            value[key] = Value::String(alias);
            return;
        }
        match value {
            Value::Object(object) => object
                .iter_mut()
                .filter(|(field, _)| !is_business_content(field))
                .for_each(|(_, v)| self.alias_native_arguments(v)),
            Value::Array(array) => array
                .iter_mut()
                .for_each(|v| self.alias_native_arguments(v)),
            _ => {}
        }
    }

    fn expand_id(
        &self,
        value: &mut Value,
        prefixes: &[&str],
        expected: &mut Vec<Value>,
    ) -> Result<(), AgentError> {
        self.expand_ui_id(value, prefixes, expected, false)
    }

    fn expand_ui_id(
        &self,
        value: &mut Value,
        prefixes: &[&str],
        expected: &mut Vec<Value>,
        allow_scope: bool,
    ) -> Result<(), AgentError> {
        if value.is_null() {
            return Ok(());
        }
        let id = value
            .as_str()
            .ok_or_else(|| invalid("Use an observed short UI ID"))?;
        let entry = self.entries.get(id).ok_or_else(|| invalid("Object ID is unavailable in this conversation: it has not been observed or its source was removed. Read the matching object inspection tool and copy an ID from that result; no action was executed."))?;
        if entry.sources.is_empty() || self.desktop.withheld.contains(id) {
            return Err(invalid(
                "Object source is unavailable. Obtain a fresh ID from the matching object inspection tool; no action was executed.",
            ));
        }
        if !prefixes.contains(&entry.prefix.as_str()) {
            return Err(invalid(
                "Object ID has the wrong type; read the required object again",
            ));
        }
        if entry.prefix == "e" && entry.native_id.starts_with("scope-") && !allow_scope {
            return Err(invalid(
                "Use a scope reference only as inspect_desktop_ui root_id to query its contents.",
            ));
        }
        expected.push(entry.reference.clone());
        *value = Value::String(entry.native_id.clone());
        Ok(())
    }

    pub(crate) fn expand_arguments(
        &self,
        tool: &str,
        value: &mut Value,
        expected: &mut Vec<Value>,
    ) -> Result<(), AgentError> {
        self.expand_result_ids(value)?;
        self.expand_selector_ids(value)?;
        if tool == crate::conversation_attachment::READ_ATTACHMENT_TOOL
            && let Some(id) = value.get_mut("attachment_id")
            && let Some(selected) = id.as_str()
        {
            *id = Value::String(self.expand_record_id(ATTACHMENT_PREFIX, selected)?);
        }
        if tool == crate::conversation_history::LOAD_CONVERSATION_HISTORY_TOOL_NAME {
            for field in [
                "before_message_id",
                "around_message_id",
                "result_message_id",
            ] {
                if let Some(id) = value.get_mut(field)
                    && let Some(selected) = id.as_str()
                {
                    *id = Value::String(self.expand_strict_message_id(selected)?);
                }
            }
        }
        if !Self::cursor_paths(tool).is_empty()
            && let Some(id) = value.get_mut("cursor")
            && let Some(selector) = id.as_str()
        {
            let entry = self.entries.get(selector)
                .filter(|entry| !entry.sources.is_empty() && entry.prefix == CURSOR_PREFIX && entry.reference["tool_name"] == tool)
                .ok_or_else(|| invalid("Unknown, expired or mismatched cursor. Read the first page of the same resource again; no action was executed."))?;
            *id = Value::String(entry.native_id.clone());
        }
        if crate::document_model_ids::supports(tool) {
            for field in ["target_id", "document_id"] {
                if let Some(id) = value.get_mut(field) {
                    self.expand_id(
                        id,
                        &["doc", "ws", "r", "pr", "sl", "sh", "f", "d", "w", "a", "e"],
                        expected,
                    )?;
                }
            }
            if tool == "preview_computer_action"
                && let Some(actions) = value.get_mut("actions").and_then(Value::as_array_mut)
            {
                for action in actions {
                    self.expand_arguments(tool, action, expected)?;
                    if action.pointer("/action/adapter").and_then(Value::as_str)
                        == Some("ui_in_application")
                        && let Some(id) = action.pointer_mut("/action/action/application_id")
                    {
                        self.expand_id(id, &["a"], expected)?;
                    }
                }
            }
        }
        let native = matches!(
            tool,
            crate::tool_names::INSPECT_DESKTOP_UI
                | "execute_ui_actions"
                | "send_background_input"
                | "send_raw_input"
                | "execute_wayland_output_input"
                | crate::tool_names::READ_CURRENT_SCREEN
                | "preview_computer_action"
        );
        let browser = crate::browser_model_ids::supports(tool) && tool != "create_formula_workbook";
        if native || browser {
            let scope_allowed = tool == crate::tool_names::INSPECT_DESKTOP_UI
                && (value["element_only"] != true || !value["element_id"].is_null());
            for (field, prefixes) in [
                ("application_id", &["a"][..]),
                ("window_id", &["w"][..]),
                ("root_id", &["s", "a", "w", "e"][..]),
                ("output_id", &["o"][..]),
                ("page_id", &["p"][..]),
                ("element_id", if browser { &["b"][..] } else { &["e"][..] }),
                ("composer_id", &["b"][..]),
                ("send_control_id", &["b"][..]),
                ("to_field_id", &["b"][..]),
                ("subject_field_id", &["b"][..]),
                ("body_field_id", &["b"][..]),
            ] {
                if let Some(id) = value.get_mut(field) {
                    let previous = expected.len();
                    self.expand_ui_id(id, prefixes, expected, scope_allowed && field == "root_id")?;
                    if tool == crate::tool_names::INSPECT_DESKTOP_UI && field == "element_id" {
                        // Search uses a stable element ID, not a snapshot reference.
                        expected.truncate(previous);
                    }
                }
            }
            if let Some(steps) = value.get_mut("steps").and_then(Value::as_array_mut) {
                for step in steps {
                    self.expand_arguments(tool, step, expected)?;
                }
            }
            if tool == "send_background_input"
                && let Some(action) = value.get_mut("action")
                && let Some(id) = action.get_mut("element_id")
            {
                self.expand_id(id, &["e"], expected)?;
            }
            if browser {
                if let Some(fields) = value.get_mut("fields").and_then(Value::as_array_mut) {
                    for field in fields {
                        if let Some(id) = field.get_mut("element_id") {
                            self.expand_id(id, &["b"], expected)?;
                        }
                    }
                }
                if let Some(id) = value.pointer_mut("/attachment/element_id") {
                    self.expand_id(id, &["b"], expected)?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn validate_resolved(expected: &[Value], call: &ToolCall) -> Result<(), AgentError> {
        let value: Value = serde_json::from_str(&call.arguments_json)
            .map_err(|_| invalid("Invalid resolved UI call"))?;
        let mut found = Vec::new();
        visit_references(&value, &mut |value| found.push(value.clone()));
        if expected.iter().any(|reference| !found.contains(reference)) {
            return Err(invalid(
                "UI reference changed since observation. Read the desktop/UI or browser again; no action was executed.",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn reference(token: &str, snapshot: &str) -> Value {
        serde_json::json!({"token":token,"snapshot_id":snapshot,"object_kind":"application","expires_at":"2030-01-01T00:00:00Z"})
    }

    #[test]
    fn incarnations_of_one_native_id_keep_separate_aliases() {
        let mut state = UiReferenceState::default();
        let first = reference("same-token", "snapshot-1");
        let second = reference("same-token", "snapshot-2");
        state.register(&first, "m1").unwrap();
        state.register(&first, "m2").unwrap();
        state.register(&second, "m3").unwrap();
        assert_eq!(state.entries.len(), 2);
        assert_eq!(state.projected_alias(&first), Some("a1"));
        assert_eq!(state.projected_alias(&second), Some("a2"));
        assert_eq!(state.alias("a", "same-token", Some("m2")), Some("a1"));
        assert_eq!(state.alias("a", "same-token", None), None);
        let restored: UiReferenceState =
            serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
        assert_eq!(restored, state);
        assert_eq!(restored.projected_alias(&second), Some("a2"));
    }
    #[test]
    fn recorded_calls_restore_aliases_but_preserve_native_inputs_and_business_text() {
        exercise_recorded_call_inputs();
    }

    #[test]
    fn recorded_calls_restore_aliases_on_small_stacks() {
        for bytes in [1024 * 1024, 2 * 1024 * 1024] {
            std::thread::Builder::new()
                .stack_size(bytes)
                .spawn(exercise_recorded_call_inputs)
                .unwrap()
                .join()
                .unwrap();
        }
    }

    fn exercise_recorded_call_inputs() {
        let mut session = crate::ai_agent::test_support::personal_session("owner", "run", "device");
        session.input_revision = 1;
        session.bind_agent_input_targets(&[]).unwrap();
        let native = reference("native-application", "recorded-snapshot");
        session.ui_references.register(&native, "source").unwrap();
        let original = ToolCall {
            id: "inspect".into(),
            name: "inspect_desktop_ui".into(),
            arguments_json: r#"{ "target_ref": "device", "root_id": "a1", "query":"a1" }"#.into(),
        };
        let executed =
            crate::ui_model_ids::resolve_session_call_with_context(&original, &session, 0, None)
                .unwrap();
        let recorded = crate::ui_model_ids::resolve_recorded_call(&original, &session).unwrap();
        let canonical = |call: &ToolCall| {
            crate::permission_tools::canonical_tool_permission_input_json(
                &call.name,
                serde_json::from_str(&call.arguments_json).unwrap(),
            )
            .unwrap()
        };
        assert_eq!(canonical(&recorded), canonical(&executed));
        let value: Value = serde_json::from_str(&recorded.arguments_json).unwrap();
        assert_eq!(value["root"], native);
        assert_eq!(value["query"], serde_json::json!("a1"));
        assert_eq!(
            canonical(&crate::ui_model_ids::resolve_recorded_call(&executed, &session).unwrap()),
            canonical(&executed)
        );
        session.conversation.extend([
            ChatMessage::agent_tool_calls(
                "proposal",
                "",
                vec![crate::chat::ToolCallRef {
                    id: original.id.clone(),
                    name: original.name.clone(),
                    arguments_json: original.arguments_json.clone(),
                }],
            ),
            ChatMessage::tool_result(
                "later-observation",
                &original.id,
                serde_json::json!({"ReadContext":{"DesktopUiInspect":{
                    "root":reference("native-application", "later-snapshot")
                }}})
                .to_string(),
            ),
        ]);
        // An opaque alias retains its exact object; a newer observation with
        // the same native token must not silently rebind historical calls.
        assert_eq!(
            canonical(
                &crate::ui_model_ids::resolve_session_call_with_context(
                    &original, &session, 0, None
                )
                .unwrap()
            ),
            canonical(&executed)
        );
        assert_eq!(
            canonical(&crate::ui_model_ids::resolve_recorded_call(&original, &session).unwrap()),
            canonical(&executed)
        );
        let invalid = ToolCall {
            arguments_json: r#"{"root_id":"a99"}"#.into(),
            ..original.clone()
        };
        assert!(crate::ui_model_ids::resolve_recorded_call(&invalid, &session).is_err());
        let wrong_kind = ToolCall {
            arguments_json: r#"{"window_id":"a1"}"#.into(),
            name: "read_current_screen".into(),
            ..original.clone()
        };
        assert!(crate::ui_model_ids::resolve_recorded_call(&wrong_kind, &session).is_err());
        assert_eq!(
            original.arguments_json,
            r#"{ "target_ref": "device", "root_id": "a1", "query":"a1" }"#
        );
    }

    #[test]
    fn aliases_are_stable_persisted_independent_and_never_reused() {
        let mut state = UiReferenceState::default();
        state
            .register(&reference("long-native-id", "first"), "obs1")
            .unwrap();
        state
            .register(&reference("long-native-id", "first"), "obs2")
            .unwrap();
        assert_eq!(state.entries.len(), 1);
        let mut restored: UiReferenceState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        restored
            .register(&reference("long-native-id", "second"), "obs3")
            .unwrap();
        assert_eq!(
            restored.entries["a1"].reference,
            reference("long-native-id", "first")
        );
        restored.retain_sources(&BTreeSet::new(), &BTreeSet::new());
        restored
            .register(&reference("another-id", "third"), "obs4")
            .unwrap();
        assert!(restored.entries.contains_key("a3"));
        let mut other = UiReferenceState::default();
        other
            .register(&reference("different-object", "first"), "obs1")
            .unwrap();
        assert_ne!(state.entries["a1"].reference, other.entries["a1"].reference);
    }
    #[test]
    fn expansion_preserves_text_and_rejects_incarnation_changes() {
        let mut state = UiReferenceState::default();
        state.register(&reference("native", "old"), "obs").unwrap();
        let call = ToolCall {
            id: "call".into(),
            name: "send_raw_input".into(),
            arguments_json: serde_json::json!({"application_id":"a1","action":{"text":"a1"}})
                .to_string(),
        };
        let (expanded, expected) = state.expand_call(&call).unwrap();
        let value: Value = serde_json::from_str(&expanded.arguments_json).unwrap();
        assert_eq!(value["action"]["text"], "a1");
        let resolved = ToolCall {
            arguments_json: serde_json::json!({"target":reference("native","new")}).to_string(),
            ..call
        };
        assert!(UiReferenceState::validate_resolved(&expected, &resolved).is_err());
    }
    #[test]
    fn authenticated_attachment_reference_resolves_without_inline_body() {
        let mut session = crate::session::PersistedAgentSession::new(
            "session",
            "owner",
            "device",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-10-10T00:00:00Z",
        );
        let original = reference("native-in-attachment", "original-snapshot");
        session
            .ui_references
            .register(&original, "attachment-source")
            .unwrap();
        let call = ToolCall {
            id: "read".into(),
            name: "inspect_desktop_ui".into(),
            arguments_json: serde_json::json!({"root_id":"a1","query":"Calendar"}).to_string(),
        };
        let resolved =
            crate::ui_model_ids::resolve_session_call_with_context(&call, &session, 1, None)
                .unwrap();
        let value: Value = serde_json::from_str(&resolved.arguments_json).unwrap();
        assert_eq!(value["root"], original);
        let wrong = ToolCall {
            arguments_json: serde_json::json!({"root_id":"native-in-attachment"}).to_string(),
            ..call
        };
        assert!(
            crate::ui_model_ids::resolve_session_call_with_context(&wrong, &session, 1, None)
                .is_err()
        );
    }
}

#[cfg(test)]
mod reference_lifecycle_tests {
    use super::*;
    use serde_json::json;

    fn document(token: &str) -> Value {
        json!({"token":token,"snapshot_id":"document-version","object_kind":"document","expires_at":"2099-01-01T00:00:00Z"})
    }

    #[test]
    fn attachment_sources_survive_history_retirement_and_restore_indexes() {
        let mut state = UiReferenceState::default();
        let value = document("complete-device-token");
        state
            .register_entry(
                "doc",
                "complete-device-token".into(),
                &value,
                ReferenceSource::Attachment {
                    id: "attachment".into(),
                    message: "observation".into(),
                },
            )
            .unwrap();
        state.retain_sources(&BTreeSet::new(), &BTreeSet::new());
        let restored: UiReferenceState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(restored, state);
        assert_eq!(restored.projected_alias(&value), Some("doc1"));
        let mut retired = restored;
        retired.retain_attachment_sources(&BTreeSet::new(), &BTreeSet::new());
        assert!(retired.projected_alias(&value).is_none());
        retired
            .register(&document("different-device-token"), "new")
            .unwrap();
        assert!(retired.entries.contains_key("doc2"));
    }

    #[test]
    fn service_cursor_uses_the_registered_tool_name_and_restores_original_binding() {
        let history = crate::result_model_ids::tests::evidence(
            "read_service_status",
            "services",
            json!({"query":"ssh"}),
            json!({"ReadContext":{"ServiceStatus":{"next_cursor":"complete-query-bound-service-cursor","complete":false}}}),
        );
        let mut references = UiReferenceState::default();
        references.observe(&history).unwrap();
        let mut projected = history.last().unwrap().clone();
        references.project_message(&mut projected);
        assert_eq!(
            serde_json::from_str::<Value>(&projected.text).unwrap()["ReadContext"]["ServiceStatus"]
                ["next_cursor"],
            "cur1"
        );
        let call = ToolCall {
            id: "next".into(),
            name: "read_service_status".into(),
            arguments_json: json!({"query":"ssh","cursor":"cur1"}).to_string(),
        };
        let (expanded, _) = references.expand_call(&call).unwrap();
        let value: Value = serde_json::from_str(&expanded.arguments_json).unwrap();
        assert_eq!(value["cursor"], "complete-query-bound-service-cursor");
        assert_eq!(value["query"], json!("ssh"));
        for invalid in ["c1", "cur2", "123", "complete-query-bound-service-cursor"] {
            let forged = ToolCall {
                arguments_json: json!({"query":"ssh","cursor":invalid}).to_string(),
                ..call.clone()
            };
            assert!(references.expand_call(&forged).is_err(), "{invalid}");
        }
    }

    #[test]
    fn cursors_are_typed_and_unrelated_references_do_not_change_them() {
        let mut state = UiReferenceState::default();
        let cursor = state
            .register_attachment_cursor("attachment", "source", "complete-query-bound-cursor")
            .unwrap();
        assert_eq!(cursor, "cur1");
        state.register(&document("unrelated"), "another").unwrap();
        assert_eq!(
            state
                .attachment_cursor_alias("complete-query-bound-cursor")
                .unwrap(),
            cursor
        );
        let call = ToolCall {
            id: "read".into(),
            name: "read_conversation_attachment".into(),
            arguments_json: json!({"attachment_id":"attachment","cursor":cursor}).to_string(),
        };
        let (expanded, _) = state.expand_call(&call).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&expanded.arguments_json).unwrap()["cursor"],
            "complete-query-bound-cursor"
        );
        let wrong = ToolCall {
            name: "inspect_files".into(),
            ..call
        };
        assert!(state.expand_call(&wrong).is_err());
    }

    #[test]
    fn only_declared_selector_fields_protect_references() {
        let mut state = UiReferenceState::default();
        state
            .register(&document("device-token"), "observation")
            .unwrap();
        let history = vec![ChatMessage::agent_tool_calls(
            "call",
            "",
            vec![crate::chat::ToolCallRef {
                id: "model-call".into(),
                name: "replace_live_document_body".into(),
                arguments_json:
                    json!({"target_id":"doc1","text":"doc2","note":{"target_id":"doc3"}})
                        .to_string(),
            }],
        )];
        assert_eq!(
            state.retained_call_aliases(&history, &[]),
            BTreeSet::from(["doc1".into()])
        );
    }

    #[test]
    fn retained_document_reference_restores_exact_snapshot_and_rejects_evicted_source() {
        let mut session = crate::session::PersistedAgentSession::new(
            "run",
            "owner",
            "device",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-01-01T00:00:00Z",
        );
        let original = document("opaque-document");
        session
            .ui_references
            .register_entry(
                "doc",
                "opaque-document".into(),
                &original,
                ReferenceSource::Attachment {
                    id: "retained".into(),
                    message: "source".into(),
                },
            )
            .unwrap();
        let call = ToolCall {
            id: "inspect".into(),
            name: "inspect_live_document".into(),
            arguments_json: json!({"target_id":"doc1"}).to_string(),
        };
        let resolved =
            crate::ui_model_ids::resolve_session_call_with_context(&call, &session, 1, None)
                .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&resolved.arguments_json).unwrap()["target"],
            original
        );
        assert!(
            crate::ui_model_ids::resolve_session_call_with_context(
                &call,
                &session,
                4_200_000_000_000,
                None
            )
            .is_err()
        );
        session
            .ui_references
            .retain_attachment_sources(&BTreeSet::new(), &BTreeSet::from(["doc1".into()]));
        assert!(session.ui_references.entries.contains_key("doc1"));
        assert!(
            crate::ui_model_ids::resolve_session_call_with_context(&call, &session, 1, None)
                .is_err()
        );
    }

    #[test]
    fn business_json_is_not_registered_or_rewritten_as_device_metadata() {
        let mut state = UiReferenceState::default();
        let original = document("device-token");
        state.register(&original, "observation").unwrap();
        let mut result = json!({"target":original,"note":{"target":original},"rows":[original]});
        state.shorten_value(&mut result, None);
        assert_eq!(result["target"]["id"], "doc1");
        assert_eq!(result["note"]["target"], original);
        assert_eq!(result["rows"][0], original);
    }

    #[test]
    fn equal_native_strings_in_different_types_are_not_merged() {
        let mut state = UiReferenceState::default();
        let native = "shared-string";
        let doc = document(native);
        state.register(&doc, "source").unwrap();
        let mut file = doc.clone();
        file["object_kind"] = json!("file");
        state.register(&file, "source").unwrap();
        assert_eq!(state.projected_alias(&doc), Some("doc1"));
        assert_eq!(state.projected_alias(&file), Some("f1"));
    }
}

#[cfg(test)]
mod record_tests {
    use super::*;
    use crate::chat::ChatMessage;

    fn schedule_result(message_id: &str, ids: &[String]) -> ChatMessage {
        let parent = crate::model_message_labels::model_bound_user_message(
            "owner".into(),
            "List timers".into(),
            desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                connection_id: "gateway".into(),
                connection_revision: 1,
                model_id: "model".into(),
                profile_revision: 1,
            },
        )
        .unwrap();
        let text = serde_json::json!({
            "ok": true,
            "tasks": ids.iter().map(|id| serde_json::json!({"schedule_id": id})).collect::<Vec<_>>()
        })
        .to_string();
        let mut message = ChatMessage::tool_result(message_id, "query", &text);
        message.data_envelope = crate::model_message_labels::composed_envelope(
            &crate::model_content::ModelContent::server_text(&text),
            parent.data_envelope.as_ref(),
            message_id,
            crate::model_message_labels::ServerResultSource::ScheduleQuery,
            false,
        )
        .unwrap();
        message
    }

    fn schedule(index: u8) -> String {
        crate::native_ids::from_bytes(crate::native_ids::Kind::Schedule, &[index; 16])
    }

    #[test]
    fn schedule_aliases_survive_their_result_and_expand_by_type() {
        let mut state = UiReferenceState::default();
        let result = schedule_result("listed", &[schedule(1)]);
        state.observe(std::slice::from_ref(&result)).unwrap();
        let mut projected = result.clone();
        state.project_message(&mut projected);
        let shown: Value = serde_json::from_str(&projected.text).unwrap();
        assert_eq!(shown["tasks"][0]["schedule_id"], "sc1");

        // The listed result leaves the conversation; the record alias stays.
        assert!(state.retain_sources(&BTreeSet::new(), &BTreeSet::new()));
        assert_eq!(state.expand_record_id("sc", "sc1").unwrap(), schedule(1));
        let restored: UiReferenceState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(restored, state);
        assert_eq!(restored.expand_record_id("sc", "sc1").unwrap(), schedule(1));

        assert_eq!(
            state.expand_record_id("sc", &schedule(2)).unwrap(),
            schedule(2)
        );
        assert!(state.expand_record_id("sc", "sc9").is_err());
        let mut arguments = serde_json::json!({"schedule_id": "sc1"});
        state.expand_record_ids(&mut arguments).unwrap();
        assert_eq!(arguments["schedule_id"], schedule(1));

        // Seeing the same record again reuses its alias.
        state
            .observe(&[schedule_result("again", &[schedule(1)])])
            .unwrap();
        assert_eq!(state.entries.len(), 1);
    }

    #[test]
    fn memory_results_and_current_facts_share_one_alias() {
        let native = crate::native_ids::stable(crate::native_ids::Kind::Memory, &"fact");
        let mut state = UiReferenceState::default();
        // A current fact registers before any result shows it.
        assert!(
            state
                .register_records("memory_id", std::iter::once(native.as_str()))
                .unwrap()
        );
        assert!(
            !state
                .register_records("memory_id", std::iter::once(native.as_str()))
                .unwrap()
        );
        let call = ChatMessage::agent_tool_calls(
            "caller",
            "",
            vec![crate::chat::ToolCallRef {
                id: "search".into(),
                name: crate::ai_agent::data_tools::SEARCH_MEMORIES.into(),
                arguments_json: "{}".into(),
            }],
        );
        let text = serde_json::json!({"memories":[{"memory_id": native}]}).to_string();
        let mut result = schedule_result("found", &[]);
        result.tool_call_id = Some("search".into());
        result.text = text.clone();
        result.data_envelope = crate::model_message_labels::named_envelope(
            &crate::model_content::ModelContent::builder()
                .unverified(&crate::model_content::Unverified::new(&text))
                .build(),
            result.data_envelope.as_ref(),
            "found",
            crate::ai_agent::data_tools::SEARCH_MEMORIES,
            false,
        )
        .unwrap();
        state.observe(&[call, result.clone()]).unwrap();
        assert_eq!(state.entries.len(), 1);
        let mut projected = result;
        state.project_message(&mut projected);
        let shown: Value = serde_json::from_str(&projected.text).unwrap();
        assert_eq!(shown["memories"][0]["memory_id"], "mem1");
        assert_eq!(state.expand_record_id("mem", "mem1").unwrap(), native);
        assert!(state.expand_record_id("sc", "mem1").is_err());
        assert_eq!(
            state.record_aliases("memory_id", std::iter::once(native.as_str())),
            BTreeSet::from(["mem1".to_owned()])
        );

        // read_memories result projects missing_ids/omitted_ids and call retains memory_ids aliases.
        let native2 = crate::native_ids::stable(crate::native_ids::Kind::Memory, &"fact-missing");
        let mut rm_result = schedule_result("rm-res", &[]);
        rm_result.tool_call_id = Some("rm-call".into());
        rm_result.text = serde_json::json!({
            "memories": [],
            "missing_ids": [native],
            "omitted_ids": [native2],
            "memory_state_generation": 1
        })
        .to_string();
        rm_result.data_envelope = crate::model_message_labels::named_envelope(
            &crate::model_content::ModelContent::builder()
                .unverified(&crate::model_content::Unverified::new(&rm_result.text))
                .build(),
            rm_result.data_envelope.as_ref(),
            "rm-res",
            crate::ai_agent::data_tools::READ_MEMORIES,
            false,
        )
        .unwrap();
        let rm_call = ChatMessage::agent_tool_calls(
            "rm-caller",
            "",
            vec![crate::chat::ToolCallRef {
                id: "rm-call".into(),
                name: crate::ai_agent::data_tools::READ_MEMORIES.into(),
                arguments_json: serde_json::json!({"memory_ids": ["mem1", "mem2"]}).to_string(),
            }],
        );
        state
            .observe(&[rm_call.clone(), rm_result.clone()])
            .unwrap();
        let mut projected_rm = rm_result;
        state.project_message(&mut projected_rm);
        let shown_rm: Value = serde_json::from_str(&projected_rm.text).unwrap();
        assert_eq!(shown_rm["missing_ids"][0], "mem1");
        assert_eq!(shown_rm["omitted_ids"][0], "mem2");
        let retained = state.retained_call_aliases(&[rm_call], &[]);
        assert!(retained.contains("mem1") && retained.contains("mem2"));
    }

    #[test]
    fn record_aliases_recycle_oldest_unprotected_beyond_the_limit() {
        let mut state = UiReferenceState::default();
        let ids = (0..=MAX_RECORD_ALIASES + 1)
            .map(|index| crate::native_ids::stable(crate::native_ids::Kind::Schedule, &index))
            .collect::<Vec<_>>();
        state.observe(&[schedule_result("listed", &ids)]).unwrap();
        let total = MAX_RECORD_ALIASES + 2;
        assert_eq!(state.entries.len(), total);

        // While the result is present nothing is recycled.
        let present = BTreeSet::from(["listed".to_owned()]);
        assert!(!state.retain_sources(&present, &BTreeSet::new()));
        assert_eq!(state.entries.len(), total);

        // sc1 is protected, so sc2 is the only candidate beyond the limit;
        // numeric order keeps sc10 although it sorts before sc2 as text.
        let protected = BTreeSet::from(["sc1".to_owned()]);
        assert!(state.retain_sources(&BTreeSet::new(), &protected));
        assert_eq!(state.entries.len(), MAX_RECORD_ALIASES + 1);
        for kept in ["sc1", "sc3", "sc10"] {
            assert!(state.entries.contains_key(kept), "{kept}");
        }
        assert!(state.expand_record_id("sc", "sc2").is_err());

        // A recycled record that appears again gets a new alias.
        state
            .observe(&[schedule_result("again", &ids[1..2])])
            .unwrap();
        let mut renewed = serde_json::json!({"schedule_id": ids[1].clone()});
        visit_record_ids(&mut renewed, &mut |_, native| {
            state.alias("sc", native, None).map(str::to_owned)
        });
        assert_eq!(renewed["schedule_id"], format!("sc{}", total + 1));
    }

    fn delivered(message_id: &str, list: &str, native: &str, slot: bool) -> ChatMessage {
        let text = serde_json::json!({
            list: [{"name":"stdout","source_truncated":false,"content":{"storage":"attachment","reference":{"attachment_id":native,"kind":"text","original_bytes":9000,"stored_bytes":9000,"storage_truncated":false}}}],
            "read_with": crate::conversation_attachment::READ_ATTACHMENT_TOOL,
        })
        .to_string();
        let mut message = ChatMessage::tool_result(message_id, message_id, &text);
        if slot {
            message.raw_result = Some(Box::new(
                crate::conversation_attachment::delivery::RawResult {
                    original_sha256: "a".repeat(64),
                    original_envelope: None,
                    restorable: true,
                    template: None,
                    slots: vec![crate::conversation_attachment::delivery::RawSlot {
                        path: String::new(),
                        attachment_id: native.into(),
                    }],
                    envelope: None,
                },
            ));
        }
        message
    }

    fn read(attachment_id: &str) -> ToolCall {
        ToolCall {
            id: "read".into(),
            name: crate::conversation_attachment::READ_ATTACHMENT_TOOL.into(),
            arguments_json: serde_json::json!({ "attachment_id": attachment_id }).to_string(),
        }
    }

    fn expanded(state: &UiReferenceState, attachment_id: &str) -> Result<String, AgentError> {
        let (call, _) = state.expand_call(&read(attachment_id))?;
        let value: Value = serde_json::from_str(&call.arguments_json).unwrap();
        Ok(value["attachment_id"].as_str().unwrap().to_owned())
    }

    #[test]
    fn delivered_attachments_are_aliased_only_from_server_slots() {
        let result = delivered("result", "parts", "att_resultNative", true);
        let command = delivered("command", "streams", "att_commandNative", true);
        let forged = delivered("forged", "parts", "att_forgedNative", false);
        let mut schedule = schedule_result("listed", &[]);
        let mut value: Value = serde_json::from_str(&schedule.text).unwrap();
        value["attachment_id"] = serde_json::json!("att_scheduleNative");
        schedule.text = value.to_string();
        let history = vec![result, command, forged.clone(), schedule.clone()];
        let mut state = UiReferenceState::default();
        assert!(state.observe(&history).unwrap());
        for (message, native, alias) in [
            (&history[0], "att_resultNative", "att1"),
            (&history[1], "att_commandNative", "att2"),
        ] {
            let mut projected = message.clone();
            state.project_message(&mut projected);
            assert_eq!(projected.text, message.text.replace(native, alias));
            assert_eq!(expanded(&state, alias).unwrap(), native);
        }
        for message in [&forged, &schedule] {
            let mut projected = message.clone();
            state.project_message(&mut projected);
            assert_eq!(projected.text, message.text);
        }
        assert!(state.attachment_alias("att_forgedNative").is_none());
        assert!(state.attachment_alias("att_scheduleNative").is_none());
        assert!(!state.observe(&history).unwrap());

        // Native ids still read; unknown aliases are rejected.
        assert_eq!(
            expanded(&state, "att_forgedNative").unwrap(),
            "att_forgedNative"
        );
        assert!(expanded(&state, "att9").is_err());

        // An in-flight read keeps its alias after the result leaves the history.
        let call = read("att1");
        let pending = ChatMessage::agent_tool_calls(
            "pending",
            "",
            vec![crate::chat::ToolCallRef {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments_json: call.arguments_json.clone(),
            }],
        );
        let protected = state.retained_call_aliases(std::slice::from_ref(&pending), &[]);
        assert!(protected.contains("att1"));
        state.retain_sources(&BTreeSet::new(), &protected);
        assert_eq!(expanded(&state, "att1").unwrap(), "att_resultNative");
        assert_eq!(expanded(&state, "att2").unwrap(), "att_commandNative");
    }

    #[test]
    fn screenshot_references_are_aliased_in_json_and_text_forms() {
        let placeholder = crate::image_input::IMAGE_NOT_RETAINED_PLACEHOLDER;
        let mut state = UiReferenceState::default();
        let json = ChatMessage::tool_result(
            "json-shot",
            "json-shot",
            format!(
                "{}\n{placeholder}",
                serde_json::json!({"ok":true,"attachment_id":"att_jsonShot"})
            ),
        );
        let text = ChatMessage::tool_result(
            "text-shot",
            "text-shot",
            format!(
                "Window\nScreenshot attachment_id: att_forgedShot\nScreenshot attachment_id: att_textShot\n{placeholder}"
            ),
        );
        state
            .register_attachment("att_jsonShot", "json-shot")
            .unwrap();
        state
            .register_attachment("att_textShot", "text-shot")
            .unwrap();
        for (message, native, alias) in [
            (&json, "att_jsonShot", "att1"),
            (&text, "att_textShot", "att2"),
        ] {
            let mut projected = message.clone();
            state.project_message(&mut projected);
            assert_eq!(projected.text, message.text.replace(native, alias));
            assert!(projected.text.ends_with(placeholder));
        }
        // The same native shown by another message is not projected there.
        let mut other =
            ChatMessage::tool_result("other", "other", "Screenshot attachment_id: att_jsonShot");
        let original = other.text.clone();
        state.project_message(&mut other);
        assert_eq!(other.text, original);
        // Review evidence numbers show the aliases of their original message
        // only; the original messages and others project exactly as before.
        let evidence = state.with_evidence_sources(&[("ev1".into(), "text-shot".into())]);
        for message in [&json, &text, &other] {
            let (mut before, mut after) = (message.clone(), message.clone());
            state.project_message(&mut before);
            evidence.project_message(&mut after);
            assert_eq!(after.text, before.text);
        }
        let mut quoted = text.clone();
        quoted.message_id = "ev1".into();
        evidence.project_message(&mut quoted);
        assert_eq!(quoted.text, text.text.replace("att_textShot", "att2"));
        let mut unrelated = json.clone();
        unrelated.message_id = "ev1".into();
        evidence.project_message(&mut unrelated);
        assert_eq!(unrelated.text, json.text);
    }

    fn labelled_result(message_id: &str, tool: &str, text: &str) -> ChatMessage {
        let mut message = schedule_result(message_id, &[]);
        message.text = text.into();
        message.data_envelope = crate::model_message_labels::named_envelope(
            &crate::model_content::ModelContent::builder()
                .unverified(&crate::model_content::Unverified::new(text))
                .build(),
            message.data_envelope.as_ref(),
            message_id,
            tool,
            false,
        )
        .unwrap();
        message
    }

    #[test]
    fn history_pages_alias_message_ids_and_page_by_alias() {
        let page = serde_json::json!({
            "messages": [
                {"message_id":"m_older","role":"user","text":"older"},
                {"message_id":"m_newer","role":"assistant","text":"newer"}
            ],
            "unavailable_count": 0,
            "availability_notice": "",
            "has_more": true,
            "next_before_message_id": "m_older"
        })
        .to_string();
        let history = labelled_result(
            "page",
            crate::conversation_history::LOAD_CONVERSATION_HISTORY_TOOL_NAME,
            &page,
        );
        // The same fields in another tool's result are not trusted.
        let other = labelled_result("other", "schedule_query", &page);
        let mut state = UiReferenceState::default();
        state.observe(&[history.clone(), other.clone()]).unwrap();
        let mut projected = history.clone();
        state.project_message(&mut projected);
        assert_eq!(
            projected.text,
            page.replace("m_older", "msg1").replace("m_newer", "msg2")
        );
        let mut untouched = other.clone();
        state.project_message(&mut untouched);
        assert_eq!(untouched.text, other.text);

        let call = |before: &str| ToolCall {
            id: "load".into(),
            name: crate::conversation_history::LOAD_CONVERSATION_HISTORY_TOOL_NAME.into(),
            arguments_json: serde_json::json!({ "before_message_id": before }).to_string(),
        };
        let before = |state: &UiReferenceState, id: &str| -> Result<String, AgentError> {
            let (call, _) = state.expand_call(&call(id))?;
            let value: Value = serde_json::from_str(&call.arguments_json).unwrap();
            Ok(value["before_message_id"].as_str().unwrap().to_owned())
        };
        assert_eq!(before(&state, "msg1").unwrap(), "m_older");
        assert!(before(&state, "m_older").is_err());
        assert!(before(&state, "msg9").is_err());
        assert!(before(&state, "sc1").is_err());

        // An in-flight page request keeps its alias after the page leaves.
        let pending = ChatMessage::agent_tool_calls(
            "pending",
            "",
            vec![crate::chat::ToolCallRef {
                id: "load".into(),
                name: crate::conversation_history::LOAD_CONVERSATION_HISTORY_TOOL_NAME.into(),
                arguments_json: call("msg1").arguments_json,
            }],
        );
        let protected = state.retained_call_aliases(std::slice::from_ref(&pending), &[]);
        assert!(protected.contains("msg1"));
    }

    #[test]
    fn summaries_and_goal_markers_show_registered_message_aliases() {
        let summary = crate::model_context::ContextSummaryV1 {
            goals: vec![crate::model_context::SummaryFactV1 {
                text: "goal".into(),
                source_message_ids: vec!["m_goal".into(), "m_unshown".into()],
            }],
            omitted_evidence: vec![crate::model_context::SummaryFactV1 {
                text: "evidence".into(),
                source_message_ids: vec!["m_evidence".into()],
            }],
            ..Default::default()
        };
        let canonical = serde_json::to_string(&summary).unwrap();
        let message = ChatMessage::context_summary("checkpoint:1", &canonical);
        let mut state = UiReferenceState::default();
        let mut unregistered = message.clone();
        state.project_message(&mut unregistered);
        assert_eq!(unregistered.text, canonical);

        assert!(
            state
                .register_message_ids(["m_goal", "m_evidence"])
                .unwrap()
        );
        assert!(!state.register_message_ids(["m_goal"]).unwrap());
        let mut projected = message.clone();
        state.project_message(&mut projected);
        assert_eq!(
            projected.text,
            canonical
                .replace("m_goal", "msg1")
                .replace("m_evidence", "msg2")
        );

        state.register_attachment("att_kept", "shot").unwrap();
        let marker = serde_json::json!({
            "authority": "server_goal_state",
            "source_message_id": "m_goal",
            "checkpoint": {"evidence_ids": ["m_evidence", "m_unshown"], "protected_attachment_ids": ["att_kept"]},
        })
        .to_string();
        let mut goal = ChatMessage::system_event("goal-fixed-state", &marker);
        state.project_message(&mut goal);
        let value: Value = serde_json::from_str(&goal.text).unwrap();
        assert_eq!(value["source_message_id"], "msg1");
        assert_eq!(
            value["checkpoint"]["evidence_ids"],
            serde_json::json!(["msg2", "m_unshown"])
        );
        assert_eq!(
            value["checkpoint"]["protected_attachment_ids"],
            serde_json::json!(["att1"])
        );

        // Aliases of displayed checkpoint facts survive recycling when protected.
        let protected = state.message_aliases(["m_goal", "m_evidence"]);
        for index in 0..MAX_RECORD_ALIASES + 4 {
            let id = format!("m_extra{index}");
            state.register_message_ids([id.as_str()]).unwrap();
        }
        state.retain_sources(&BTreeSet::new(), &protected);
        assert_eq!(state.message_aliases(["m_goal", "m_evidence"]), protected);
        assert!(state.message_aliases(["m_extra0"]).is_empty());
    }
}
