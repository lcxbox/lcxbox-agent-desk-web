//! Model file selections and deterministic defaults; never an authorization.

use crate::{
    chat::{ToolCall, ToolCallRef, ToolSpec},
    session::PersistedAgentSession,
};
use desk_agent_protocol::{AgentError, AgentErrorKind, computer_use::ObjectRef};
#[cfg(test)]
use desk_agent_protocol::{
    OperationOutput, ReadContextOutput,
    computer_use::{FileMetadataInspectOutput, ObjectKind},
};
use serde_json::{Value, json};

pub fn is_directory_tree_read(tool: &str) -> bool {
    matches!(
        tool,
        crate::tool_names::INSPECT_FILES
            | crate::tool_names::SEARCH_TEXT_FILES
            | crate::tool_names::READ_TEXT_FILE
    )
}

pub fn is_read(tool: &str) -> bool {
    is_directory_tree_read(tool)
        || (crate::provider_preflight::text_file::selection::supports(tool)
            && tool != crate::tool_names::CONVERT_DOCUMENT)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryReadAuthority {
    pub directory_request_id: String,
    pub file_scope_revision: u64,
    pub consent_source: desk_agent_protocol::capability_grant::DirectoryConsentAuthority,
}

fn directory_revoked_error() -> AgentError {
    AgentError {
        kind: AgentErrorKind::PermissionDenied,
        message: "The conversation directory for this read was revoked or expired. Request directory consent again before reading.".to_string(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

fn invalid(message: impl Into<String>) -> AgentError {
    AgentError {
        kind: AgentErrorKind::InvalidInput,
        message: message.into(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

/// Assign the canonical source kind after the selected message has been verified.
pub(crate) fn restore_sources(
    tool: &str,
    value: &mut Value,
    results: &[(ToolCallRef, Value)],
) -> Result<(), AgentError> {
    if !crate::provider_preflight::text_file::selection::supports(tool) {
        return Ok(());
    }
    fn restore(source: &mut Value, results: &[(ToolCallRef, Value)]) -> Result<(), AgentError> {
        let fields = source
            .as_object_mut()
            .ok_or_else(|| invalid("Select an Office file handle."))?;
        let id = fields
            .get("file_result_call_id")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("Select an Office file handle."))?;
        let (call, _) = results
            .iter()
            .find(|(call, _)| call.id == id)
            .ok_or_else(|| invalid("Refresh the source by listing its directory."))?;
        let listed = call.name == crate::tool_names::INSPECT_FILES;
        if fields.len() != if listed { 2 } else { 1 }
            || listed != fields.get("entry_name").is_some_and(Value::is_string)
        {
            return Err(invalid(
                "Select the file handle returned by a verified directory listing or creation.",
            ));
        }
        fields.insert(
            "kind".into(),
            json!(if listed {
                "directory_entry"
            } else {
                "artifact_result"
            }),
        );
        Ok(())
    }
    if let Some(source) = value.get_mut("source") {
        restore(source, results)?;
    }
    if let Some(sources) = value.get_mut("sources").and_then(Value::as_array_mut) {
        for source in sources {
            restore(source, results)?;
        }
    }
    Ok(())
}

pub(crate) fn project_arguments(tool: &str, value: &mut Value) {
    if !crate::provider_preflight::text_file::selection::supports(tool) {
        return;
    }
    if let Some(source) = value.get_mut("source").and_then(Value::as_object_mut) {
        source.remove("kind");
    }
    if let Some(sources) = value.get_mut("sources").and_then(Value::as_array_mut) {
        for source in sources {
            if let Some(source) = source.as_object_mut() {
                source.remove("kind");
            }
        }
    }
}

pub(crate) fn project_handles(
    tool: &str,
    value: &mut Value,
    refs: Option<&crate::ui_references::UiReferenceState>,
) {
    use crate::provider_preflight::text_file::{TextMutationPreflight, selection};
    if tool == "prepare_gmail_draft" {
        if let Some(attachment) = value.get_mut("attachment").and_then(Value::as_object_mut)
            && let Some(id) = attachment.remove("source_message_id")
        {
            attachment.remove("artifact");
            attachment.insert(
                "file".into(),
                json!(
                    id.as_str()
                        .and_then(|id| refs?.file_alias_for_message(id, None))
                ),
            );
        }
        return;
    }
    if !uses_handles(tool) {
        return;
    }
    fn project_file(value: &mut Value, refs: Option<&crate::ui_references::UiReferenceState>) {
        let Some(fields) = value.as_object_mut() else {
            return;
        };
        let Some(key) = fields
            .remove("file_result_call_id")
            .or_else(|| fields.remove("file_version_id"))
        else {
            return;
        };
        let name = fields.remove("entry_name");
        let alias = key
            .as_str()
            .and_then(|id| refs?.file_alias_for_message(id, name.as_ref().and_then(Value::as_str)));
        fields.insert("file".into(), json!(alias));
    }
    fn directory(value: &mut Value, refs: Option<&crate::ui_references::UiReferenceState>) {
        let Some(fields) = value.as_object_mut() else {
            return;
        };
        if let Some(id) = fields.remove("directory_request_id")
            && !id.is_null()
        {
            fields.insert(
                "directory".into(),
                json!(
                    id.as_str()
                        .and_then(|id| refs?.directory_alias_for_request(id))
                ),
            );
        }
    }
    if tool == crate::provider_preflight::text_file::RESTORE_CHANGES_TOOL {
        crate::provider_preflight::text_file::project_restore_input(value);
        return;
    }
    if tool == crate::tool_names::READ_TEXT_FILE {
        let has_dir_or_rel = value.get("directory_request_id").is_some()
            || value.get("directory").is_some()
            || value.get("relative_path").is_some();
        let has_file = value.get("file_result_call_id").is_some()
            || value.get("file_version_id").is_some()
            || value.get("file").is_some();
        if has_dir_or_rel && !has_file {
            directory(value, refs);
            if let Some(fields) = value.as_object_mut() {
                fields.remove("version_message_id");
            }
        } else {
            project_file(value, refs);
            if let Some(fields) = value.as_object_mut() {
                fields.remove("directory_request_id");
                fields.remove("version_message_id");
            }
        }
    } else if TextMutationPreflight::selects_directory(tool) {
        project_file(value, refs);
        if let Some(fields) = value.as_object_mut() {
            fields.remove("directory_request_id");
            fields.remove("version_message_id");
        }
    } else {
        directory(value, refs);
    }
    if selection::supports(tool) {
        if let Some(s) = value.get_mut("source") {
            project_file(s, refs);
        }
        if let Some(sources) = value.get_mut("sources").and_then(Value::as_array_mut) {
            for s in sources {
                project_file(s, refs);
            }
        }
    }
    if crate::document_model_ids::copy_tool(tool)
        && let Some(out) = value.get_mut("output")
    {
        directory(out, refs);
    }
}

pub(crate) fn file_schema() -> Value {
    json!({"type":"string","pattern":"^f[1-9][0-9]*$","description":"File handle from this conversation."})
}

pub(crate) fn directory_schema() -> Value {
    json!({"type":"string","pattern":"^d[1-9][0-9]*$","description":"Approved conversation directory handle."})
}

pub(crate) fn project_tool(tool: &mut ToolSpec) {
    use crate::provider_preflight::text_file::{TextMutationPreflight, selection};
    let schema = &mut tool.parameters_schema;
    if selection::supports(&tool.name) {
        let multiple = selection::multiple(&tool.name);
        let field = if multiple { "sources" } else { "source" };
        let source = json!({"type":"object","properties":{"file":file_schema()},"required":["file"],"additionalProperties":false});
        schema["properties"][field] = if multiple {
            json!({"type":"array","minItems":1,"maxItems":8,"items":source})
        } else {
            source
        };
        require(schema, field);
    }
    let read = tool.name == crate::tool_names::READ_TEXT_FILE;
    let mutation = TextMutationPreflight::selects_directory(&tool.name);
    if read || mutation {
        for key in [
            "file_result_call_id",
            "file_version_id",
            "entry_name",
            "expected_sha256",
            "directory_request_id",
            "version_message_id",
        ] {
            if let Some(fields) = schema.get_mut("properties").and_then(Value::as_object_mut) {
                fields.remove(key);
            }
            if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
                required.retain(|value| value != key);
            }
        }
        schema["properties"]["file"] = file_schema();
        if read {
            schema["properties"]["directory"] = directory_schema();
        } else {
            require(schema, "file");
        }
    }
    if tool.name == crate::tool_names::INSPECT_FILES
        || tool.name == crate::tool_names::SEARCH_TEXT_FILES
        || crate::provider_preflight::ArtifactCallPreflight::supports(&tool.name)
    {
        if let Some(fields) = schema["properties"].as_object_mut() {
            fields.remove("directory_request_id");
            fields.insert("directory".into(), directory_schema());
        }
        if matches!(
            tool.name.as_str(),
            crate::tool_names::INSPECT_FILES | crate::tool_names::SEARCH_TEXT_FILES
        ) {
            require(schema, "directory");
        }
    }
}

fn require(schema: &mut Value, key: &str) {
    if !schema["required"].is_array() {
        schema["required"] = json!([]);
    }
    let required = schema["required"].as_array_mut().unwrap();
    if !required.contains(&json!(key)) {
        required.push(json!(key));
    }
}

pub(crate) fn device_directory_id(
    session: &PersistedAgentSession,
    device_id: &str,
    reference: &ObjectRef,
    now: u64,
) -> Result<String, AgentError> {
    let subject = session
        .file_scope_subject(&session.actor_id, device_id, &session.conversation_id)
        .map_err(|_| invalid("The conversation directory is unavailable."))?;
    let mut ids = session.file_scope.records().iter().filter_map(|record| {
        session
            .file_scope
            .approved_directory(
                &subject,
                session.file_scope.revision(),
                &record.proposal.request_id,
                now,
            )
            .ok()
            .filter(|root| *root == reference)
            .map(|_| record.proposal.request_id.clone())
    });
    let id = ids.next().ok_or_else(|| invalid("The original conversation directory was revoked, changed or expired. Obtain directory approval again; no request was created."))?;
    Ok(id)
}

pub(crate) fn uses_handles(tool: &str) -> bool {
    tool == crate::provider_preflight::text_file::RESTORE_CHANGES_TOOL
        || tool == "prepare_gmail_draft"
        || is_read(tool)
        || crate::provider_preflight::ArtifactCallPreflight::supports(tool)
        || crate::provider_preflight::text_file::TextMutationPreflight::selects_directory(tool)
        || crate::document_model_ids::copy_tool(tool)
}

/// Translate model handles into the original receipt selectors before canonicalization.
pub(crate) fn expand_handles(
    tool: &str,
    value: &mut Value,
    session: &PersistedAgentSession,
    device: &str,
    call_id: &str,
    now: u64,
) -> Result<(), AgentError> {
    use crate::provider_preflight::text_file::{TextMutationPreflight, selection};
    if session.surface != crate::session::AgentSessionSurface::AiAgent {
        return Ok(());
    }
    if tool == "prepare_gmail_draft" {
        if let Some(attachment) = value.get_mut("attachment").and_then(Value::as_object_mut) {
            let alias = attachment
                .remove("file")
                .filter(|v| !v.is_null())
                .ok_or_else(|| {
                    crate::result_candidates::format_field_error(
                        session,
                        Some(device),
                        "attachment.file",
                        "Choose a verified creation using attachment.file.",
                        crate::result_candidates::CandidateScope::CreatedFile,
                        now,
                    )
                })?;
            if ["artifact", "artifact_result_id", "source_message_id"]
                .iter()
                .any(|k| attachment.contains_key(*k))
            {
                return Err(invalid("Choose the creation using only its file handle."));
            }
            let binding =
                crate::file_handles::file(session, alias.as_str().unwrap_or(""), device, now)
                    .map_err(|err| {
                        crate::result_candidates::format_field_error(
                            session,
                            Some(device),
                            "attachment.file",
                            &err.message,
                            crate::result_candidates::CandidateScope::CreatedFile,
                            now,
                        )
                    })?;
            let id = binding.created.as_deref().ok_or_else(|| {
                crate::result_candidates::format_field_error(
                    session,
                    Some(device),
                    "attachment.file",
                    "This file has no current verified creation receipt.",
                    crate::result_candidates::CandidateScope::CreatedFile,
                    now,
                )
            })?;
            let (_, artifact) =
                crate::result_model_ids::created_source(session, device, id, now, true)?;
            attachment.insert("artifact".into(), json!(artifact));
            attachment.insert("source_message_id".into(), json!(id));
        }
        return Ok(());
    }
    if tool == crate::provider_preflight::text_file::RESTORE_CHANGES_TOOL {
        return crate::provider_preflight::text_file::freeze_restore_input(
            session, device, value, now,
        );
    }
    let mutation = TextMutationPreflight::selects_directory(tool);
    let read = tool == crate::tool_names::READ_TEXT_FILE;
    let list = tool == crate::tool_names::INSPECT_FILES;
    let search = tool == crate::tool_names::SEARCH_TEXT_FILES;
    let creates = crate::provider_preflight::ArtifactCallPreflight::supports(tool);
    let office = selection::supports(tool);
    let copy = crate::document_model_ids::copy_tool(tool);
    if !(read || mutation || list || search || creates || office || copy) {
        return Ok(());
    }
    let fields = value
        .as_object_mut()
        .ok_or_else(|| invalid("File input must be an object."))?;
    for field in [
        "file_result_call_id",
        "file_version_id",
        "directory_request_id",
        "entry_name",
        "file_sources",
        "expected_sha256",
        "version_message_id",
    ] {
        if fields.contains_key(field) {
            return Err(invalid("Use the observed file or directory handle."));
        }
    }
    let mut read_uses_directory = false;
    if let Some(alias) = fields.remove("directory").filter(|v| !v.is_null()) {
        if !(list || search || creates || read) {
            return Err(invalid(
                "This action derives its directory from the file handle.",
            ));
        }
        if read {
            if fields.get("file").is_some_and(|v| !v.is_null()) {
                return Err(invalid(
                    "Pass either file or directory + relative_path, not both.",
                ));
            }
            let rel = fields
                .get("relative_path")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("relative_path is required when reading by directory."))?;
            desk_agent_protocol::computer_use::validate_relative_path(rel).map_err(invalid)?;
            read_uses_directory = true;
        }
        let id = crate::file_handles::directory_request_id(
            session,
            alias.as_str().unwrap_or(""),
            device,
            now,
        )
        .map_err(|err| {
            crate::result_candidates::format_field_error(
                session,
                Some(device),
                "directory",
                &err.message,
                crate::result_candidates::CandidateScope::Directory,
                now,
            )
        })?;
        fields.insert("directory_request_id".into(), json!(id));
    } else if list || search {
        return Err(crate::result_candidates::format_field_error(
            session,
            Some(device),
            "directory",
            "Select an approved directory with directory: dN.",
            crate::result_candidates::CandidateScope::Directory,
            now,
        ));
    } else if read && fields.get("relative_path").is_some_and(|v| !v.is_null()) {
        if fields.get("file").is_some_and(|v| !v.is_null()) {
            return Err(invalid(
                "Pass either file or directory + relative_path, not both.",
            ));
        }
        return Err(crate::result_candidates::format_field_error(
            session,
            Some(device),
            "directory",
            "Select an approved directory with directory: dN when passing relative_path.",
            crate::result_candidates::CandidateScope::Directory,
            now,
        ));
    }
    if copy {
        let out = fields
            .get_mut("output")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| {
                crate::result_candidates::format_field_error(
                    session,
                    Some(device),
                    "output.directory",
                    "Select an output directory.",
                    crate::result_candidates::CandidateScope::Directory,
                    now,
                )
            })?;
        if out.contains_key("directory_request_id") || out.contains_key("destination_parent") {
            return Err(invalid(
                "Select an approved output directory with output.directory.",
            ));
        }
        if let Some(alias) = out.remove("directory").filter(|v| !v.is_null()) {
            let id = crate::file_handles::directory_request_id(
                session,
                alias.as_str().unwrap_or(""),
                device,
                now,
            )
            .map_err(|err| {
                crate::result_candidates::format_field_error(
                    session,
                    Some(device),
                    "output.directory",
                    &err.message,
                    crate::result_candidates::CandidateScope::Directory,
                    now,
                )
            })?;
            out.insert("directory_request_id".into(), json!(id));
        }
    }
    if mutation || (read && !read_uses_directory) {
        if read {
            fields.remove("relative_path");
        }
        let alias = fields
            .remove("file")
            .filter(|v| !v.is_null())
            .ok_or_else(|| {
                crate::result_candidates::format_field_error(
                    session,
                    Some(device),
                    "file",
                    if read {
                        "Select a file with file: fN, or pass directory: dN and relative_path."
                    } else {
                        "Select a file using its observed file handle."
                    },
                    crate::result_candidates::CandidateScope::File,
                    now,
                )
            })?;
        let binding = crate::file_handles::file(session, alias.as_str().unwrap_or(""), device, now)
            .map_err(|err| {
                crate::result_candidates::format_field_error(
                    session,
                    Some(device),
                    "file",
                    &err.message,
                    crate::result_candidates::CandidateScope::File,
                    now,
                )
            })?;
        if mutation {
            if binding.name.as_deref().is_some_and(|n| n.contains('/')) {
                return Err(invalid(
                    "Nested files read via relative_path cannot be edited or deleted through a parent directory handle. First call request_directory for the file's direct parent directory, inspect that directory to get a direct file handle, then retry.",
                ));
            }
            let version = binding.version.as_ref().ok_or_else(|| {
                invalid(format!(
                    "Read the file first with read_text_file {{\"file\":{alias}}}."
                ))
            })?;
            let envelope = session
                .conversation
                .iter()
                .find(|message| message.message_id == version.message_id)
                .and_then(|message| message.trusted_tool_result().data_envelope.as_ref())
                .ok_or_else(|| invalid("Read the file again to refresh its version."))?;
            crate::result_model_ids::require_model_source(session, envelope)?;
            fields.insert("file_result_call_id".into(), json!(version.message_id));
            fields.insert("version_message_id".into(), json!(version.message_id));
            fields.insert("expected_sha256".into(), json!(version.sha256));
            fields.insert(
                "directory_request_id".into(),
                json!(binding.directory_request_id),
            );
        } else {
            let freshness = |id: &str| {
                let Some((position, message)) = session
                    .conversation
                    .iter()
                    .enumerate()
                    .find(|(_, message)| message.message_id == id)
                else {
                    return (false, 0usize);
                };
                let fresh = message
                    .trusted_tool_result()
                    .data_envelope
                    .as_ref()
                    .is_some_and(|envelope| {
                        envelope.validate().is_ok()
                            && !crate::model_egress::envelope_expires_by(envelope, now)
                    });
                (fresh, position + 1)
            };
            let current = binding.version.as_ref().map(|v| v.message_id.as_str());
            let (id, listed) = [
                binding.listing.as_deref().map(|id| (id, true)),
                current.map(|id| (id, false)),
            ]
            .into_iter()
            .flatten()
            .max_by_key(|(id, _)| freshness(id))
            .ok_or_else(|| invalid("List the approved directory to refresh this file."))?;
            fields.insert("file_result_call_id".into(), json!(id));
            if listed {
                fields.insert("entry_name".into(), json!(binding.name));
            }
        }
    }
    if office {
        let recorded = crate::file_handles::recorded_sources(session, call_id);
        let freeze = |source: &mut Value,
                      frozen: Option<&Value>,
                      field_path: &str|
         -> Result<String, AgentError> {
            let fields = source
                .as_object_mut()
                .filter(|v| v.len() == 1)
                .ok_or_else(|| {
                    crate::result_candidates::format_field_error(
                        session,
                        Some(device),
                        field_path,
                        "Select each Office source with its file handle.",
                        crate::result_candidates::CandidateScope::File,
                        now,
                    )
                })?;
            let alias = fields
                .remove("file")
                .filter(|v| !v.is_null())
                .ok_or_else(|| {
                    crate::result_candidates::format_field_error(
                        session,
                        Some(device),
                        field_path,
                        "Select each Office source with its file handle.",
                        crate::result_candidates::CandidateScope::File,
                        now,
                    )
                })?;
            let binding =
                crate::file_handles::file(session, alias.as_str().unwrap_or(""), device, now)
                    .map_err(|err| {
                        crate::result_candidates::format_field_error(
                            session,
                            Some(device),
                            field_path,
                            &err.message,
                            crate::result_candidates::CandidateScope::File,
                            now,
                        )
                    })?;
            if let Some(frozen) = frozen {
                let call = frozen["file_result_call_id"]
                    .as_str()
                    .ok_or_else(|| invalid("Missing approved source."))?;
                let name = frozen.get("entry_name").and_then(Value::as_str);
                let message = session
                    .conversation
                    .iter()
                    .find(|m| {
                        m.tool_call_id.as_deref() == Some(call)
                            && session
                                .ui_references
                                .file_alias_for_message(&m.message_id, name)
                                == alias.as_str()
                    })
                    .ok_or_else(|| invalid("Approved file source is unavailable."))?;
                fields.insert("file_result_call_id".into(), json!(message.message_id));
                if let Some(name) = name {
                    fields.insert("entry_name".into(), json!(name));
                } else if binding.created.as_ref() != Some(&message.message_id) {
                    return Err(invalid("The approved creation is no longer current."));
                }
                return Ok(binding.directory_request_id.clone());
            }
            let created = binding.created.as_deref().filter(|id| {
                crate::result_model_ids::created_source(
                    session,
                    device,
                    id,
                    now,
                    tool != crate::tool_names::CONVERT_DOCUMENT,
                )
                .is_ok()
            });
            if let Some(id) = created {
                fields.insert("file_result_call_id".into(), json!(id));
            } else if let Some(id) = &binding.listing {
                fields.insert("file_result_call_id".into(), json!(id));
                fields.insert("entry_name".into(), json!(binding.name));
            } else {
                return Err(invalid(
                    "List the approved directory to refresh this Office source.",
                ));
            }
            Ok(binding.directory_request_id.clone())
        };
        if selection::multiple(tool) {
            let sources = fields
                .get_mut("sources")
                .and_then(Value::as_array_mut)
                .filter(|v| (1..=8).contains(&v.len()))
                .ok_or_else(|| invalid("Select one to eight source file handles."))?;
            let frozen = recorded
                .map(|r| {
                    r["sources"]
                        .as_array()
                        .filter(|values| values.len() == sources.len())
                        .ok_or_else(|| invalid("Use the original approved file selection."))
                })
                .transpose()?;
            for (index, source) in sources.iter_mut().enumerate() {
                let field_path = format!("sources[{index}].file");
                freeze(source, frozen.map(|values| &values[index]), &field_path)?;
            }
        } else {
            let id = freeze(
                fields
                    .get_mut("source")
                    .filter(|v| !v.is_null())
                    .ok_or_else(|| {
                        crate::result_candidates::format_field_error(
                            session,
                            Some(device),
                            "source.file",
                            "Select the Office source with its file handle.",
                            crate::result_candidates::CandidateScope::File,
                            now,
                        )
                    })?,
                recorded
                    .map(|r| {
                        r.get("source")
                            .ok_or_else(|| invalid("Missing approved source."))
                    })
                    .transpose()?,
                "source.file",
            )?;
            if creates {
                fields.entry("directory_request_id").or_insert(json!(id));
            }
        }
    }
    Ok(())
}

/// Freeze directory choices before either human or AI approval sees the input.
pub(crate) fn complete_device_input(
    tool: &str,
    value: &mut Value,
    session: &PersistedAgentSession,
    device_id: &str,
    now: u64,
) -> Result<(), AgentError> {
    if session.surface != crate::session::AgentSessionSurface::AiAgent {
        return Ok(());
    }
    // The request-device planner resolves the target before completing its
    // device-specific directory choices.
    if session.has_admitted_agent_input() && value.get("target_ref").is_some() && is_read(tool) {
        return Ok(());
    }
    if is_read(tool)
        || crate::provider_preflight::ArtifactCallPreflight::supports(tool)
        || crate::provider_preflight::text_file::TextMutationPreflight::is_exact_r3_file_mutation(
            tool,
        )
    {
        crate::model_input::validate_format(tool, value).map_err(invalid)?;
    }
    let directory_tool = tool == crate::tool_names::INSPECT_FILES
        || tool == crate::tool_names::SEARCH_TEXT_FILES
        || crate::provider_preflight::ArtifactCallPreflight::supports(tool)
        || crate::provider_preflight::text_file::TextMutationPreflight::selects_directory(tool)
        || (tool == crate::tool_names::READ_TEXT_FILE
            && value.get("relative_path").is_some()
            && value.get("file").is_none()
            && value.get("file_result_call_id").is_none()
            && value.get("directory").is_none());
    if !directory_tool {
        return Ok(());
    }
    let call = ToolCall {
        id: "complete-file-directory".into(),
        name: tool.into(),
        arguments_json: value.to_string(),
    };
    let root = crate::file_scope::select_device_directory(session, device_id, &call, now)
        .map_err(|_| invalid("Choose a currently approved directory handle."))?;
    if value.get("directory_request_id").is_none() {
        value["directory_request_id"] = json!(device_directory_id(session, device_id, &root, now)?);
    }
    Ok(())
}

/// Filled fields are compared after model projection; explicit choices stay exact.
pub(crate) fn complete_comparison(tool: &str, original: &mut Value, resolved: &Value) {
    if crate::provider_preflight::ArtifactCallPreflight::supports(tool)
        && original.get("directory").is_none()
        && let Some(id) = resolved.get("directory")
    {
        original["directory"] = id.clone();
    }
}

pub fn directory_read_authority(
    session: &PersistedAgentSession,
    device_id: &str,
    native_call: &ToolCall,
    now: u64,
) -> Result<Option<DirectoryReadAuthority>, AgentError> {
    if !is_directory_tree_read(&native_call.name) || device_id.is_empty() {
        return Ok(None);
    }
    let Ok(subject) =
        session.file_scope_subject(&session.actor_id, device_id, &session.conversation_id)
    else {
        return Ok(None);
    };
    let Ok(value) = serde_json::from_str::<Value>(&native_call.arguments_json) else {
        return Ok(None);
    };
    let dir_id = match native_call.name.as_str() {
        crate::tool_names::INSPECT_FILES | crate::tool_names::SEARCH_TEXT_FILES => {
            if let Some(id) = value.get("directory_request_id").and_then(Value::as_str) {
                Some(id.to_owned())
            } else if let Ok(root) =
                crate::file_scope::select_device_directory(session, device_id, native_call, now)
            {
                device_directory_id(session, device_id, &root, now).ok()
            } else {
                None
            }
        }
        crate::tool_names::READ_TEXT_FILE => {
            if let Some(result_id) = value.get("file_result_call_id").and_then(Value::as_str) {
                let entry_name = value.get("entry_name").and_then(Value::as_str);
                resolve_file_call_directory_request_id(session, device_id, result_id, entry_name)
            } else if value.get("directory_request_id").is_some()
                || value.get("relative_path").is_some()
            {
                if let Some(id) = value.get("directory_request_id").and_then(Value::as_str) {
                    Some(id.to_owned())
                } else if let Ok(root) =
                    crate::file_scope::select_device_directory(session, device_id, native_call, now)
                {
                    device_directory_id(session, device_id, &root, now).ok()
                } else {
                    None
                }
            } else {
                None
            }
        }
        _ => None,
    };
    let Some(dir_id) = dir_id else {
        return Ok(None);
    };
    match session
        .file_scope
        .live_approved_directory_authority(&subject, 1, &dir_id, now)
    {
        Ok((file_scope_revision, consent_source, _)) => Ok(Some(DirectoryReadAuthority {
            directory_request_id: dir_id,
            file_scope_revision,
            consent_source,
        })),
        Err(_) => {
            let known_revoked = session.file_scope.records().iter().any(|r| {
                r.device_id == device_id
                    && r.proposal.request_id == dir_id
                    && matches!(
                        r.state,
                        crate::file_scope::DirectoryConsentState::Revoked
                            | crate::file_scope::DirectoryConsentState::Rejected
                    )
            });
            if known_revoked {
                Err(directory_revoked_error())
            } else {
                Ok(None)
            }
        }
    }
}

fn resolve_file_call_directory_request_id(
    session: &PersistedAgentSession,
    device_id: &str,
    start_id: &str,
    entry_name: Option<&str>,
) -> Option<String> {
    if let Some(call_dir) = session
        .ui_references
        .files
        .directory_for_call(start_id, device_id)
    {
        return Some(call_dir.to_owned());
    }
    if let Some(alias_dir) = session
        .conversation
        .iter()
        .find(|m| m.message_id == start_id || m.tool_call_id.as_deref() == Some(start_id))
        .and_then(|m| {
            session
                .ui_references
                .file_alias_for_message(&m.message_id, entry_name)
        })
        .and_then(|alias| {
            session
                .ui_references
                .directory_for_file_alias(alias, device_id)
        })
    {
        return Some(alias_dir.to_owned());
    }
    let mut visited = std::collections::BTreeSet::new();
    let mut current = start_id.to_owned();
    for _ in 0..64 {
        if !visited.insert(current.clone()) {
            return None;
        }
        if let Some(call_dir) = session
            .ui_references
            .files
            .directory_for_call(&current, device_id)
        {
            return Some(call_dir.to_owned());
        }
        // Inspect the recorded Tool result output first (handles FileMetadataInspect and Artifact destinations).
        if let Some(msg) = session
            .conversation
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some(&current) || m.message_id == current)
            && let Ok(val) = serde_json::from_str::<Value>(&msg.trusted_tool_result().text)
        {
            if let Some(root_ref) = val
                .pointer("/ReadContext/FileMetadataInspect/entries/0/object_ref")
                .or_else(|| val.pointer("/output/value/destination_parent"))
                .and_then(|v| serde_json::from_value::<ObjectRef>(v.clone()).ok())
                && let Some(rec) = session
                    .file_scope
                    .records()
                    .iter()
                    .find(|r| r.device_id == device_id && r.proposal.directory == root_ref)
            {
                return Some(rec.proposal.request_id.clone());
            }
            if let Some(id) = val
                .pointer("/output/value/directory_request_id")
                .and_then(Value::as_str)
            {
                return Some(id.to_owned());
            }
        }
        // Inspect the Assistant call that originated `current`.
        let assistant_call = session
            .conversation
            .iter()
            .filter(|m| m.role == crate::chat::ChatRole::Assistant)
            .flat_map(|m| &m.tool_calls)
            .find(|c| c.id == current);
        let c = assistant_call?;
        let Ok(args) = serde_json::from_str::<Value>(&c.arguments_json) else {
            return None;
        };
        if let Some(id) = args
            .get("directory_request_id")
            .or_else(|| args.pointer("/output/directory_request_id"))
            .and_then(Value::as_str)
        {
            return Some(id.to_owned());
        }
        if let Some(alias) = args.get("directory").and_then(Value::as_str)
            && let Some(id) = session
                .ui_references
                .directory_for_directory_alias(alias, device_id)
        {
            return Some(id.to_owned());
        }
        if let Some(alias) = args.get("file").and_then(Value::as_str)
            && let Some(id) = session
                .ui_references
                .directory_for_file_alias(alias, device_id)
        {
            return Some(id.to_owned());
        }
        if let Some(next_id) = args.get("file_result_call_id").and_then(Value::as_str) {
            current = next_id.to_owned();
            continue;
        }
        return None;
    }
    None
}

#[cfg(test)]
pub(crate) mod tests;
