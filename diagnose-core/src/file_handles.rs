//! Session-owned file names and their independently verified receipt sources.

use crate::{
    chat::{ChatMessage, ChatRole, ToolCall},
    file_scope::{DirectoryConsent, SessionFileScope},
    provider_preflight::text_file::VerifiedTextFile,
    session::PersistedAgentSession,
    ui_references::UiReferenceState,
};
use desk_agent_protocol::{
    AgentError, AgentErrorKind,
    computer_use::{
        ComputerActionCompleted, ComputerActionOutput, ComputerActionResultClass,
        FileContentReadOutput, FileDirectoryResolveParams, FileMetadataInspectOutput,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileVersion {
    pub message_id: String,
    pub sha256: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileBinding {
    pub device_id: String,
    /// The original authorizing directory (the directory itself for a session root).
    pub directory_request_id: String,
    pub name: Option<String>,
    /// A child directory may acquire its own grant after listing.
    grant: Option<String>,
    pub listing: Option<String>,
    pub version: Option<FileVersion>,
    pub created: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CallBinding {
    device: String,
    directory: String,
    file: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    restore_files: Vec<String>,
    version: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct FileIdentity {
    directory: bool,
    device: String,
    root: String,
    name: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileHandles {
    #[serde(default)]
    pub(crate) changes: BTreeMap<String, crate::change_handles::ChangeBinding>,
    handles: BTreeMap<String, FileBinding>,
    directory_grants: BTreeMap<String, String>,
    /// Derived on decode. Listing a page should cost one lookup per leaf.
    #[serde(skip)]
    identities: BTreeMap<FileIdentity, String>,
    /// Directory and version actually selected before dispatch. A later approval
    /// or another file read must never re-interpret the original call.
    calls: BTreeMap<String, CallBinding>,
    /// Native selectors actually used by a separately approved Office read.
    office_sources: BTreeMap<String, Value>,
    /// The exact handles shown by each receipt still in history. This also
    /// prevents prior reads from re-enabling a version on observation replay.
    receipts: BTreeMap<String, Vec<String>>,
    /// Message IDs of `inspect_files` results invoked with an explicit
    /// `modified_after` / `modified_before` time filter so their `modified_at`
    /// timestamp is retained in the model view.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) time_filtered_receipts: BTreeSet<String>,
}

#[derive(PartialEq, Eq, Hash)]
pub(crate) struct TextReadKey {
    device: String,
    directory: String,
    path: String,
    position: ReadPosition,
}

#[derive(PartialEq, Eq, Hash)]
enum ReadPosition {
    Line(u64),
    Ranges(Vec<desk_agent_protocol::computer_use::TextLineRange>),
    Byte(u64),
    Search(String, bool, bool),
}

/// Group aliases for counting only. Authorization still resolves the original call.
pub(crate) fn text_read_key(
    session: &PersistedAgentSession,
    call: &ToolCall,
) -> Option<TextReadKey> {
    use desk_agent_protocol::computer_use::{TextReadSelection, validate_relative_path};
    let input: Value = serde_json::from_str(&call.arguments_json).ok()?;
    let handles = &session.ui_references.files.handles;
    let (binding, directory, path) = match (
        input["file"].as_str(),
        input["directory"].as_str(),
        input["relative_path"].as_str(),
    ) {
        (Some(file), None, None) if file.starts_with('f') => {
            let binding = handles.get(file)?;
            (
                binding,
                &binding.directory_request_id,
                binding.name.as_ref()?.clone(),
            )
        }
        (None, Some(dir), Some(path)) if dir.starts_with('d') => {
            let binding = handles.get(dir)?;
            validate_relative_path(path).ok()?;
            (binding, binding.grant.as_ref()?, path.to_owned())
        }
        _ => return None,
    };
    let position = match crate::provider_preflight::text_file::read_window::model_selection(input)?
    {
        TextReadSelection::Whole | TextReadSelection::Bytes { start_byte: 0 } => {
            ReadPosition::Line(1)
        }
        TextReadSelection::Ranges { ranges } => ReadPosition::Ranges(ranges),
        TextReadSelection::Lines {
            start_line,
            max_lines: Some(limit),
        } => ReadPosition::Ranges(vec![desk_agent_protocol::computer_use::TextLineRange {
            start_line,
            end_line: start_line.saturating_add(limit - 1),
        }]),
        TextReadSelection::Lines { start_line, .. } => ReadPosition::Line(start_line),
        TextReadSelection::Bytes { start_byte } => ReadPosition::Byte(start_byte),
        TextReadSelection::Search {
            query,
            regex,
            case_sensitive,
            ..
        } => ReadPosition::Search(query, regex, case_sensitive),
    };
    Some(TextReadKey {
        device: binding.device_id.clone(),
        directory: directory.clone(),
        path,
        position,
    })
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

impl FileHandles {
    pub(crate) fn rebuild_index(&mut self) {
        self.identities = self
            .handles
            .iter()
            .map(|(alias, b)| {
                (
                    FileIdentity {
                        directory: alias.starts_with('d'),
                        device: b.device_id.clone(),
                        root: b.directory_request_id.clone(),
                        name: b.name.clone(),
                    },
                    alias.clone(),
                )
            })
            .collect();
    }

    pub(crate) fn has_directory_grant_alias(&self, alias: &str) -> bool {
        self.directory_grants.values().any(|id| id == alias)
    }

    pub(crate) fn has_file_alias(&self, alias: &str) -> bool {
        self.handles.contains_key(alias) && alias.starts_with('f')
    }

    pub(crate) fn retain_messages(&mut self, present: &BTreeSet<String>) -> bool {
        let before = self.receipts.len();
        self.receipts.retain(|id, _| present.contains(id));
        if before == self.receipts.len() {
            return false;
        }
        for b in self.handles.values_mut() {
            b.listing.take_if(|id| !present.contains(id));
            b.created.take_if(|id| !present.contains(id));
            b.version.take_if(|v| !present.contains(&v.message_id));
        }
        true
    }

    /// Retire file-call bindings only when their owning messages are actively
    /// archived to cold storage, never during regular hot-row saves.
    pub(crate) fn retire_archived_calls(
        &mut self,
        retired_call_ids: &BTreeSet<String>,
        hot_call_ids: &BTreeSet<String>,
    ) -> bool {
        let before = self.calls.len() + self.office_sources.len();
        self.calls
            .retain(|id, _| !retired_call_ids.contains(id) || hot_call_ids.contains(id));
        self.office_sources
            .retain(|id, _| !retired_call_ids.contains(id) || hot_call_ids.contains(id));
        before != self.calls.len() + self.office_sources.len()
    }

    pub(crate) fn directory_for_call(&self, call_id: &str, device_id: &str) -> Option<&str> {
        self.calls
            .get(call_id)
            .filter(|binding| binding.device == device_id)
            .map(|binding| binding.directory.as_str())
    }
}

pub(crate) fn record<'a>(
    session: &'a PersistedAgentSession,
    device: &str,
    id: &str,
    now: u64,
) -> Result<&'a DirectoryConsent, AgentError> {
    let denied = || invalid("Directory approval is unavailable. Request the directory again.");
    let subject = session
        .file_scope_subject(&session.actor_id, device, &session.conversation_id)
        .map_err(|_| denied())?;
    session
        .file_scope
        .approved_directory(&subject, session.file_scope.revision(), id, now)
        .map_err(|_| denied())?;
    session
        .file_scope
        .records()
        .iter()
        .find(|r| r.proposal.request_id == id)
        .ok_or_else(denied)
}

fn binding<'a>(
    session: &'a PersistedAgentSession,
    alias: &str,
    device: &str,
    prefix: char,
) -> Result<&'a FileBinding, AgentError> {
    if !alias.starts_with(prefix) {
        return Err(invalid(if prefix == 'f' {
            "Use a file handle from file_list in the file field."
        } else {
            "Use a directory handle in the directory field."
        }));
    }
    let b = session
        .ui_references
        .files
        .handles
        .get(alias)
        .ok_or_else(|| invalid("Handle unavailable. Inspect the approved directory again."))?;
    if b.device_id != device {
        return Err(invalid(
            "The handle belongs to another device. Select its device.",
        ));
    }
    Ok(b)
}

pub(crate) fn file<'a>(
    session: &'a PersistedAgentSession,
    alias: &str,
    device: &str,
    now: u64,
) -> Result<&'a FileBinding, AgentError> {
    let b = binding(session, alias, device, 'f')?;
    record(session, device, &b.directory_request_id, now)?;
    Ok(b)
}

pub(crate) fn directory_request_id<'a>(
    session: &'a PersistedAgentSession,
    alias: &str,
    device: &str,
    now: u64,
) -> Result<&'a str, AgentError> {
    let b = binding(session, alias, device, 'd')?;
    let grant = b.grant.as_deref().ok_or_else(|| {
        invalid(&format!(
            "First use directory_request with directory set to {alias}."
        ))
    })?;
    record(session, device, grant, now)?;
    Ok(grant)
}

pub fn child_directory(
    session: &PersistedAgentSession,
    alias: &str,
    device: &str,
    now: u64,
) -> Result<FileDirectoryResolveParams, AgentError> {
    let b = binding(session, alias, device, 'd')?;
    let parent = record(session, device, &b.directory_request_id, now)?;
    let unavailable =
        || invalid("The directory listing is unavailable. Inspect the approved parent again.");
    let listing = b
        .listing
        .as_ref()
        .and_then(|id| session.conversation.iter().find(|m| m.message_id == *id))
        .ok_or_else(unavailable)?;
    let envelope = listing
        .trusted_tool_result()
        .data_envelope
        .as_ref()
        .ok_or_else(unavailable)?;
    if crate::model_egress::envelope_expires_by(envelope, now) {
        return Err(unavailable());
    }
    crate::result_model_ids::require_model_source(session, envelope)?;
    let name = b
        .name
        .clone()
        .ok_or_else(|| invalid("Select a child directory from file_list."))?;
    Ok(FileDirectoryResolveParams::Child {
        parent: parent.proposal.directory.clone(),
        parent_path: parent.proposal.canonical_path.clone(),
        name,
    })
}

pub(crate) fn file_tool(tool: &str) -> bool {
    matches!(
        tool,
        crate::tool_names::FILE_LIST
            | crate::tool_names::FILE_SEARCH_TEXT
            | crate::tool_names::FILE_READ_TEXT
            | crate::tool_names::SKILL_MATERIALIZE_BUNDLE
            | crate::tool_names::FILE_UPDATE_TEXT
            | crate::tool_names::FILE_DELETE_TEXT
            | crate::tool_names::FILE_RESTORE_CHANGES
    ) || creation_tool(tool)
}

pub(crate) fn creation_tool(tool: &str) -> bool {
    crate::provider_preflight::ArtifactCallPreflight::needs_directory(tool)
        || crate::document_model_ids::copy_tool(tool)
}

/// The Office selectors frozen when this call was first prepared.
pub(crate) fn recorded_sources<'a>(
    session: &'a PersistedAgentSession,
    call_id: &str,
) -> Option<&'a Value> {
    session.ui_references.files.office_sources.get(call_id)
}

/// Save the normalized directory and version selected by the issuing call.
pub(crate) fn remember_call(
    session: &mut PersistedAgentSession,
    original: &ToolCall,
    resolved: &ToolCall,
) {
    let office = crate::provider_preflight::text_file::selection::supports(&original.name);
    if !file_tool(&original.name) && !office && original.name != crate::tool_names::COMMAND_RUN {
        return;
    }
    let (Ok(args), Ok(native)) = (
        serde_json::from_str::<Value>(&original.arguments_json),
        serde_json::from_str::<Value>(&resolved.arguments_json),
    ) else {
        return;
    };
    if office {
        let sources = ["source", "sources"]
            .into_iter()
            .filter_map(|field| native.get(field).map(|v| (field.to_owned(), v.clone())))
            .collect::<serde_json::Map<_, _>>();
        if !sources.is_empty() {
            session
                .ui_references
                .files
                .office_sources
                .entry(original.id.clone())
                .or_insert(Value::Object(sources));
        }
    }
    let Some(device) = native
        .get("target_ref")
        .and_then(Value::as_str)
        .map(|r| {
            session
                .agent_request_device(r)
                .map(|t| t.device_id.as_str())
        })
        .unwrap_or(Some(session.device_id.as_str()))
    else {
        return;
    };
    let handle = args["file"]
        .as_str()
        .and_then(|id| session.ui_references.files.handles.get_key_value(id));
    let directory = native["directory_request_id"]
        .as_str()
        .or_else(|| {
            native
                .pointer("/output/directory_request_id")
                .and_then(Value::as_str)
        })
        .or_else(|| handle.map(|(_, b)| b.directory_request_id.as_str()))
        .or_else(|| {
            let parent = native.pointer("/output/destination_parent")?;
            let mut matches = session.file_scope.records().iter().filter(|r| {
                r.device_id == device && serde_json::json!(r.proposal.directory) == *parent
            });
            let first = matches.next()?;
            matches
                .next()
                .is_none()
                .then_some(first.proposal.request_id.as_str())
        });
    let directory = match directory {
        Some(id) => id,
        None if matches!(
            original.name.as_str(),
            crate::tool_names::COMMAND_RUN | crate::tool_names::FILE_RESTORE_CHANGES
        ) =>
        {
            ""
        }
        None => return,
    };
    let mut restore_files = Vec::new();
    if original.name == crate::tool_names::FILE_RESTORE_CHANGES
        && let Some(review) = crate::provider_preflight::text_file::review_restore_input(Some(
            &resolved.arguments_json,
        ))
    {
        for entry in review.entries {
            if let desk_agent_protocol::exec::ExecSnapshotRoot::Grant {
                directory_request_id,
                ..
            } = &entry.root
                && let Some(alias) = session.ui_references.file_alias_for_entry(
                    device,
                    directory_request_id,
                    &entry.rel_path,
                )
            {
                restore_files.push(alias.to_owned());
            }
        }
    }
    let call = CallBinding {
        device: device.to_owned(),
        directory: directory.to_owned(),
        file: handle.map(|(id, _)| id.clone()),
        restore_files,
        version: native["version_message_id"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| handle.and_then(|(_, b)| b.version.as_ref().map(|v| v.message_id.clone()))),
    };
    session
        .ui_references
        .files
        .calls
        .entry(original.id.clone())
        .or_insert(call);
}

impl UiReferenceState {
    fn ensure_handle(
        &mut self,
        directory: bool,
        device: &str,
        root: &str,
        name: Option<&str>,
    ) -> Result<String, AgentError> {
        let key = FileIdentity {
            directory,
            device: device.into(),
            root: root.into(),
            name: name.map(str::to_owned),
        };
        if let Some(alias) = self.files.identities.get(&key) {
            return Ok(alias.clone());
        }
        let alias = self.next_alias(if directory { "d" } else { "f" })?;
        self.files.identities.insert(key, alias.clone());
        self.files.handles.insert(
            alias.clone(),
            FileBinding {
                device_id: device.into(),
                directory_request_id: root.into(),
                name: name.map(str::to_owned),
                ..Default::default()
            },
        );
        Ok(alias)
    }

    pub(crate) fn directory_alias_for_request(&self, request: &str) -> Option<&str> {
        self.files.directory_grants.get(request).map(String::as_str)
    }

    pub(crate) fn directory_for_file_alias(&self, alias: &str, device: &str) -> Option<&str> {
        self.files
            .handles
            .get(alias)
            .filter(|b| alias.starts_with('f') && b.device_id == device)
            .map(|b| b.directory_request_id.as_str())
    }

    pub(crate) fn directory_for_directory_alias(&self, alias: &str, device: &str) -> Option<&str> {
        self.files
            .handles
            .get(alias)
            .filter(|b| alias.starts_with('d') && b.device_id == device)
            .and_then(|b| b.grant.as_deref())
    }

    pub(crate) fn change_for_receipt(
        &self,
        message: &str,
    ) -> Option<(&str, &crate::change_handles::ChangeBinding)> {
        self.files.receipts.get(message)?.iter().find_map(|alias| {
            self.files
                .changes
                .get(alias)
                .map(|record| (alias.as_str(), record))
        })
    }

    pub(crate) fn invalidate_restored_files(
        &mut self,
        device: &str,
        results: &[desk_agent_protocol::exec::RestoreChangeResult],
    ) {
        use desk_agent_protocol::exec::{CommandChangeRestoreOutcome, ExecSnapshotRoot};
        for result in results {
            let ExecSnapshotRoot::Grant {
                directory_request_id,
                ..
            } = &result.root
            else {
                continue;
            };
            if matches!(
                result.outcome,
                CommandChangeRestoreOutcome::Restored | CommandChangeRestoreOutcome::OutcomeUnknown
            ) && let Some(alias) = self
                .file_alias_for_entry(device, directory_request_id, &result.rel_path)
                .map(str::to_owned)
                && let Some(binding) = self.files.handles.get_mut(&alias)
            {
                binding.created = None;
                binding.version = None;
            }
        }
    }

    pub(crate) fn file_alias_for_entry(
        &self,
        device: &str,
        directory: &str,
        name: &str,
    ) -> Option<&str> {
        self.files
            .identities
            .get(&FileIdentity {
                directory: false,
                device: device.into(),
                root: directory.into(),
                name: Some(name.into()),
            })
            .map(String::as_str)
    }

    pub(crate) fn file_alias_for_message(&self, message: &str, name: Option<&str>) -> Option<&str> {
        let aliases = self.files.receipts.get(message)?;
        let mut files = aliases.iter().filter(|id| {
            id.starts_with('f')
                && name.is_none_or(|name| self.files.handles[*id].name.as_deref() == Some(name))
        });
        let first = files.next()?;
        files.next().is_none().then_some(first.as_str())
    }

    pub(crate) fn directory_alias_for_message(&self, message: &str) -> Option<&str> {
        self.files
            .receipts
            .get(message)?
            .iter()
            .find(|id| id.starts_with('d'))
            .map(String::as_str)
    }

    pub fn observe_file_directories(
        &mut self,
        scope: &SessionFileScope,
    ) -> Result<bool, AgentError> {
        let mut changed = false;
        for record in scope.records() {
            let request = &record.proposal.request_id;
            let alias = if let Some(existing) = self.files.directory_grants.get(request) {
                existing.clone()
            } else {
                let alias = if let Some(child) = &record.proposal.source_directory_handle {
                    if !self.files.handles.contains_key(child) {
                        continue;
                    }
                    child.clone()
                } else {
                    self.ensure_handle(true, &record.device_id, request, None)?
                };
                self.files
                    .directory_grants
                    .insert(request.clone(), alias.clone());
                changed = true;
                alias
            };
            let b = self.files.handles.get_mut(&alias).unwrap();
            if b.grant.is_none()
                || (record.state == crate::file_scope::DirectoryConsentState::Approved
                    && b.grant.as_ref() != Some(request)
                    && !scope.records().iter().any(|other| {
                        Some(&other.proposal.request_id) == b.grant.as_ref()
                            && other.state == crate::file_scope::DirectoryConsentState::Approved
                    }))
            {
                changed = true;
                b.grant = Some(request.clone());
            }
        }
        Ok(changed)
    }

    pub(crate) fn observe_file_history(
        &mut self,
        history: &[ChatMessage],
        scope: &SessionFileScope,
    ) -> Result<bool, AgentError> {
        self.observe_file_history_with_archive(history, scope, false)
    }

    pub(crate) fn observe_file_history_with_archive(
        &mut self,
        history: &[ChatMessage],
        scope: &SessionFileScope,
        has_archived_messages: bool,
    ) -> Result<bool, AgentError> {
        let mut changed = self.observe_file_directories(scope)?;
        if self.files.calls.is_empty() && self.files.office_sources.is_empty() {
            return Ok(changed);
        }
        let registry = crate::ai_agent::ai_agent_provider_registry_ref();
        for message in history
            .iter()
            .filter(|m| matches!(m.role, ChatRole::Tool | ChatRole::UntrustedOutput))
        {
            if self.files.receipts.contains_key(&message.message_id) {
                continue;
            }
            let Some(call_id) = message.tool_call_id.as_deref() else {
                continue;
            };
            let Some(call) = self.files.calls.get(call_id).cloned() else {
                continue;
            };
            let Some(issuer) =
                crate::result_model_ids::verified_call(history, message, 0, registry)
            else {
                continue;
            };
            let source = message.trusted_tool_result();
            let Some(envelope) = &source.data_envelope else {
                continue;
            };
            if envelope.provenance.source_object_id.as_deref()
                != Some(&format!("{}:{call_id}", call.device))
                || envelope.content.size_bytes() != source.text.len() as u64
            {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(&source.text) else {
                continue;
            };
            let mut aliases = self.observe_file_result(
                issuer,
                &call,
                &message.message_id,
                &value,
                history,
                scope,
            )?;
            if let Some(alias) = self.observe_change(
                issuer,
                &call.device,
                &call.directory,
                message,
                &value,
                scope,
            )? {
                aliases.push(alias);
            }
            self.files
                .receipts
                .insert(message.message_id.clone(), aliases);
            changed = true;
        }
        if has_archived_messages {
            // Cold archival retires call bindings explicitly via
            // `retire_archived_calls`; never drop cold-linked handles here.
            return Ok(changed);
        }
        let calls: BTreeSet<_> = history
            .iter()
            .flat_map(|m| &m.tool_calls)
            .map(|c| c.id.as_str())
            .collect();
        let before = self.files.calls.len();
        self.files.calls.retain(|id, _| calls.contains(id.as_str()));
        changed |= before != self.files.calls.len();
        let before = self.files.office_sources.len();
        self.files
            .office_sources
            .retain(|id, _| calls.contains(id.as_str()));
        Ok(changed || before != self.files.office_sources.len())
    }

    fn observe_file_result(
        &mut self,
        issuer: &crate::chat::ToolCallRef,
        call: &CallBinding,
        message: &str,
        value: &Value,
        history: &[ChatMessage],
        scope: &SessionFileScope,
    ) -> Result<Vec<String>, AgentError> {
        let (tool, call_id) = (issuer.name.as_str(), issuer.id.as_str());
        if tool == crate::tool_names::FILE_LIST {
            let Some(list) = value
                .pointer("/ReadContext/FileMetadataInspect")
                .and_then(|v| serde_json::from_value::<FileMetadataInspectOutput>(v.clone()).ok())
            else {
                return Ok(Vec::new());
            };
            let [root] = list.entries.as_slice() else {
                return Ok(Vec::new());
            };
            if !scope.records().iter().any(|r| {
                r.device_id == call.device
                    && r.proposal.request_id == call.directory
                    && r.proposal.directory == root.object_ref
            }) {
                return Ok(Vec::new());
            }
            let mut ids = self
                .directory_alias_for_request(&call.directory)
                .map(str::to_owned)
                .into_iter()
                .collect::<Vec<_>>();
            for item in list.directory_entries {
                let Some(name) = item.exact_name.as_deref() else {
                    continue;
                };
                if !item.is_directory && item.object_ref.is_none() {
                    continue;
                }
                let id = self.ensure_handle(
                    item.is_directory,
                    &call.device,
                    &call.directory,
                    Some(name),
                )?;
                self.files.handles.get_mut(&id).unwrap().listing = Some(message.into());
                ids.push(id);
            }
            if let Ok(args) = serde_json::from_str::<Value>(&issuer.arguments_json)
                && (args.get("modified_after").is_some_and(|v| !v.is_null())
                    || args.get("modified_before").is_some_and(|v| !v.is_null()))
            {
                self.files.time_filtered_receipts.insert(message.into());
            }
            return Ok(ids);
        }
        if tool == crate::tool_names::FILE_SEARCH_TEXT {
            let Some(search) = value
                .pointer("/ReadContext/FileContentSearch")
                .and_then(|v| {
                    serde_json::from_value::<
                        desk_agent_protocol::computer_use::FileContentSearchOutput,
                    >(v.clone())
                    .ok()
                })
            else {
                return Ok(Vec::new());
            };
            if !scope.records().iter().any(|r| {
                r.device_id == call.device
                    && r.proposal.request_id == call.directory
                    && r.proposal.directory.snapshot_id == search.directory_snapshot_id
            }) {
                return Ok(Vec::new());
            }
            return Ok(self
                .directory_alias_for_request(&call.directory)
                .map(str::to_owned)
                .into_iter()
                .collect());
        }
        if tool == crate::tool_names::FILE_READ_TEXT {
            let Some(read) = value
                .pointer("/ReadContext/FileContentRead")
                .and_then(|v| serde_json::from_value::<FileContentReadOutput>(v.clone()).ok())
            else {
                return Ok(Vec::new());
            };
            if VerifiedTextFile::from_read(call_id, &read).is_err() {
                return Ok(Vec::new());
            }
            let id = if let Some(id) = &call.file {
                let Some(b) = self.files.handles.get(id) else {
                    return Ok(Vec::new());
                };
                let name_matches = b.name.as_deref().is_some_and(|stored_name| {
                    stored_name == read.display_name
                        || stored_name.rsplit('/').next() == Some(read.display_name.as_str())
                });
                let rel_matches = read
                    .relative_path
                    .as_ref()
                    .is_none_or(|rel| b.name.as_deref() == Some(rel.as_str()));
                if !name_matches || !rel_matches {
                    return Ok(Vec::new());
                }
                id.clone()
            } else {
                if !scope
                    .records()
                    .iter()
                    .any(|r| r.device_id == call.device && r.proposal.request_id == call.directory)
                {
                    return Ok(Vec::new());
                }
                let rel_path = read.relative_path.as_deref().unwrap_or(&read.display_name);
                if desk_agent_protocol::computer_use::validate_relative_path(rel_path).is_err() {
                    return Ok(Vec::new());
                }
                self.ensure_handle(false, &call.device, &call.directory, Some(rel_path))?
            };
            let b = self.files.handles.get_mut(&id).expect("registered file");
            if let Some(created) = &b.created {
                let same_content = match &b.version {
                    Some(previous) => previous.sha256 == read.sha256,
                    None => history
                        .iter()
                        .find(|m| m.message_id == *created)
                        .and_then(|m| serde_json::from_str(&m.trusted_tool_result().text).ok())
                        .as_ref()
                        .and_then(crate::result_model_ids::artifact)
                        .is_some_and(|a| a.digest_sha256 == read.sha256),
                };
                if !same_content {
                    b.created = None;
                }
            }
            b.version = Some(FileVersion {
                message_id: message.into(),
                sha256: read.sha256,
            });
            return Ok(vec![id]);
        }
        let Ok(completion) = serde_json::from_value::<ComputerActionCompleted>(value.clone())
        else {
            return Ok(Vec::new());
        };
        if matches!(
            tool,
            crate::tool_names::FILE_UPDATE_TEXT | crate::tool_names::FILE_DELETE_TEXT
        ) {
            let id = call.file.clone().or_else(|| {
                let Some(ComputerActionOutput::TextFileMutation(m)) = &completion.output else {
                    return None;
                };
                self.files
                    .handles
                    .iter()
                    .find(|(id, b)| {
                        id.starts_with('f')
                            && b.device_id == call.device
                            && b.directory_request_id == call.directory
                            && b.name.as_deref() == Some(&m.original_file_name)
                    })
                    .map(|(id, _)| id.clone())
            });
            let Some(id) = id else { return Ok(Vec::new()) };
            let b = self.files.handles.get_mut(&id).unwrap();
            match completion.result {
                ComputerActionResultClass::Verified
                | ComputerActionResultClass::OutcomeUnknown
                | ComputerActionResultClass::ChangedButUnverified
                | ComputerActionResultClass::PartiallyApplied => {
                    b.created = None;
                    b.version = crate::result_model_ids::completed_artifact(completion)
                        .filter(|a| VerifiedTextFile::from_artifact(call_id, a).is_ok())
                        .map(|a| FileVersion {
                            message_id: message.into(),
                            sha256: a.digest_sha256,
                        });
                }
                ComputerActionResultClass::VersionConflict
                    if b.version.as_ref().map(|v| &v.message_id) == call.version.as_ref() =>
                {
                    b.version = None;
                    b.created = None;
                }
                _ => {}
            }
            return Ok(vec![id]);
        }
        if tool == crate::tool_names::SKILL_MATERIALIZE_BUNDLE
            && completion.result == ComputerActionResultClass::Verified
            && let Some(ComputerActionOutput::SkillBundleMaterialized(output)) = &completion.output
            && output.validate().is_ok()
        {
            let id = self.ensure_handle(
                true,
                &call.device,
                &call.directory,
                Some(&output.subdirectory_name),
            )?;
            self.files.handles.get_mut(&id).unwrap().listing = Some(message.into());
            return Ok(vec![id]);
        }
        if creation_tool(tool)
            && let Some(a) = crate::result_model_ids::created_artifact(tool, completion)
        {
            let id =
                self.ensure_handle(false, &call.device, &call.directory, Some(&a.file_name))?;
            let b = self.files.handles.get_mut(&id).unwrap();
            b.created = Some(message.into());
            b.version = VerifiedTextFile::from_artifact(call_id, &a)
                .ok()
                .map(|_| FileVersion {
                    message_id: message.into(),
                    sha256: a.digest_sha256,
                });
            return Ok(vec![id]);
        }
        Ok(Vec::new())
    }
}

impl UiReferenceState {
    pub(crate) fn number_file_evidence(&mut self, pairs: &[(String, String)]) {
        for (number, original) in pairs {
            if let Some(aliases) = self.files.receipts.get(original).cloned() {
                self.files.receipts.insert(number.clone(), aliases);
            }
        }
    }

    pub(crate) fn unknown_file_outcome(&mut self, call: &str) {
        let Some(call) = self.files.calls.get_mut(call) else {
            return;
        };
        for file in call.file.iter().chain(call.restore_files.iter()) {
            if let Some(binding) = self.files.handles.get_mut(file) {
                binding.version = None;
                binding.created = None;
            }
        }
        // A replayed unknown receipt must not invalidate later successful reads.
        call.file = None;
        call.restore_files.clear();
    }
    pub(crate) fn file_devices(&self, input: &Value, devices: &mut Vec<BTreeSet<String>>) {
        if let Some(change) = input["change"]
            .as_str()
            .and_then(|id| self.files.changes.get(id))
        {
            devices.push(BTreeSet::from([change.device_id.clone()]));
        }
        let mut include = |value: &Value| {
            if let Some(b) = value.as_str().and_then(|id| self.files.handles.get(id)) {
                devices.push(BTreeSet::from([b.device_id.clone()]));
            }
        };
        for path in [
            "/file",
            "/directory",
            "/source/file",
            "/attachment/file",
            "/output/directory",
        ] {
            if let Some(value) = input.pointer(path) {
                include(value);
            }
        }
        for field in ["files", "overwrite"] {
            if let Some(items) = input[field].as_array() {
                for item in items {
                    include(item.get("directory").unwrap_or(item));
                }
            }
        }
        if let Some(sources) = input["sources"].as_array() {
            for source in sources {
                include(&source["file"]);
            }
        }
        if let Some(items) = input["items"].as_array() {
            for item in items {
                self.file_devices(&item["exact_input"], devices);
            }
        }
    }
}

mod projection;
pub(crate) mod search_view;

#[cfg(test)]
pub(crate) mod tests;
