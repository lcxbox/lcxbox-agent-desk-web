//! Exact text mutation input compilation. Hosts supply authenticated device
//! evidence from their durable receipt store, never model-supplied file refs.
use super::*;
pub mod read_window;
mod restore_changes;
#[cfg(any(test, feature = "test-support"))]
pub mod restore_fixture;
pub mod selection;
mod text_review;
pub use crate::file_model_input::is_read as is_file_read;
use desk_agent_protocol::computer_use::{
    CreatedFileArtifactOutput, FileContentReadOutput, FilePatchAction, MAX_TEXT_CHANGE_FIELD_BYTES,
    MAX_TEXT_EDITS, MAX_TEXT_FILE_BYTES, TextFileChange,
};
pub use restore_changes::{
    RESTORE_CHANGES_TOOL, RestoreChangesReview, partition_restore_entries, restore_model_schema,
    review_restore_input, settle_restore_completion, validate_restore_completion,
};
pub(crate) use restore_changes::{
    freeze_restore_input, overwrite_eligible as restore_overwrite_eligible, project_restore_input,
    restore_source_envelope_ids,
};
pub use text_review::{TextChangeReview, review_exact_input};

pub const UPDATE_TEXT_TOOL: &str = "update_text_file";
pub const DELETE_TEXT_TOOL: &str = "delete_text_file";

#[cfg(test)]
/// Owner-only recovery projection. This is evidence, not a terminal result or
/// model input, and must never release the unknown-outcome execution barrier.
pub fn unknown_text_recovery_receipt(json: &str) -> Option<String> {
    use desk_agent_protocol::computer_use::{
        ComputerActionCompleted, ComputerActionOutput, ComputerActionResultClass,
    };
    if json.len() > crate::dynamic_run::MAX_PERMISSION_EXACT_INPUT_BYTES {
        return None;
    }
    let completed: ComputerActionCompleted = serde_json::from_str(json).ok()?;
    let Some(ComputerActionOutput::TextFileMutation(output)) = &completed.output else {
        return None;
    };
    if completed.result != ComputerActionResultClass::OutcomeUnknown
        || output.verified
        || output.updated_file.is_some()
        || output.updated_sha256.is_some()
        || output.original_file_name.is_empty()
        || output.original_file_name.len() > 512
        || output.original_size_bytes > MAX_TEXT_FILE_BYTES
        || !output.recovery.is_valid()
        || output.original_sha256.as_deref().is_some_and(|sha256| {
            sha256.len() != 64
                || !sha256
                    .bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        })
    {
        return None;
    }
    serde_json::to_string(&completed).ok()
}

fn unavailable() -> AgentError {
    error(
        AgentErrorKind::PermissionDenied,
        "text file evidence, exact input, or current conversation directory is unavailable",
        false,
        true,
    )
}

/// The canonical exact input is the one budget for text changes: the same
/// measure the permission request and the approval review apply.
fn check_input_budget(canonical_input_json: &str) -> Result<(), AgentError> {
    if canonical_input_json.len() > crate::dynamic_run::MAX_PERMISSION_EXACT_INPUT_BYTES {
        return Err(error(
            AgentErrorKind::InvalidInput,
            format!(
                "The canonical tool input is {} bytes, over the {} byte limit (escaped JSON counts). Split the change into several smaller update_text_file calls. No approval card was created.",
                canonical_input_json.len(),
                crate::dynamic_run::MAX_PERMISSION_EXACT_INPUT_BYTES
            ),
            false,
            true,
        ));
    }
    Ok(())
}

fn change_schema() -> serde_json::Value {
    serde_json::json!({"oneOf":[
        {"type":"object","properties":{
            "kind":{"const":"write"},
            "content_utf8":{"type":"string","maxLength":MAX_TEXT_CHANGE_FIELD_BYTES,"description":"Complete new file content."}
        },"required":["kind","content_utf8"],"additionalProperties":false},
        {"type":"object","properties":{
            "kind":{"const":"edit"},
            "edits":{"type":"array","minItems":1,"maxItems":MAX_TEXT_EDITS,"items":{"type":"object","properties":{
                "old_text":{"type":"string","minLength":1,"maxLength":MAX_TEXT_CHANGE_FIELD_BYTES,"description":"Exact existing text, matched in the result of the previous edits."},
                "new_text":{"type":"string","maxLength":MAX_TEXT_CHANGE_FIELD_BYTES},
                "replace_all":{"type":"boolean","default":false,"description":"Replace every non-overlapping match; false requires exactly one match."}
            },"required":["old_text","new_text"],"additionalProperties":false}}
        },"required":["kind","edits"],"additionalProperties":false}
    ]})
}

pub fn registered_tools() -> Vec<crate::registry::RegisteredTool> {
    use crate::chat::ToolSpec;
    use crate::registry::{RegisteredTool, ToolEffect};
    let version = |delete: bool| {
        let mut properties = serde_json::json!({
            "directory_request_id": {"type":"string", "minLength":1, "maxLength":256},
            "file_result_call_id": {"type":"string", "minLength":1, "maxLength":256, "description":"Exact tool call id of a verified text-file creation, read, update or restore result in this conversation."},
            "version_message_id":{"type":"string","minLength":1,"maxLength":256},
            "expected_sha256": {"type":"string", "pattern":"^[0-9a-f]{64}$", "description":"Complete file SHA-256 copied from that device result; never a digest of truncated text."}
        });
        let mut required = vec!["file_result_call_id", "expected_sha256"];
        if !delete {
            properties["change"] = change_schema();
            required.push("change");
        }
        serde_json::json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
    };
    let tool = |name: &str, description: &str, parameters_schema, capability| RegisteredTool {
        spec: ToolSpec {
            name: name.into(),
            description: description.into(),
            parameters_schema,
        },
        required_device_capability: Some(capability),
        effect: ToolEffect::Mutating,
    };
    vec![
        tool(
            UPDATE_TEXT_TOOL,
            "Update exactly one verified UTF-8 text file of up to 16 MiB on the controlled device. change is either write (complete new content) or edit: 1 to 32 exact edits applied in order to the result of the previous edit, all or nothing. Each old_text must match exactly once unless replace_all=true; a failure reports the failing edit and its match count and writes nothing. Use a directory currently available to this conversation. Use the observed file handle. The server freezes the verified version from a successful creation, read or update. Windowed and search reads also establish a usable version. If the content needed for the edit is already known, request this update directly; do not list the directory or read again merely to obtain a version. The device checks the original identity and full SHA-256, saves the previous version so restore_changes can undo the change, and reports the filesystem operation result without rereading the written bytes. Conflict means read again and request new approval, never retry automatically.",
            version(false),
            Capability::FilePatchConfirmed,
        ),
        tool(
            DELETE_TEXT_TOOL,
            "Delete exactly one verified text file of up to 16 MiB on the controlled device after saving its previous content in device-private backup storage; restore_changes can recreate it. Use a directory currently available to this conversation. Use the observed file handle from a verified creation, read or update; a separate read is not required just to obtain a version. Bounded UTF-8 text files only, not installers or arbitrary binary files. Never recursive, never permanent deletion. Preserve the recovery receipt; an unknown result must not be retried.",
            version(true),
            Capability::FileDeleteConfirmed,
        ),
        tool(
            RESTORE_CHANGES_TOOL,
            "Restore protected changes from a conversation change handle, optionally selecting files. Omit files only for a complete report. A file changed since the recorded operation is skipped. To approve overwriting a conflict, read the same file again in its original approved directory and explicitly include it in overwrite. Review each result. Only verified changes with backups can themselves be undone.",
            restore_changes::native_schema(),
            Capability::FilePatchConfirmed,
        ),
    ]
}

pub fn is_text_mutation(action: &ComputerActionKind) -> bool {
    matches!(
        action,
        ComputerActionKind::File(
            FilePatchAction::UpdateText { .. } | FilePatchAction::DeleteText { .. }
        )
    )
}

/// Actions for which hosts must register the conversation's device backup store.
pub fn uses_file_recovery(action: &ComputerActionKind) -> bool {
    is_text_mutation(action)
        || matches!(
            action,
            ComputerActionKind::File(
                FilePatchAction::CreateTextArtifact { .. } | FilePatchAction::RestoreChanges { .. }
            )
        )
}

/// Frozen wire consistency only. Hosts must separately re-resolve receipt and
/// directory consent from authoritative session storage before dispatch.
pub fn frozen_resources(
    call: &ToolCall,
    target: &ObjectRef,
    action: &ComputerActionKind,
) -> Result<Vec<String>, AgentError> {
    let ComputerActionKind::File(action) = action else {
        return Err(unavailable());
    };
    let (id, resources) = match (call.name.as_str(), action) {
        (
            UPDATE_TEXT_TOOL,
            FilePatchAction::UpdateText {
                directory,
                expected_sha256,
                change,
            },
        ) => {
            let args: UpdateArgs =
                serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?;
            if args.expected_sha256 != *expected_sha256 || args.change != *change {
                return Err(unavailable());
            }
            (
                args.file_result_call_id,
                vec![directory.clone(), target.clone()],
            )
        }
        (
            DELETE_TEXT_TOOL,
            FilePatchAction::DeleteText {
                directory,
                expected_sha256,
            },
        ) => {
            let args: DeleteArgs =
                serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?;
            if args.expected_sha256 != *expected_sha256 {
                return Err(unavailable());
            }
            (
                args.file_result_call_id,
                vec![directory.clone(), target.clone()],
            )
        }
        (
            RESTORE_CHANGES_TOOL,
            FilePatchAction::RestoreChanges {
                recovery_id,
                entries,
            },
        ) => {
            return restore_changes::frozen_resources(call, target, recovery_id, entries);
        }
        _ => return Err(unavailable()),
    };
    if id.is_empty() || id.len() > 256 || target.object_kind != ObjectKind::File {
        return Err(unavailable());
    }
    action.validate_text_mutation().map_err(|_| unavailable())?;
    Ok(fresh_object_resource_scope(&resources))
}

/// Identical receipt interpretation for OSS and Manager. Unknown commits retain
/// recovery metadata but never become a reusable updated-file reference.
pub fn validate_completion(
    target: &ObjectRef,
    action: &ComputerActionKind,
    completed: &desk_agent_protocol::computer_use::ComputerActionCompleted,
) -> Result<(), AgentError> {
    use desk_agent_protocol::computer_use::{
        ComputerActionOutput, ComputerActionResultClass as Class,
    };
    if !is_text_mutation(action) {
        return Err(unavailable());
    }
    let ComputerActionKind::File(action) = action else {
        return Err(unavailable());
    };
    let Some(ComputerActionOutput::TextFileMutation(output)) = &completed.output else {
        return if completed.output.is_none()
            && matches!(
                completed.result,
                Class::VersionConflict
                    | Class::DefinitelyNotStarted
                    | Class::Failed
                    | Class::OutcomeUnknown
            )
            && completed
                .facts
                .iter()
                .all(|fact| !fact.changed && !fact.verified)
        {
            Ok(())
        } else {
            Err(unavailable())
        };
    };
    output
        .validate_for(target, action)
        .map_err(|_| unavailable())?;
    if completed.result
        != if output.verified {
            Class::Verified
        } else {
            Class::OutcomeUnknown
        }
        || completed.facts.len() != 1
        || completed.facts[0].index != 0
        || !completed.facts[0].changed
        || completed.facts[0].verified != output.verified
    {
        return Err(unavailable());
    }
    if let FilePatchAction::UpdateText {
        change: TextFileChange::Write { content_utf8 },
        ..
    } = action
    {
        let digest = format!("{:x}", Sha256::digest(content_utf8.as_bytes()));
        if output
            .updated_sha256
            .as_ref()
            .is_some_and(|sha256| *sha256 != digest)
            || output.updated_file.as_ref().is_some_and(|file| {
                file.size_bytes != content_utf8.len() as u64 || file.digest_sha256 != digest
            })
        {
            return Err(unavailable());
        }
    }
    Ok(())
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateArgs {
    #[serde(default)]
    directory_request_id: Option<String>,
    file_result_call_id: String,
    #[serde(rename = "version_message_id")]
    _version_message_id: Option<String>,
    expected_sha256: String,
    change: TextFileChange,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteArgs {
    #[serde(default)]
    directory_request_id: Option<String>,
    file_result_call_id: String,
    #[serde(rename = "version_message_id")]
    _version_message_id: Option<String>,
    expected_sha256: String,
}

/// Complete, bounded version evidence. Construction validates shape and digest,
/// not provenance: only runtime-authenticated same-conversation receipts may be
/// supplied. This type never issues a capability grant or authorizes read egress.
pub struct VerifiedTextFile {
    result_call_id: String,
    source_envelope_id: Option<String>,
    reference: ObjectRef,
    /// Leaf name reported by the device; empty for a directory-entry selector.
    file_name: String,
    sha256: String,
}

/// Resolve only device results stored in this authoritative conversation. User
/// prose, checkpoints and model-invented paths/refs cannot become file evidence.
pub fn resolve_file_result(
    session: &crate::session::PersistedAgentSession,
    result_call_id: &str,
    now_unix_ms: u64,
) -> Result<VerifiedTextFile, AgentError> {
    resolve_file_result_from_history(&session.conversation, result_call_id, now_unix_ms)
}

pub(crate) fn resolve_file_result_from_history(
    history: &[crate::chat::ChatMessage],
    result_call_id: &str,
    now_unix_ms: u64,
) -> Result<VerifiedTextFile, AgentError> {
    use crate::chat::ChatRole;
    use desk_agent_protocol::computer_use::{
        ComputerActionCompleted, ComputerActionOutput, ComputerActionResultClass,
    };
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let mut source_calls = history
        .iter()
        .filter(|message| message.role == ChatRole::Assistant)
        .flat_map(|message| &message.tool_calls)
        .filter(|call| call.id == result_call_id);
    let source_call = source_calls.next().ok_or_else(unavailable)?;
    if source_calls.next().is_some() {
        return Err(unavailable());
    }
    let supported = crate::file_handles::creation_tool(&source_call.name)
        || matches!(
            source_call.name.as_str(),
            crate::tool_names::READ_TEXT_FILE | UPDATE_TEXT_TOOL
        );
    if !supported {
        return Err(unavailable());
    }
    let descriptor = registry
        .capability_for_tool(&source_call.name)
        .ok_or_else(unavailable)?;
    let provider = registry
        .provider_for_capability(&descriptor.wire.capability_id)
        .ok_or_else(unavailable)?;
    let mut selected: Option<VerifiedTextFile> = None;
    for message in history {
        if !matches!(message.role, ChatRole::Tool | ChatRole::UntrustedOutput)
            || message.tool_call_id.as_deref() != Some(result_call_id)
        {
            continue;
        }
        let Some(envelope) = &message.trusted_tool_result().data_envelope else {
            continue;
        };
        if envelope.validate().is_err()
            || crate::model_egress::envelope_expires_by(envelope, now_unix_ms)
            || envelope.provenance.source_tool_name != source_call.name
            || envelope.provenance.source_provider_id != provider.wire.provider_id
            || envelope.content.size_bytes() != message.trusted_tool_result().text.len() as u64
        {
            continue;
        }
        let mut evidence = if source_call.name == crate::tool_names::READ_TEXT_FILE {
            let Ok(desk_agent_protocol::OperationOutput::ReadContext(
                desk_agent_protocol::ReadContextOutput::FileContentRead(output),
            )) = serde_json::from_str(&message.trusted_tool_result().text)
            else {
                continue;
            };
            VerifiedTextFile::from_read(result_call_id, &output)?
        } else {
            let Ok(completion) = serde_json::from_str::<ComputerActionCompleted>(
                &message.trusted_tool_result().text,
            ) else {
                continue;
            };
            if completion.result != ComputerActionResultClass::Verified {
                continue;
            }
            let mutation = matches!(source_call.name.as_str(), UPDATE_TEXT_TOOL);
            match completion.output {
                Some(ComputerActionOutput::TextCreate(output))
                    if source_call.name == crate::tool_names::CREATE_TEXT_FILE =>
                {
                    VerifiedTextFile::from_artifact(
                        result_call_id,
                        output.artifact.as_ref().ok_or_else(unavailable)?,
                    )?
                }
                Some(ComputerActionOutput::FileArtifact(output))
                    if !mutation && source_call.name != crate::tool_names::CREATE_TEXT_FILE =>
                {
                    VerifiedTextFile::from_artifact(result_call_id, &output)?
                }
                Some(ComputerActionOutput::DocumentArtifact(output)) if !mutation => {
                    VerifiedTextFile::from_artifact(result_call_id, &output.artifact)?
                }
                Some(ComputerActionOutput::TextFileMutation(output))
                    if mutation && output.verified =>
                {
                    VerifiedTextFile::from_artifact(
                        result_call_id,
                        output.updated_file.as_ref().ok_or_else(unavailable)?,
                    )?
                }
                _ => continue,
            }
        };
        if selected.as_ref().is_some_and(|existing| {
            existing.reference != evidence.reference || existing.sha256 != evidence.sha256
        }) {
            return Err(unavailable());
        }
        evidence.source_envelope_id = Some(envelope.envelope_id.clone());
        selected = Some(evidence);
    }
    selected.ok_or_else(unavailable)
}

impl VerifiedTextFile {
    pub(crate) fn sha256(&self) -> &str {
        &self.sha256
    }
    pub(crate) fn file_name(&self) -> &str {
        &self.file_name
    }
    pub fn reference(&self) -> &ObjectRef {
        &self.reference
    }
    pub fn source_envelope_id(&self) -> Option<&str> {
        self.source_envelope_id.as_deref()
    }
    /// A whole read proves its digest here. A window or search binds the
    /// device-reported digest as a version only; dispatch makes the device
    /// compare the complete file against it.
    pub fn from_read(
        result_call_id: &str,
        output: &FileContentReadOutput,
    ) -> Result<Self, AgentError> {
        read_window::validate_version(output).map_err(|_| unavailable())?;
        let mut evidence = Self::new(result_call_id, &output.file, &output.sha256)?;
        evidence.file_name = output.display_name.clone();
        Ok(evidence)
    }

    pub fn from_artifact(
        result_call_id: &str,
        output: &CreatedFileArtifactOutput,
    ) -> Result<Self, AgentError> {
        output.validate().map_err(|_| unavailable())?;
        if output.media_type != TEXT_ARTIFACT_MEDIA_TYPE || output.size_bytes > MAX_TEXT_FILE_BYTES
        {
            return Err(unavailable());
        }
        let mut evidence = Self::new(result_call_id, &output.file, &output.digest_sha256)?;
        evidence.file_name = output.file_name.clone();
        Ok(evidence)
    }

    fn new(result_call_id: &str, reference: &ObjectRef, sha256: &str) -> Result<Self, AgentError> {
        if result_call_id.is_empty()
            || result_call_id.len() > 256
            || result_call_id.chars().any(char::is_control)
            || reference.object_kind != ObjectKind::File
            || reference.token.is_empty()
            || reference.snapshot_id.is_empty()
        {
            return Err(unavailable());
        }
        Ok(Self {
            result_call_id: result_call_id.into(),
            reference: reference.clone(),
            source_envelope_id: None,
            file_name: String::new(),
            sha256: sha256.into(),
        })
    }
}

/// Optional selector for a separately authorized read. It is an immutable
/// receipt identity, never a model-supplied path or opaque device token.
pub fn read_result_id(call: &ToolCall) -> Result<Option<String>, AgentError> {
    if call.name != crate::tool_names::READ_TEXT_FILE {
        return Ok(None);
    }
    let args = read_window::ReadArgs::parse(call)?;
    args.selection()?;
    if args
        .file_result_call_id
        .as_ref()
        .is_some_and(|id| id.is_empty() || id.len() > 256 || id.chars().any(char::is_control))
    {
        return Err(unavailable());
    }
    if args.file_result_call_id.is_some()
        && (args.directory_request_id.is_some() || args.relative_path.is_some())
    {
        return Err(unavailable());
    }
    if args.entry_name.as_ref().is_some_and(|name| {
        args.file_result_call_id.is_none()
            || name.is_empty()
            || name.len() > 512
            || name
                .chars()
                .any(|c| c.is_control() || c == '/' || c == '\\')
            || matches!(name.as_str(), "." | "..")
    }) {
        return Err(unavailable());
    }
    if args
        .directory_request_id
        .as_ref()
        .is_some_and(|id| id.is_empty() || id.len() > 256 || id.chars().any(char::is_control))
    {
        return Err(unavailable());
    }
    if args.directory_request_id.is_some() && args.relative_path.is_none() {
        return Err(unavailable());
    }
    if let Some(rel) = args.relative_path.as_deref() {
        desk_agent_protocol::computer_use::validate_relative_path(rel)
            .map_err(|_| unavailable())?;
    }
    Ok(args.file_result_call_id)
}

pub fn uses_session_file_read(call: &ToolCall) -> Result<bool, AgentError> {
    if selection::supports(&call.name) {
        if selection::has_source(call)? {
            selection::selectors(call)?;
            return Ok(true);
        }
        return Ok(false);
    }
    if read_result_id(call)?.is_some() {
        return Ok(true);
    }
    if call.name == crate::tool_names::READ_TEXT_FILE {
        let args = read_window::ReadArgs::parse(call)?;
        return Ok(args.relative_path.is_some());
    }
    if call.name == crate::tool_names::SEARCH_TEXT_FILES {
        let value: serde_json::Value =
            serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?;
        return Ok(value
            .get("directory_request_id")
            .is_some_and(|v| !v.is_null())
            || value
                .get("query")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|q| !q.is_empty()));
    }
    if call.name != crate::tool_names::INSPECT_FILES {
        return Ok(false);
    }
    let value: serde_json::Value =
        serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?;
    Ok(value
        .get("directory_request_id")
        .is_some_and(|v| !v.is_null())
        || value.get("relative_path").is_some_and(|v| !v.is_null()))
}

/// Reject an unusable `restore_changes` input before presenting an
/// owner permission card, against the registry's trusted command policy.
pub fn validate_restore_permission_input(
    session: &crate::session::PersistedAgentSession,
    registry: &crate::provider_registry::ProviderRegistry,
    tool_name: &str,
    exact_input: Option<&str>,
    now: u64,
) -> Result<(), AgentError> {
    if tool_name != RESTORE_CHANGES_TOOL {
        return Ok(());
    }
    let call = ToolCall {
        id: "restore-permission-preflight".into(),
        name: tool_name.into(),
        arguments_json: exact_input.unwrap_or("{}").into(),
    };
    restore_changes::build(
        session,
        &session.device_id,
        &call,
        TextMutationPreflight::restore_commands_enabled(registry, &session.device_id),
        now,
        false,
    )
    .map(|_| ())
}

/// Reject unusable file selectors before presenting an owner permission card.
/// This resolves evidence only; grant issuance and dispatch revalidate it again.
pub fn validate_mutation_permission_input(
    session: &crate::session::PersistedAgentSession,
    tool_name: &str,
    exact_input: Option<&str>,
    now: u64,
) -> Result<(), AgentError> {
    if !TextMutationPreflight::supports(tool_name) {
        return Ok(());
    }
    let call = ToolCall {
        id: "file-mutation-permission-preflight".into(),
        name: tool_name.into(),
        arguments_json: exact_input.unwrap_or("{}").into(),
    };
    let input: serde_json::Value =
        serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?;
    let id = input
        .get("file_result_call_id")
        .and_then(|value| value.as_str())
        .ok_or_else(unavailable)?;
    if session
        .conversation
        .iter()
        .flat_map(|message| &message.tool_calls)
        .any(|source| source.id == id && source.name == crate::tool_names::INSPECT_FILES)
    {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "Read the file first with read_text_file and its file handle. Then use the same handle for update_text_file or delete_text_file. No approval card was created.",
            false,
            true,
        ));
    }
    TextMutationPreflight::from_file_version(session, &session.device_id, &call, now).map(|_| ())
}

/// Read approvals require a resolvable source before displaying a card.
pub fn validate_read_permission_input(
    session: &crate::session::PersistedAgentSession,
    tool_name: &str,
    exact_input: Option<&str>,
    now: u64,
) -> Result<(), AgentError> {
    validate_read_permission_on_device(session, &session.device_id, tool_name, exact_input, now)
}

pub fn validate_read_permission_on_device(
    session: &crate::session::PersistedAgentSession,
    device_id: &str,
    tool_name: &str,
    exact_input: Option<&str>,
    now: u64,
) -> Result<(), AgentError> {
    if !matches!(
        tool_name,
        crate::tool_names::INSPECT_FILES
            | crate::tool_names::SEARCH_TEXT_FILES
            | crate::tool_names::READ_TEXT_FILE
    ) && !selection::supports(tool_name)
    {
        return Ok(());
    }
    let invalid = || {
        error(
            AgentErrorKind::InvalidInput,
            "Use an approved directory handle for inspect_files and a file handle from that directory or a verified creation for file reads.",
            false,
            true,
        )
    };
    let call = ToolCall {
        id: "file-permission-preflight".into(),
        name: tool_name.into(),
        arguments_json: exact_input.unwrap_or("{}").into(),
    };
    let input: serde_json::Value =
        serde_json::from_str(&call.arguments_json).map_err(|_| invalid())?;
    crate::model_input::validate_format(tool_name, &input)
        .map_err(|message| error(AgentErrorKind::InvalidInput, message, false, true))?;
    validate_read_selector(session, &call)?;
    if !uses_session_file_read(&call)? {
        return Err(invalid());
    }
    let destinations = session
        .authorization_requirement()
        .and_then(|message| message.data_envelope.as_ref())
        .map(|envelope| envelope.allowed_destinations.as_slice())
        .ok_or_else(invalid)?;
    let [destination] = destinations else {
        return Err(invalid());
    };
    ResultFileRead::build_for_device(session, device_id, &call, destination, now)?;
    Ok(())
}

/// Explain the two source shapes before authorization or reference resolution.
/// This inspects recorded call identities only and never confers read authority.
fn validate_read_selector(
    session: &crate::session::PersistedAgentSession,
    call: &ToolCall,
) -> Result<(), AgentError> {
    let Some(id) = read_result_id(call)? else {
        return Ok(());
    };
    let args: serde_json::Value =
        serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?;
    let mut sources = session
        .conversation
        .iter()
        .filter(|m| m.role == crate::chat::ChatRole::Assistant)
        .flat_map(|m| &m.tool_calls)
        .filter(|c| c.id == id);
    let source = sources.next().ok_or_else(unavailable)?;
    if sources.next().is_some() {
        return Err(unavailable());
    }
    let has_entry = args.get("entry_name").is_some_and(|v| !v.is_null());
    let metadata = source.name == crate::tool_names::INSPECT_FILES;
    let direct_file = crate::file_handles::creation_tool(&source.name)
        || matches!(
            source.name.as_str(),
            crate::tool_names::READ_TEXT_FILE | UPDATE_TEXT_TOOL
        );
    if !(metadata && has_entry || direct_file && !has_entry) {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "Choose the file handle returned by inspect_files or a verified text operation.",
            false,
            true,
        ));
    }
    Ok(())
}

/// Metadata references permit a separately approved read, never a mutation.
fn read_evidence_on_device(
    session: &crate::session::PersistedAgentSession,
    device_id: &str,
    call: &ToolCall,
    now: u64,
) -> Result<VerifiedTextFile, AgentError> {
    validate_read_selector(session, call)?;
    let id = read_result_id(call)?.ok_or_else(unavailable)?;
    let args: serde_json::Value =
        serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?;
    let device_source = session
        .device_id
        .is_empty()
        .then(|| format!("{device_id}:{id}"));
    let Some(name) = args.get("entry_name").and_then(|v| v.as_str()) else {
        let evidence = resolve_file_result(session, &id, now)?;
        if let Some(source) = &device_source
            && !session.conversation.iter().any(|message| {
                message.tool_call_id.as_deref() == Some(id.as_str())
                    && message
                        .trusted_tool_result()
                        .data_envelope
                        .as_ref()
                        .is_some_and(|envelope| {
                            Some(envelope.envelope_id.as_str()) == evidence.source_envelope_id()
                                && envelope.provenance.source_object_id.as_ref() == Some(source)
                        })
            })
        {
            return Err(unavailable());
        }
        return Ok(evidence);
    };
    let mut calls = session
        .conversation
        .iter()
        .filter(|m| m.role == crate::chat::ChatRole::Assistant)
        .flat_map(|m| &m.tool_calls)
        .filter(|c| c.id == id);
    let source_call = calls.next().ok_or_else(unavailable)?;
    if calls.next().is_some() || source_call.name != crate::tool_names::INSPECT_FILES {
        return Err(unavailable());
    }
    let source_call = ToolCall {
        id: source_call.id.clone(),
        name: source_call.name.clone(),
        arguments_json: source_call.arguments_json.clone(),
    };
    let mut found = None;
    for message in &session.conversation {
        if !matches!(
            message.role,
            crate::chat::ChatRole::Tool | crate::chat::ChatRole::UntrustedOutput
        ) || message.tool_call_id.as_deref() != Some(&id)
        {
            continue;
        }
        let Some(envelope) = &message.trusted_tool_result().data_envelope else {
            continue;
        };
        if envelope.validate().is_err()
            || device_source
                .as_ref()
                .is_some_and(|source| envelope.provenance.source_object_id.as_ref() != Some(source))
            || crate::model_egress::envelope_expires_by(envelope, now)
            || envelope.provenance.source_tool_name != source_call.name
            || envelope.provenance.source_provider_id != crate::ai_agent::FILE_WORKSPACE_PROVIDER_ID
            || envelope.content.size_bytes() != message.trusted_tool_result().text.len() as u64
        {
            continue;
        }
        let Ok(desk_agent_protocol::OperationOutput::ReadContext(
            desk_agent_protocol::ReadContextOutput::FileMetadataInspect(output),
        )) = serde_json::from_str(&message.trusted_tool_result().text)
        else {
            continue;
        };
        let [root] = output.entries.as_slice() else {
            return Err(unavailable());
        };
        let directory = &root.object_ref;
        if !root.is_directory || directory.object_kind != ObjectKind::Directory {
            return Err(unavailable());
        }
        crate::file_model_input::device_directory_id(session, device_id, directory, now)?;
        let original: serde_json::Value =
            serde_json::from_str(&source_call.arguments_json).map_err(|_| unavailable())?;
        if original.get("directory_request_id").is_some()
            && crate::file_scope::select_device_directory(session, device_id, &source_call, now)
                .map_err(|_| unavailable())?
                != *directory
        {
            return Err(unavailable());
        }
        let mut entries = output.directory_entries.iter().filter(|entry| {
            entry.exact_name.as_deref() == Some(name)
                && !entry.is_directory
                && entry.parent_snapshot_id == directory.snapshot_id
        });
        let entry = entries.next().ok_or_else(unavailable)?;
        if entries.next().is_some() {
            return Err(unavailable());
        }
        let reference = entry.object_ref.as_ref().ok_or_else(unavailable)?;
        let mut evidence = VerifiedTextFile::new(&id, reference, "")?;
        evidence.source_envelope_id = Some(envelope.envelope_id.clone());
        if found
            .as_ref()
            .is_some_and(|previous: &VerifiedTextFile| previous.reference != evidence.reference)
        {
            return Err(unavailable());
        }
        found = Some(evidence);
    }
    found.ok_or_else(unavailable)
}

pub(crate) fn read_source_envelope_id(
    session: &crate::session::PersistedAgentSession,
    device_id: &str,
    call: &ToolCall,
) -> Result<String, AgentError> {
    read_evidence_on_device(session, device_id, call, 1)?
        .source_envelope_id
        .ok_or_else(unavailable)
}

pub struct ResultFileRead {
    file: ObjectRef,
    additional: Vec<ResultFileRead>,
    tool_name: String,
    search_context: u32,
    directory_query: Option<desk_agent_protocol::computer_use::DirectoryQuery>,
    paginated: bool,
    relative_path: Option<String>,
    recursive: bool,
    /// Window of a text read; `None` for every other read.
    text_window: Option<desk_agent_protocol::computer_use::TextReadSelection>,
    /// Requested UTF-8 output budget for a `read_text_file` call.
    text_max_bytes: u32,
    pub source_envelope_id: String,
    pub valid_until_unix_ms: u64,
}

/// Office readers authenticate binary creations independently of text mutation eligibility.
fn document_evidence(
    session: &crate::session::PersistedAgentSession,
    device: &str,
    selector: &ToolCall,
    now: u64,
) -> Result<VerifiedTextFile, AgentError> {
    let args: serde_json::Value =
        serde_json::from_str(&selector.arguments_json).map_err(|_| unavailable())?;
    if args.get("entry_name").is_some_and(|name| !name.is_null()) {
        return read_evidence_on_device(session, device, selector, now);
    }
    let id = read_result_id(selector)?.ok_or_else(unavailable)?;
    let mut messages = session
        .conversation
        .iter()
        .filter(|message| message.tool_call_id.as_deref() == Some(&id));
    let message = messages.next().ok_or_else(unavailable)?;
    if messages.next().is_some() {
        return Err(unavailable());
    }
    let alias = session
        .ui_references
        .file_alias_for_message(&message.message_id, None)
        .ok_or_else(unavailable)?;
    if crate::file_handles::file(session, alias, device, now)?
        .created
        .as_deref()
        != Some(message.message_id.as_str())
    {
        return Err(unavailable());
    }
    let (source, artifact) =
        crate::result_model_ids::created_source(session, device, &message.message_id, now, false)?;
    let mut file = VerifiedTextFile::new(&id, &artifact.file, &artifact.digest_sha256)?;
    file.file_name = artifact.file_name;
    file.source_envelope_id = source
        .trusted_tool_result()
        .data_envelope
        .as_ref()
        .map(|env| env.envelope_id.clone());
    Ok(file)
}

pub(crate) fn document_source_envelope_id(
    session: &crate::session::PersistedAgentSession,
    device: &str,
    selector: &ToolCall,
) -> Result<String, AgentError> {
    document_evidence(session, device, selector, 1)?
        .source_envelope_id
        .ok_or_else(unavailable)
}

/// Recover a source identity from a completed read's original arguments while
/// revalidating its source result and current conversation directory consent.
pub(super) fn batch_source_file_on_device(
    session: &crate::session::PersistedAgentSession,
    device_id: &str,
    call: &ToolCall,
    now: u64,
) -> Result<ObjectRef, AgentError> {
    let selectors = if call.name == crate::tool_names::READ_TEXT_FILE {
        vec![call.clone()]
    } else {
        selection::selectors(call)?
    };
    if selectors.len() != 1 {
        return Err(unavailable());
    }
    let evidence = if selection::supports(&call.name) {
        document_evidence(session, device_id, &selectors[0], now)?
    } else {
        read_evidence_on_device(session, device_id, &selectors[0], now)?
    };
    Ok(evidence.reference)
}

#[derive(Clone)]
pub struct DocumentSourceEvidence {
    pub reference: ObjectRef,
    pub sha256: Option<String>,
}

/// Resolve one local-only conversion source from authoritative same-conversation
/// evidence. This does not authorize model egress and never accepts a path or
/// opaque reference from model arguments.
pub fn document_source_evidence_on_device(
    session: &crate::session::PersistedAgentSession,
    device_id: &str,
    call: &ToolCall,
    now: u64,
) -> Result<DocumentSourceEvidence, AgentError> {
    let selectors = selection::selectors(call)?;
    if selectors.len() != 1 {
        return Err(unavailable());
    }
    let evidence = document_evidence(session, device_id, &selectors[0], now)?;
    Ok(DocumentSourceEvidence {
        reference: evidence.reference,
        sha256: (!evidence.sha256.is_empty()).then_some(evidence.sha256),
    })
}

pub(super) fn batch_source_files_on_device(
    session: &crate::session::PersistedAgentSession,
    device_id: &str,
    tools: &[&str],
    now: u64,
) -> Vec<ObjectRef> {
    let mut files = Vec::new();
    for source in session
        .conversation
        .iter()
        .filter(|message| message.role == crate::chat::ChatRole::Assistant)
        .flat_map(|message| &message.tool_calls)
        .filter(|source| tools.contains(&source.name.as_str()))
    {
        let canonical = crate::file_handles::recorded_sources(session, &source.id);
        let call = ToolCall {
            id: source.id.clone(),
            name: source.name.clone(),
            arguments_json: canonical.map_or_else(
                || source.arguments_json.clone(),
                serde_json::Value::to_string,
            ),
        };
        if let Ok(file) = batch_source_file_on_device(session, device_id, &call, now)
            && !files.contains(&file)
        {
            files.push(file);
        }
    }
    files
}

impl ResultFileRead {
    pub fn build(
        session: &crate::session::PersistedAgentSession,
        call: &ToolCall,
        destination: &desk_agent_protocol::data_lineage::DestinationIdentity,
        now: u64,
    ) -> Result<Self, AgentError> {
        Self::build_for_device(session, &session.device_id, call, destination, now)
    }

    pub fn build_for_device(
        session: &crate::session::PersistedAgentSession,
        device_id: &str,
        call: &ToolCall,
        destination: &desk_agent_protocol::data_lineage::DestinationIdentity,
        now: u64,
    ) -> Result<Self, AgentError> {
        if session.device_id.is_empty() {
            session
                .resolve_agent_action_device(Some(device_id), None)
                .map_err(|_| unavailable())?;
        } else if session.device_id != device_id {
            return Err(unavailable());
        }
        if selection::supports(&call.name) {
            let selectors = selection::selectors(call)?;
            let mut files = selectors
                .iter()
                .map(|selector| {
                    let evidence = document_evidence(session, device_id, selector, now)?;
                    Self::from_evidence(session, call, evidence, destination, now)
                })
                .collect::<Result<Vec<_>, _>>()?;
            for (index, file) in files.iter().enumerate() {
                if files[..index]
                    .iter()
                    .any(|previous| previous.file == file.file)
                {
                    return Err(unavailable());
                }
            }
            let mut first = files.remove(0);
            first.valid_until_unix_ms = files
                .iter()
                .fold(first.valid_until_unix_ms, |expiry, file| {
                    expiry.min(file.valid_until_unix_ms)
                });
            first.additional = files;
            first.tool_name = call.name.clone();
            return Ok(first);
        }
        if call.name == crate::tool_names::INSPECT_FILES {
            let arguments: serde_json::Value =
                serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?;
            let (_, desk_agent_protocol::OperationInput::ReadContext(input)) =
                crate::read_tools::build_read_operation(call)?
            else {
                return Err(unavailable());
            };
            let desk_agent_protocol::ContextKind::FileMetadataInspect(params) = input.kind else {
                return Err(unavailable());
            };
            let directory_query = params.query;
            let paginated = arguments
                .get("paginate")
                .map(|value| value.as_bool().ok_or_else(unavailable))
                .transpose()?
                .unwrap_or(false);
            if arguments.get("cursor").is_some() && !paginated {
                return Err(unavailable());
            }
            let relative_path = arguments
                .get("relative_path")
                .filter(|value| !value.is_null())
                .map(|value| {
                    let path = value.as_str().ok_or_else(unavailable)?;
                    desk_agent_protocol::computer_use::validate_relative_path(path)
                        .map_err(|_| unavailable())?;
                    Ok::<_, AgentError>(path.to_owned())
                })
                .transpose()?;
            let max_depth = arguments
                .get("max_depth")
                .filter(|value| !value.is_null())
                .map(|value| {
                    let depth = value
                        .as_u64()
                        .and_then(|v| u8::try_from(v).ok())
                        .ok_or_else(unavailable)?;
                    if !(1..=desk_agent_protocol::computer_use::MAX_INSPECT_FILES_DEPTH)
                        .contains(&depth)
                    {
                        return Err(unavailable());
                    }
                    Ok::<_, AgentError>(depth)
                })
                .transpose()?
                .unwrap_or(1);
            if (max_depth > 1 || relative_path.is_some()) && paginated {
                return Err(unavailable());
            }
            let owner = session
                .authorization_requirement()
                .and_then(|m| m.data_envelope.as_ref())
                .ok_or_else(unavailable)?;
            if !matches!(
                destination,
                desk_agent_protocol::data_lineage::DestinationIdentity::Model { .. }
            ) || !crate::model_egress::bound_to(&owner.allowed_destinations, destination)
            {
                return Err(unavailable());
            }
            let file = crate::file_scope::select_device_directory(session, device_id, call, now)
                .map_err(|_| unavailable())?;
            return Ok(Self {
                file,
                additional: vec![],
                tool_name: call.name.clone(),
                search_context: 0,
                directory_query,
                paginated,
                relative_path,
                recursive: max_depth > 1,
                text_window: None,
                text_max_bytes: desk_agent_protocol::computer_use::MAX_TEXT_READ_OUTPUT_BYTES,
                source_envelope_id: owner.envelope_id.clone(),
                valid_until_unix_ms: now.saturating_add(120_000),
            });
        }
        if call.name == crate::tool_names::SEARCH_TEXT_FILES {
            let (_, operation) =
                crate::read_tools::build_read_operation(call).map_err(|_| unavailable())?;
            let OperationInput::ReadContext(ReadContextInput {
                kind: ContextKind::FileContentSearch(params),
            }) = operation
            else {
                return Err(unavailable());
            };
            let owner = session
                .authorization_requirement()
                .and_then(|m| m.data_envelope.as_ref())
                .ok_or_else(unavailable)?;
            if !matches!(
                destination,
                desk_agent_protocol::data_lineage::DestinationIdentity::Model { .. }
            ) || !crate::model_egress::bound_to(&owner.allowed_destinations, destination)
            {
                return Err(unavailable());
            }
            let file = crate::file_scope::select_device_directory(session, device_id, call, now)
                .map_err(|_| unavailable())?;
            return Ok(Self {
                file,
                additional: vec![],
                tool_name: call.name.clone(),
                search_context: params.context_lines,
                directory_query: None,
                paginated: false,
                relative_path: params.relative_path,
                recursive: false,
                text_window: None,
                text_max_bytes: desk_agent_protocol::computer_use::MAX_TEXT_READ_OUTPUT_BYTES,
                source_envelope_id: owner.envelope_id.clone(),
                valid_until_unix_ms: now.saturating_add(120_000),
            });
        }
        if call.name == crate::tool_names::READ_TEXT_FILE {
            let args = read_window::ReadArgs::parse(call)?;
            if let Some(relative_path) = args.relative_path.clone() {
                read_result_id(call)?;
                let (window, text_max_bytes) = read_window::selection_with_max_bytes(call)?;
                let text_window = Some(window);
                let owner = session
                    .authorization_requirement()
                    .and_then(|m| m.data_envelope.as_ref())
                    .ok_or_else(unavailable)?;
                if !matches!(
                    destination,
                    desk_agent_protocol::data_lineage::DestinationIdentity::Model { .. }
                ) || !crate::model_egress::bound_to(&owner.allowed_destinations, destination)
                {
                    return Err(unavailable());
                }
                let file =
                    crate::file_scope::select_device_directory(session, device_id, call, now)
                        .map_err(|_| unavailable())?;
                return Ok(Self {
                    file,
                    additional: vec![],
                    tool_name: call.name.clone(),
                    search_context: 0,
                    directory_query: None,
                    paginated: false,
                    relative_path: Some(relative_path),
                    recursive: false,
                    text_window,
                    text_max_bytes,
                    source_envelope_id: owner.envelope_id.clone(),
                    valid_until_unix_ms: now.saturating_add(120_000),
                });
            }
        }
        let evidence = read_evidence_on_device(session, device_id, call, now)?;
        Self::from_evidence(session, call, evidence, destination, now)
    }

    fn from_evidence(
        session: &crate::session::PersistedAgentSession,
        call: &ToolCall,
        evidence: VerifiedTextFile,
        destination: &desk_agent_protocol::data_lineage::DestinationIdentity,
        now: u64,
    ) -> Result<Self, AgentError> {
        let source_id = evidence.source_envelope_id().ok_or_else(unavailable)?;
        let source = session
            .conversation
            .iter()
            .filter_map(|m| m.trusted_tool_result().data_envelope.as_ref())
            .find(|e| e.envelope_id == source_id)
            .ok_or_else(unavailable)?;
        let owner = session
            .authorization_requirement()
            .and_then(|m| m.data_envelope.as_ref())
            .ok_or_else(unavailable)?;
        // Native receipts intentionally have no pre-approved model sink. A
        // fresh owner-bound read grant authorizes re-reading the referenced
        // object; it does not replay or relabel the old receipt's contents.
        if !matches!(
            destination,
            desk_agent_protocol::data_lineage::DestinationIdentity::Model { .. }
        ) || (!source.allowed_destinations.is_empty()
            && !source
                .allowed_destinations
                .iter()
                .any(|allowed| crate::model_egress::same_recipient(allowed, destination)))
            || !crate::model_egress::bound_to(&owner.allowed_destinations, destination)
        {
            return Err(unavailable());
        }
        let expiry = desk_utils::datetime::parse_rfc3339(&evidence.reference.expires_at)
            .ok()
            .and_then(|t| u64::try_from(desk_utils::datetime::unix_millis(t)).ok())
            .ok_or_else(unavailable)?;
        // This operation obtains new bytes under a new read grant. The old
        // receipt must be valid when resolving its reference (above), but its
        // remaining model-retention window is not the new observation's TTL.
        // Hosts additionally cap this by the current read grant's expiry.
        let valid_until_unix_ms = expiry.min(now.saturating_add(120_000));
        if now == 0 || now >= valid_until_unix_ms {
            return Err(unavailable());
        }
        let (text_window, text_max_bytes) = if call.name == crate::tool_names::READ_TEXT_FILE {
            let (window, max_bytes) = read_window::selection_with_max_bytes(call)?;
            (Some(window), max_bytes)
        } else {
            (
                None,
                desk_agent_protocol::computer_use::MAX_TEXT_READ_OUTPUT_BYTES,
            )
        };
        Ok(Self {
            file: evidence.reference.clone(),
            additional: vec![],
            tool_name: call.name.clone(),
            search_context: 0,
            directory_query: None,
            paginated: false,
            relative_path: None,
            recursive: false,
            text_window,
            text_max_bytes,
            source_envelope_id: source_id.into(),
            valid_until_unix_ms,
        })
    }
    pub fn resource_scope(&self) -> Vec<String> {
        fresh_object_resource_scope(&self.files())
    }
    pub fn files(&self) -> Vec<ObjectRef> {
        std::iter::once(self.file.clone())
            .chain(self.additional.iter().map(|file| file.file.clone()))
            .collect()
    }
    pub fn reference(&self) -> &ObjectRef {
        &self.file
    }
    pub fn bind(&self, input: &mut OperationInput) -> Result<(), AgentError> {
        if selection::supports(&self.tool_name) {
            let OperationInput::ReadContext(ReadContextInput { kind }) = input else {
                return Err(unavailable());
            };
            match kind {
                ContextKind::SpreadsheetFileInspect(params) => {
                    params.files = self.files();
                    params.max_workbooks = params.max_workbooks.min(32);
                    params.max_bytes = params.max_bytes.min(32 * 1024);
                }
                ContextKind::SpreadsheetMergePreview(params) => {
                    params.files = self.files();
                    params.max_bytes = params.max_bytes.min(32 * 1024);
                }
                ContextKind::DocumentPreview(params) => {
                    params.file = self.file.clone();
                }
                ContextKind::SpreadsheetCopyInspect(params) => {
                    params.file = Some(self.file.clone());
                    params.max_bytes = params.max_bytes.min(32 * 1024);
                }
                ContextKind::DocumentCopyInspect(params)
                | ContextKind::PresentationCopyInspect(params) => {
                    params.file = Some(self.file.clone());
                    params.max_bytes = params.max_bytes.min(32 * 1024);
                }
                _ => return Err(unavailable()),
            }
            return Ok(());
        }
        if let OperationInput::ReadContext(ReadContextInput {
            kind: ContextKind::FileMetadataInspect(params),
        }) = input
        {
            if self.tool_name != crate::tool_names::INSPECT_FILES
                || self.file.object_kind != ObjectKind::Directory
            {
                return Err(unavailable());
            }
            params.roots = vec![self.file.clone()];
            params.enumerate_directories = true;
            params.max_bytes = params.max_bytes.min(65_536);
            params.max_entries = params.max_entries.min(256);
            return Ok(());
        }
        if let OperationInput::ReadContext(ReadContextInput {
            kind: ContextKind::FileContentSearch(params),
        }) = input
        {
            if self.tool_name != crate::tool_names::SEARCH_TEXT_FILES
                || self.file.object_kind != ObjectKind::Directory
            {
                return Err(unavailable());
            }
            params.directory = self.file.clone();
            params.max_bytes = params
                .max_bytes
                .min(desk_agent_protocol::computer_use::MAX_TEXT_READ_OUTPUT_BYTES);
            params.max_matches = params
                .max_matches
                .min(desk_agent_protocol::computer_use::MAX_FILE_SEARCH_MATCHES);
            return Ok(());
        }
        let OperationInput::ReadContext(ReadContextInput {
            kind: ContextKind::FileContentRead(params),
        }) = input
        else {
            return Err(unavailable());
        };
        if let Some(relative_path) = &self.relative_path {
            if self.tool_name != crate::tool_names::READ_TEXT_FILE
                || self.file.object_kind != ObjectKind::Directory
            {
                return Err(unavailable());
            }
            params.file = None;
            params.directory = Some(self.file.clone());
            params.relative_path = Some(relative_path.clone());
        } else {
            if self.file.object_kind != ObjectKind::File {
                return Err(unavailable());
            }
            params.file = Some(self.file.clone());
            params.directory = None;
            params.relative_path = None;
        }
        params.max_bytes = params
            .max_bytes
            .min(desk_agent_protocol::computer_use::MAX_TEXT_READ_OUTPUT_BYTES);
        Ok(())
    }
    pub fn validate_output(&self, output: &crate::seam::ToolRunOutput) -> Result<(), AgentError> {
        if selection::supports(&self.tool_name) {
            if output.image_data_url.is_some() || output.content.len() > 32 * 1024 {
                return Err(unavailable());
            }
            let desk_agent_protocol::OperationOutput::ReadContext(result) =
                serde_json::from_str(&output.content).map_err(|_| unavailable())?
            else {
                return Err(unavailable());
            };
            use desk_agent_protocol::ReadContextOutput::*;
            match (self.tool_name.as_str(), result) {
                (crate::tool_names::INSPECT_SPREADSHEETS, SpreadsheetFileInspect(result))
                    if result.workbooks.len() <= self.files().len() =>
                {
                    return Ok(());
                }
                (crate::tool_names::PREVIEW_SPREADSHEET_MERGE, SpreadsheetMergePreview(result))
                    if result.input_digests_sha256.len() <= self.files().len() =>
                {
                    return Ok(());
                }
                (crate::tool_names::PREVIEW_DOCUMENT, DocumentPreview(result))
                    if result.source_digest_sha256.len() == 64
                        && result.page_count > 0
                        && !result.preview_id.is_empty() =>
                {
                    return Ok(());
                }
                ("inspect_spreadsheet_cell", SpreadsheetCopyInspect(result))
                | ("inspect_document_file", DocumentCopyInspect(result))
                | ("inspect_presentation_file", PresentationCopyInspect(result))
                    if result
                        .batch_source
                        .as_ref()
                        .is_some_and(|source| source.file == self.file) =>
                {
                    return Ok(());
                }
                _ => return Err(unavailable()),
            }
        }
        if output.image_data_url.is_some() {
            return Err(unavailable());
        }
        match self.tool_name.as_str() {
            crate::tool_names::INSPECT_FILES => {
                if self.file.object_kind != ObjectKind::Directory {
                    return Err(unavailable());
                }
                let desk_agent_protocol::OperationOutput::ReadContext(
                    desk_agent_protocol::ReadContextOutput::FileMetadataInspect(metadata),
                ) = serde_json::from_str(&output.content).map_err(|_| unavailable())?
                else {
                    return Err(unavailable());
                };
                let matcher = self
                    .directory_query
                    .as_ref()
                    .map(crate::search_matcher::DirectoryMatcher::build)
                    .transpose()?;
                let browse_mode = self.recursive || self.relative_path.is_some();
                if metadata.entries.len() != 1
                    || metadata.entries[0].object_ref != self.file
                    || metadata.directory_entries.len() > 256
                    || (self.paginated
                        && metadata
                            .pagination_id
                            .as_deref()
                            .is_none_or(|id| id.is_empty() || id.len() > 128 || !id.is_ascii()))
                    || (self.paginated
                        && metadata.pagination_consistency.as_deref() != Some("best_effort"))
                    || (self.paginated && metadata.truncated != metadata.next_cursor.is_some())
                    || (!self.paginated
                        && (metadata.pagination_id.is_some()
                            || metadata.pagination_consistency.is_some()
                            || metadata.next_cursor.is_some()))
                    || metadata.next_cursor.as_ref().is_some_and(|cursor| {
                        cursor.is_empty() || cursor.len() > 128 || !cursor.is_ascii()
                    })
                    || metadata.directory_entries.iter().any(|entry| {
                        let candidate = if browse_mode {
                            entry.relative_path.as_deref()
                        } else {
                            entry.exact_name.as_deref()
                        };
                        matcher.as_ref().is_some_and(|m| {
                            candidate.is_none_or(|path| {
                                !m.matches(path)
                                    || !entry.display_name.chars().eq(path
                                        .rsplit('/')
                                        .next()
                                        .unwrap_or(path)
                                        .chars()
                                        .take(512))
                            })
                        }) || entry.parent_snapshot_id != self.file.snapshot_id
                            || entry.object_ref.as_ref().is_some_and(|r| {
                                r.object_kind != ObjectKind::File || entry.is_directory
                            })
                            || (browse_mode
                                && (entry.object_ref.is_some()
                                    || entry.exact_name.is_some()
                                    || entry.relative_path.as_deref().is_none_or(|path| {
                                        desk_agent_protocol::computer_use::validate_relative_path(
                                            path,
                                        )
                                        .is_err()
                                    })))
                    })
                {
                    return Err(unavailable());
                }
                Ok(())
            }
            crate::tool_names::SEARCH_TEXT_FILES => {
                if self.file.object_kind != ObjectKind::Directory {
                    return Err(unavailable());
                }
                let desk_agent_protocol::OperationOutput::ReadContext(
                    desk_agent_protocol::ReadContextOutput::FileContentSearch(search),
                ) = serde_json::from_str(&output.content).map_err(|_| unavailable())?
                else {
                    return Err(unavailable());
                };
                let total_matches: usize =
                    search.files.iter().map(|group| group.matches.len()).sum();
                if search.directory_snapshot_id != self.file.snapshot_id
                    || search.files_matched as usize != search.files.len()
                    || total_matches
                        > desk_agent_protocol::computer_use::MAX_FILE_SEARCH_MATCHES as usize
                    || search.files.iter().any(|group| {
                        group.matches.is_empty()
                            || desk_agent_protocol::computer_use::validate_relative_path(
                                &group.relative_path,
                            )
                            .is_err()
                            || group.matches.iter().any(|hit| {
                                let Some(before) = hit.line.checked_sub(hit.start_line) else {
                                    return true;
                                };
                                let newlines = hit.text.matches('\n').count() as u64;
                                hit.start_line == 0
                                    || before > self.search_context as u64
                                    || before > newlines
                                    || newlines - before > self.search_context as u64
                                    || hit.start_line.checked_add(newlines).is_none()
                            })
                    })
                {
                    return Err(unavailable());
                }
                Ok(())
            }
            _ => {
                let desk_agent_protocol::OperationOutput::ReadContext(
                    desk_agent_protocol::ReadContextOutput::FileContentRead(read),
                ) = serde_json::from_str(&output.content).map_err(|_| unavailable())?
                else {
                    return Err(unavailable());
                };
                let window = self.text_window.as_ref().ok_or_else(unavailable)?;
                let target_ok = if let Some(expected_rel) = &self.relative_path {
                    self.file.object_kind == ObjectKind::Directory
                        && read.file.object_kind == ObjectKind::File
                        && !read.file.token.is_empty()
                        && read.relative_path.as_deref() == Some(expected_rel.as_str())
                } else {
                    read.file == self.file && read.relative_path.is_none()
                };
                if !target_ok
                    || read_window::validate_output(window, self.text_max_bytes, &read).is_err()
                {
                    return Err(unavailable());
                }
                Ok(())
            }
        }
    }
}

pub struct TextMutationPreflight {
    capability: CapabilityDescriptor,
    provider_id: String,
    surface: ProductSurface,
    operation_scope: Vec<String>,
    target: ObjectRef,
    action: FilePatchAction,
    canonical_input_json: String,
    canonical_input_digest_sha256: String,
    resource_scope: Vec<String>,
    valid_until_unix_ms: u64,
}

impl TextMutationPreflight {
    pub fn from_session(
        session: &crate::session::PersistedAgentSession,
        surface: ProductSurface,
        call: &ToolCall,
        now_unix_ms: u64,
    ) -> Result<Self, AgentError> {
        Self::from_device_session(session, &session.device_id, surface, call, now_unix_ms)
    }

    pub fn from_device_session(
        session: &crate::session::PersistedAgentSession,
        device_id: &str,
        surface: ProductSurface,
        call: &ToolCall,
        now_unix_ms: u64,
    ) -> Result<Self, AgentError> {
        let mut result = if call.name == RESTORE_CHANGES_TOOL {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "restoring command changes needs the device's current execution policy",
                false,
                true,
            ));
        } else {
            Self::from_file_version(session, device_id, call, now_unix_ms)?
        };
        if !matches!(
            surface,
            ProductSurface::OssPersonalOwner | ProductSurface::ManagerPersonalOwner
        ) || !result.capability.wire.surfaces.contains(&surface)
        {
            return Err(unavailable());
        }
        result.surface = surface;
        Ok(result)
    }

    /// Preflight of `restore_changes`. `commands_enabled` is whether
    /// the target device's current trusted command policy allows commands;
    /// without it a working-directory root cannot be restored.
    pub fn restore_changes(
        session: &crate::session::PersistedAgentSession,
        device_id: &str,
        surface: ProductSurface,
        call: &ToolCall,
        commands_enabled: bool,
        now_unix_ms: u64,
    ) -> Result<Self, AgentError> {
        Self::restore_for(
            session,
            device_id,
            surface,
            call,
            commands_enabled,
            now_unix_ms,
            false,
        )
    }

    /// Recheck each frozen root immediately before dispatch. The approved scope
    /// and exact input stay intact even when the wire action omits revoked roots.
    pub fn restore_dispatch(
        session: &crate::session::PersistedAgentSession,
        device_id: &str,
        surface: ProductSurface,
        call: &ToolCall,
        commands_enabled: bool,
        now_unix_ms: u64,
    ) -> Result<Self, AgentError> {
        Self::restore_for(
            session,
            device_id,
            surface,
            call,
            commands_enabled,
            now_unix_ms,
            true,
        )
    }

    fn restore_for(
        session: &crate::session::PersistedAgentSession,
        device_id: &str,
        surface: ProductSurface,
        call: &ToolCall,
        commands_enabled: bool,
        now_unix_ms: u64,
        dispatch: bool,
    ) -> Result<Self, AgentError> {
        let mut result = restore_changes::build(
            session,
            device_id,
            call,
            commands_enabled,
            now_unix_ms,
            dispatch,
        )?;
        if !matches!(
            surface,
            ProductSurface::OssPersonalOwner | ProductSurface::ManagerPersonalOwner
        ) || !result.capability.wire.surfaces.contains(&surface)
        {
            return Err(unavailable());
        }
        result.surface = surface;
        Ok(result)
    }

    /// Whether a registry's command policy for `device_id` allows commands,
    /// the trusted input of [`Self::restore_changes`].
    pub fn restore_commands_enabled(
        registry: &crate::provider_registry::ProviderRegistry,
        device_id: &str,
    ) -> bool {
        registry
            .command_policy()
            .is_some_and(|policy| policy.target_device_id == device_id && policy.commands_enabled)
    }

    fn from_file_version(
        session: &crate::session::PersistedAgentSession,
        device_id: &str,
        call: &ToolCall,
        now_unix_ms: u64,
    ) -> Result<Self, AgentError> {
        let args: serde_json::Value =
            serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?;
        let id = args
            .get("file_result_call_id")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(unavailable)?;
        let selector = ToolCall {
            id: call.id.clone(),
            name: crate::tool_names::READ_TEXT_FILE.into(),
            arguments_json: serde_json::json!({"file_result_call_id":id}).to_string(),
        };
        let evidence = read_evidence_on_device(session, device_id, &selector, now_unix_ms)?;
        if let Some(message_id) = args
            .get("version_message_id")
            .and_then(serde_json::Value::as_str)
        {
            let alias = session
                .ui_references
                .file_alias_for_message(message_id, None)
                .ok_or_else(unavailable)?;
            let binding = crate::file_handles::file(session, alias, device_id, now_unix_ms)?;
            if binding
                .version
                .as_ref()
                .map(|version| version.message_id.as_str())
                != Some(message_id)
                || args["directory_request_id"] != binding.directory_request_id
                || !session.conversation.iter().any(|m| {
                    m.message_id == message_id
                        && m.tool_call_id.as_deref() == Some(id)
                        && m.trusted_tool_result()
                            .data_envelope
                            .as_ref()
                            .map(|e| e.envelope_id.as_str())
                            == evidence.source_envelope_id()
                })
            {
                return Err(unavailable());
            }
        }
        Self::build_on_device(session, device_id, call, &evidence, now_unix_ms)
    }

    pub fn required_capability(&self) -> Capability {
        self.capability.required_capability
    }

    pub fn grant_call<'a>(
        &'a self,
        subject: &'a ProviderCallSubject<'_>,
    ) -> Result<CapabilityGrantCall<'a>, AgentError> {
        crate::agent_policy::require_current_policy(subject.policy_revision)?;
        if subject.readiness_revision == 0
            || subject.now_unix_ms == 0
            || subject.now_unix_ms >= self.valid_until_unix_ms
            || [subject.actor_id, subject.run_id, subject.target_device_id]
                .iter()
                .any(|id| id.trim().is_empty())
        {
            return Err(unavailable());
        }
        Ok(CapabilityGrantCall {
            actor_id: subject.actor_id,
            run_id: subject.run_id,
            input_revision: subject.input_revision,
            surface: self.surface,
            target_device_id: subject.target_device_id,
            target_session_id: None,
            provider_id: &self.provider_id,
            capability_id: &self.capability.wire.capability_id,
            tool_name: &self.capability.wire.tool_name,
            tool_schema_version: self.capability.wire.input_schema_version,
            effect: self.capability.wire.effect,
            risk_tier: CapabilityRiskTier::R3,
            resource_scope: &self.resource_scope,
            operation_scope: &self.operation_scope,
            export_destinations: &[],
            envelope_ids: &[],
            canonical_input_digest_sha256: &self.canonical_input_digest_sha256,
            byte_count: self.canonical_input_json.len() as u64,
            item_count: 1,
            policy_revision: subject.policy_revision,
            readiness_revision: subject.readiness_revision,
            now_unix_ms: subject.now_unix_ms,
        })
    }
    pub fn target(&self) -> &ObjectRef {
        &self.target
    }
    pub fn action(&self) -> &FilePatchAction {
        &self.action
    }
    pub fn canonical_input_json(&self) -> &str {
        &self.canonical_input_json
    }
    pub fn canonical_input_digest_sha256(&self) -> &str {
        &self.canonical_input_digest_sha256
    }
    pub fn resource_scope(&self) -> &[String] {
        &self.resource_scope
    }
    pub fn valid_until_unix_ms(&self) -> u64 {
        self.valid_until_unix_ms
    }
    pub fn supports(tool: &str) -> bool {
        matches!(tool, UPDATE_TEXT_TOOL | DELETE_TEXT_TOOL)
    }
    /// Device file mutations approved once for an exact input at R3: the
    /// text tools and `restore_changes`.
    pub fn is_exact_r3_file_mutation(tool: &str) -> bool {
        Self::supports(tool) || tool == RESTORE_CHANGES_TOOL
    }
    /// Tools whose input names a file version and selects its directory. A
    /// restore instead inherits the directory of the operation it undoes.
    pub(crate) fn selects_directory(tool: &str) -> bool {
        matches!(tool, UPDATE_TEXT_TOOL | DELETE_TEXT_TOOL)
    }

    pub fn build(
        session: &crate::session::PersistedAgentSession,
        call: &ToolCall,
        evidence: &VerifiedTextFile,
        now_unix_ms: u64,
    ) -> Result<Self, AgentError> {
        Self::build_on_device(session, &session.device_id, call, evidence, now_unix_ms)
    }

    pub fn build_on_device(
        session: &crate::session::PersistedAgentSession,
        device_id: &str,
        call: &ToolCall,
        evidence: &VerifiedTextFile,
        now_unix_ms: u64,
    ) -> Result<Self, AgentError> {
        let registry = crate::ai_agent::ai_agent_provider_registry();
        let capability = registry
            .capability_for_tool(&call.name)
            .ok_or_else(unavailable)?;
        let provider = registry
            .provider_for_capability(&capability.wire.capability_id)
            .ok_or_else(unavailable)?;
        if now_unix_ms == 0 {
            return Err(unavailable());
        }
        let canonical_input_json = canonical_tool_permission_input_json(
            &call.name,
            serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?,
        )
        .map_err(|_| unavailable())?;
        check_input_budget(&canonical_input_json)?;
        let directory =
            crate::file_scope::select_device_directory(session, device_id, call, now_unix_ms)
                .map_err(|_| unavailable())?;
        let (result_id, expected_sha256, selector, action) = match call.name.as_str() {
            UPDATE_TEXT_TOOL => {
                let args: UpdateArgs =
                    serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?;
                let action = FilePatchAction::UpdateText {
                    directory: directory.clone(),
                    expected_sha256: args.expected_sha256.clone(),
                    change: args.change,
                };
                (
                    args.file_result_call_id,
                    args.expected_sha256,
                    args.directory_request_id,
                    action,
                )
            }
            DELETE_TEXT_TOOL => {
                let args: DeleteArgs =
                    serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?;
                let action = FilePatchAction::DeleteText {
                    directory: directory.clone(),
                    expected_sha256: args.expected_sha256.clone(),
                };
                (
                    args.file_result_call_id,
                    args.expected_sha256,
                    args.directory_request_id,
                    action,
                )
            }
            _ => return Err(unavailable()),
        };
        if result_id != evidence.result_call_id
            || expected_sha256 != evidence.sha256
            || selector
                .as_ref()
                .is_some_and(|id| id.is_empty() || id.len() > 256)
        {
            return Err(unavailable());
        }
        action.validate_text_mutation().map_err(|_| unavailable())?;
        let expiry = |reference: &ObjectRef| {
            if reference.object_kind == ObjectKind::Directory {
                return Ok(u64::MAX);
            }
            desk_utils::datetime::parse_rfc3339(&reference.expires_at)
                .ok()
                .and_then(|time| u64::try_from(desk_utils::datetime::unix_millis(time)).ok())
                .filter(|time| *time > now_unix_ms)
                .ok_or_else(unavailable)
        };
        let valid_until_unix_ms = expiry(&directory)?.min(expiry(&evidence.reference)?);
        Ok(Self {
            capability: capability.clone(),
            provider_id: provider.wire.provider_id.clone(),
            surface: ProductSurface::OssPersonalOwner,
            operation_scope: canonical_compiled_scope(
                &capability.wire.authorization_hint.resources,
                capability.wire.effect,
            )
            .ok_or_else(unavailable)?
            .operations,
            target: evidence.reference.clone(),
            action,
            canonical_input_digest_sha256: format!(
                "{:x}",
                Sha256::digest(canonical_input_json.as_bytes())
            ),
            canonical_input_json,
            resource_scope: fresh_object_resource_scope(&[directory, evidence.reference.clone()]),
            valid_until_unix_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_scope::{DirectoryConsentSource, DirectoryProposal};
    use crate::session::{AgentSessionSurface, PersistedAgentSession};
    use desk_agent_protocol::AgentScope;

    pub(super) fn root_directory() -> ObjectRef {
        ObjectRef {
            token: "root".into(),
            snapshot_id: "root-snapshot".into(),
            object_kind: ObjectKind::Directory,
            expires_at: String::new(),
        }
    }

    pub(super) fn fixture() -> (PersistedAgentSession, VerifiedTextFile, ToolCall) {
        let mut session = PersistedAgentSession::new(
            "conversation",
            "owner",
            "device",
            1,
            AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-09-05T00:00:00Z",
        );
        session.adopt_client_metadata(Some("client"), AgentSessionSurface::AiAgent);
        session.input_revision = 1;
        session.focus_epoch.input_revision = 1;
        session.capability_disclosure.reset_for_input(1);
        let subject = session
            .file_scope_subject("owner", "device", "conversation")
            .unwrap();
        session
            .file_scope
            .propose(
                &subject,
                0,
                DirectoryProposal {
                    source_directory_handle: None,
                    request_id: "directory".into(),
                    requested_path: "/private/tmp/text-test".into(),
                    canonical_path: "/private/tmp/text-test".into(),
                    purpose: "requested text changes".into(),
                    source: DirectoryConsentSource::ModelProposal,
                    directory: root_directory(),
                },
                1,
            )
            .unwrap();
        session
            .file_scope
            .decide(&subject, 1, "directory", true, 1)
            .unwrap();
        let evidence = VerifiedTextFile::from_read(
            "read-call",
            &FileContentReadOutput {
                segments: vec![],
                file: ObjectRef {
                    token: "file".into(),
                    snapshot_id: "file-snapshot".into(),
                    object_kind: ObjectKind::File,
                    expires_at: "2099-01-01T00:00:00Z".into(),
                },
                relative_path: None,
                display_name: "notes.txt".into(),
                content_utf8: "old".into(),
                byte_len: 3,
                sha256: format!("{:x}", Sha256::digest(b"old")),
                total_lines: 1,
                start_line: 1,
                end_line: 1,
                truncated: false,
                next_start_byte: None,
                matches: vec![],
            },
        )
        .unwrap();
        let call = ToolCall { id: "update-call".into(), name: UPDATE_TEXT_TOOL.into(), arguments_json: serde_json::json!({
            "directory_request_id": "directory", "file_result_call_id": "read-call", "expected_sha256": evidence.sha256,
            "change": {"kind": "write", "content_utf8": "new"}
        }).to_string() };
        (session, evidence, call)
    }

    fn with_change(call: &ToolCall, change: serde_json::Value) -> ToolCall {
        let mut input: serde_json::Value = serde_json::from_str(&call.arguments_json).unwrap();
        input["change"] = change;
        ToolCall {
            arguments_json: input.to_string(),
            ..call.clone()
        }
    }

    #[test]
    fn canonical_input_budget_counts_worst_case_escaping_once() {
        use crate::dynamic_run::MAX_PERMISSION_EXACT_INPUT_BYTES;
        let (session, evidence, call) = fixture();
        let canonical = |call: &ToolCall| {
            canonical_tool_permission_input_json(
                UPDATE_TEXT_TOOL,
                serde_json::from_str(&call.arguments_json).unwrap(),
            )
            .unwrap()
        };
        let empty = canonical(&with_change(
            &call,
            serde_json::json!({"kind":"write","content_utf8":""}),
        ))
        .len();
        let fits = with_change(
            &call,
            serde_json::json!({"kind":"write","content_utf8":"a".repeat(MAX_PERMISSION_EXACT_INPUT_BYTES - empty)}),
        );
        assert_eq!(canonical(&fits).len(), MAX_PERMISSION_EXACT_INPUT_BYTES);
        assert!(TextMutationPreflight::build(&session, &fits, &evidence, 1).is_ok());
        let over = with_change(
            &call,
            serde_json::json!({"kind":"write","content_utf8":"a".repeat(MAX_PERMISSION_EXACT_INPUT_BYTES - empty + 1)}),
        );
        assert!(TextMutationPreflight::build(&session, &over, &evidence, 1).is_err());
        // Control characters escape to six bytes each: 11,000 raw bytes in
        // edits exceed the budget although every field is far below its own
        // limit, and the error explains how to proceed.
        let escaped = with_change(
            &call,
            serde_json::json!({"kind":"edit","edits":[
                {"old_text":"old","new_text":"\u{1}".repeat(5_500)},
                {"old_text":"x","new_text":"\u{1}".repeat(5_500)}
            ]}),
        );
        assert!(escaped.arguments_json.len() > MAX_PERMISSION_EXACT_INPUT_BYTES);
        let error = TextMutationPreflight::build(&session, &escaped, &evidence, 1)
            .err()
            .unwrap();
        assert_eq!(error.kind, AgentErrorKind::InvalidInput);
        assert!(error.message.contains("Split the change"));
    }

    #[test]
    fn omitted_replace_all_and_explicit_default_bind_the_same_approval() {
        let (session, evidence, call) = fixture();
        let digest = |edit: serde_json::Value| {
            TextMutationPreflight::build(
                &session,
                &with_change(&call, serde_json::json!({"kind":"edit","edits":[edit]})),
                &evidence,
                1,
            )
            .unwrap()
            .canonical_input_digest_sha256()
            .to_owned()
        };
        let omitted = digest(serde_json::json!({"old_text":"old","new_text":"new"}));
        assert_eq!(
            omitted,
            digest(serde_json::json!({"old_text":"old","new_text":"new","replace_all":false}))
        );
        assert_ne!(
            omitted,
            digest(serde_json::json!({"old_text":"old","new_text":"new","replace_all":true}))
        );
        // The permission planner canonicalizes the omitted form identically.
        let mut exact: serde_json::Value = serde_json::from_str(
            &with_change(
                &call,
                serde_json::json!({"kind":"edit","edits":[{"old_text":"old","new_text":"new"}]}),
            )
            .arguments_json,
        )
        .unwrap();
        crate::model_input::fill_versions(UPDATE_TEXT_TOOL, &mut exact);
        assert_eq!(
            format!(
                "{:x}",
                Sha256::digest(
                    canonical_tool_permission_input_json(UPDATE_TEXT_TOOL, exact)
                        .unwrap()
                        .as_bytes()
                )
            ),
            omitted
        );
    }

    #[test]
    fn metadata_mutation_permission_is_rejected_before_owner_card() {
        let (mut session, _, _) = fixture();
        session
            .conversation
            .push(crate::chat::ChatMessage::agent_tool_calls(
                "metadata-request",
                "Inspect the directory",
                vec![crate::chat::ToolCallRef {
                    id: "metadata-call".into(),
                    name: "inspect_files".into(),
                    arguments_json: "{}".into(),
                }],
            ));
        for tool in [UPDATE_TEXT_TOOL, DELETE_TEXT_TOOL] {
            let input = serde_json::json!({"file_result_call_id":"metadata-call", "expected_sha256":"a".repeat(64)}).to_string();
            let error =
                validate_mutation_permission_input(&session, tool, Some(&input), 1000).unwrap_err();
            assert!(error.safe_for_model);
            assert!(error.message.contains("read_text_file and its file handle"));
            assert!(error.message.contains("No approval card was created"));
        }
    }

    #[test]
    fn mutation_binding_includes_directory_file_version_and_exact_content() {
        let (mut session, evidence, mut call) = fixture();
        let plan = TextMutationPreflight::build(&session, &call, &evidence, 1).unwrap();
        assert_eq!(plan.resource_scope().len(), 2);
        assert_eq!(
            ComputerActionKind::File(plan.action().clone()).required_capability(),
            Capability::FilePatchConfirmed
        );
        assert!(session.scope_snapshot.granted.is_empty());
        let original_digest = plan.canonical_input_digest_sha256().to_string();
        let mut input: serde_json::Value = serde_json::from_str(&call.arguments_json).unwrap();
        input["change"]["content_utf8"] = "different".into();
        call.arguments_json = input.to_string();
        assert_ne!(
            TextMutationPreflight::build(&session, &call, &evidence, 1)
                .unwrap()
                .canonical_input_digest_sha256(),
            original_digest
        );
        input["file_result_call_id"] = "other-conversation-call".into();
        call.arguments_json = input.to_string();
        assert!(TextMutationPreflight::build(&session, &call, &evidence, 1).is_err());
        input["file_result_call_id"] = "read-call".into();
        call.arguments_json = input.to_string();
        let subject = session
            .file_scope_subject("owner", "device", "conversation")
            .unwrap();
        session.file_scope.revoke(&subject, 2, "directory").unwrap();
        assert!(TextMutationPreflight::build(&session, &call, &evidence, 1).is_err());
    }

    #[test]
    fn read_evidence_checks_whole_content_and_binds_window_versions() {
        let mut output = FileContentReadOutput {
            segments: vec![],
            file: ObjectRef {
                token: "file".into(),
                snapshot_id: "snapshot".into(),
                expires_at: "2099-01-01T00:00:00Z".into(),
                object_kind: ObjectKind::File,
            },
            relative_path: None,
            display_name: "notes.txt".into(),
            content_utf8: "完整".into(),
            byte_len: 6,
            sha256: format!("{:x}", Sha256::digest("完整".as_bytes())),
            total_lines: 1,
            start_line: 1,
            end_line: 1,
            truncated: false,
            next_start_byte: None,
            matches: vec![],
        };
        let whole = VerifiedTextFile::from_read("read-call", &output).unwrap();
        assert_eq!(whole.file_name(), "notes.txt");
        // A window of a larger file binds the device digest as its version.
        output.byte_len = 100;
        output.truncated = true;
        output.sha256 = "b".repeat(64);
        assert_eq!(
            VerifiedTextFile::from_read("read-call", &output)
                .unwrap()
                .sha256(),
            "b".repeat(64)
        );
        // Complete content must hash to the reported digest.
        output.byte_len = 6;
        output.truncated = false;
        assert!(VerifiedTextFile::from_read("read-call", &output).is_err());
        output.byte_len = 3;
        assert!(VerifiedTextFile::from_read("read-call", &output).is_err());
        output.byte_len = MAX_TEXT_FILE_BYTES + 1;
        assert!(VerifiedTextFile::from_read("read-call", &output).is_err());
    }

    #[test]
    fn unknown_receipt_preserves_recovery_without_claiming_success_or_new_file() {
        use desk_agent_protocol::computer_use::{
            ComputerActionCompleted, ComputerActionOutput, ComputerActionResultClass as Class,
            ComputerActionStepFact, TextFileMutationOutput,
        };
        let (session, evidence, call) = fixture();
        let plan = TextMutationPreflight::build(&session, &call, &evidence, 1).unwrap();
        let action = ComputerActionKind::File(plan.action().clone());
        let mut completed = ComputerActionCompleted {
            work_id: "work".into(),
            action_request_id: "action".into(),
            execution_generation: "generation".into(),
            result: Class::OutcomeUnknown,
            facts: vec![ComputerActionStepFact {
                index: 0,
                changed: true,
                verified: false,
                summary: "retained recovery".into(),
            }],
            message: Some("do not retry".into()),
            output: Some(ComputerActionOutput::TextFileMutation(
                TextFileMutationOutput {
                    operation: desk_agent_protocol::computer_use::TextFileMutationOperation::Update,
                    original: evidence.reference.clone(),
                    directory: root_directory(),
                    original_file_name: "notes.txt".into(),
                    original_size_bytes: 3,
                    original_sha256: Some(evidence.sha256.clone()),
                    updated_sha256: None,
                    recovery: desk_agent_protocol::computer_use::FileRecoveryDescriptor {
                        recovery_id: "a".repeat(64),
                        created_at_unix_ms: 1,
                        expires_at_unix_ms: 1000,
                        cleanup_pending: false,
                    },
                    verified: false,
                    updated_file: None,
                },
            )),
        };
        assert!(validate_completion(plan.target(), &action, &completed).is_ok());
        assert!(
            unknown_text_recovery_receipt(&serde_json::to_string(&completed).unwrap()).is_some()
        );
        completed.result = Class::Verified;
        assert!(
            unknown_text_recovery_receipt(&serde_json::to_string(&completed).unwrap()).is_none()
        );
        assert!(validate_completion(plan.target(), &action, &completed).is_err());
        // A missing reference is a maintenance failure, not a failed mutation.
        let mut succeeded = completed.clone();
        succeeded.facts[0].verified = true;
        if let Some(ComputerActionOutput::TextFileMutation(receipt)) = &mut succeeded.output {
            receipt.verified = true;
        }
        assert!(validate_completion(plan.target(), &action, &succeeded).is_ok());
        completed.result = Class::OutcomeUnknown;
        let Some(ComputerActionOutput::TextFileMutation(receipt)) = &mut completed.output else {
            panic!()
        };
        receipt.original.token = "different-target".into();
        assert!(validate_completion(plan.target(), &action, &completed).is_err());
    }

    #[test]
    fn history_resolution_accepts_only_same_conversation_device_evidence() {
        use crate::chat::{ChatMessage, ChatRole, ToolCallRef};
        use desk_agent_protocol::data_lineage::{
            ContentRef, DataEnvelope, DataProvenance, RetentionBoundary, Sensitivity,
        };
        let (mut session, evidence, _) = fixture();
        session.bind_agent_input_targets(&[]).unwrap();
        let output = FileContentReadOutput {
            segments: vec![],
            file: evidence.reference,
            relative_path: None,
            display_name: "notes.txt".into(),
            content_utf8: "old".into(),
            byte_len: 3,
            sha256: evidence.sha256,
            total_lines: 1,
            start_line: 1,
            end_line: 1,
            truncated: false,
            next_start_byte: None,
            matches: vec![],
        };
        let text = serde_json::to_string(&desk_agent_protocol::OperationOutput::ReadContext(
            desk_agent_protocol::ReadContextOutput::FileContentRead(output),
        ))
        .unwrap();
        let hash = format!("{:x}", Sha256::digest(text.as_bytes()));
        let registry = crate::ai_agent::ai_agent_provider_registry();
        let cap = registry.capability_for_tool("read_text_file").unwrap();
        let provider = registry
            .provider_for_capability(&cap.wire.capability_id)
            .unwrap();
        let mut parent = ChatMessage::text("proposal", ChatRole::Assistant, "");
        parent.tool_calls.push(ToolCallRef {
            id: "read-call".into(),
            name: "read_text_file".into(),
            arguments_json: "{}".into(),
        });
        let mut result = ChatMessage::tool_result("receipt", "read-call", text.clone());
        result.data_envelope = Some(DataEnvelope {
            schema_version: desk_agent_protocol::data_lineage::DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: "device-result".into(),
            content: ContentRef::ImmutableBlob {
                blob_id: "receipt-blob".into(),
                sha256: hash.clone(),
                size_bytes: text.len() as u64,
                media_type: "application/json".into(),
            },
            provenance: DataProvenance {
                source_provider_id: provider.wire.provider_id.clone(),
                source_tool_name: "read_text_file".into(),
                source_object_id: Some("device:read-call".into()),
                source_envelope_ids: vec![],
            },
            sensitivity: Sensitivity::Sensitive,
            allowed_destinations: vec![],
            retention: RetentionBoundary {
                expires_at_unix_ms: None,
                delete_with_run: true,
            },
        });
        session.conversation = vec![parent, result];
        assert!(resolve_file_result(&session, "read-call", 1).is_ok());
        let destination = desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            connection_id: "test".into(),
            connection_revision: 1,
            model_id: "test".into(),
            profile_revision: 1,
        };
        let call = ToolCall {
            id: "next-read".into(),
            name: "read_text_file".into(),
            arguments_json: serde_json::json!({"file_result_call_id":"read-call"}).to_string(),
        };
        assert!(ResultFileRead::build(&session, &call, &destination, 1).is_err());
        session.conversation[1]
            .data_envelope
            .as_mut()
            .unwrap()
            .allowed_destinations = vec![destination.clone()];
        let mut owner = ChatMessage::text("owner", ChatRole::User, "Read the resulting file");
        owner.data_envelope = session.conversation[1].data_envelope.clone();
        session.conversation.push(owner);
        let read = ResultFileRead::build(&session, &call, &destination, 1).unwrap();
        let (_, mut input) = crate::read_tools::build_read_operation(&call).unwrap();
        read.bind(&mut input).unwrap();
        let OperationInput::ReadContext(ReadContextInput {
            kind: ContextKind::FileContentRead(params),
        }) = input
        else {
            panic!()
        };
        assert_eq!(
            params.file,
            Some(
                resolve_file_result(&session, "read-call", 1)
                    .unwrap()
                    .reference
            )
        );
        assert!(session.scope_snapshot.granted.is_empty());
        assert_eq!(read.resource_scope().len(), 1);
        assert_exact_mutation_grants(&session);
        assert_new_mutation_result_window(&session);
        session.conversation.pop();
        session.conversation[1].role = ChatRole::User;
        assert!(resolve_file_result(&session, "read-call", 1).is_err());
        session.conversation[1].role = ChatRole::Tool;
        session.conversation[1].text.push(' ');
        assert!(resolve_file_result(&session, "read-call", 1).is_err());
        session.conversation[1].text = text;
        session.conversation[1]
            .data_envelope
            .as_mut()
            .unwrap()
            .provenance
            .source_provider_id = "web-result".into();
        assert!(resolve_file_result(&session, "read-call", 1).is_err());
        session.conversation.clear();
        assert!(resolve_file_result(&session, "read-call", 1).is_err());
    }

    #[tokio::test]
    async fn directory_child_read_requires_current_root_exact_receipt_and_separate_egress() {
        use crate::chat::{ChatMessage, ToolCallRef};
        use desk_agent_protocol::computer_use::{
            DirectoryEntryProjection, FileMetadataInspectOutput, FileMetadataProjection,
        };
        use desk_agent_protocol::data_lineage::DestinationIdentity;
        let (mut session, evidence, _) = fixture();
        let destination = DestinationIdentity::Model {
            connection_id: "model".into(),
            connection_revision: 1,
            model_id: "test".into(),
            profile_revision: 1,
        };
        let owner = crate::model_message_labels::model_bound_user_message(
            "owner-input".into(),
            "Read the selected child".into(),
            destination.clone(),
        )
        .unwrap();
        let source = ToolCall {
            id: "metadata".into(),
            name: "inspect_files".into(),
            arguments_json:
                serde_json::json!({"directory_request_id":"directory","query":"^notes[.]txt$"})
                    .to_string(),
        };
        let root = crate::file_scope::select_output_directory(&session, &source, 1000).unwrap();
        let output = FileMetadataInspectOutput {
            snapshot_id: "metadata-snapshot".into(),
            entries: vec![FileMetadataProjection {
                object_ref: root.clone(),
                display_name: "text-test".into(),
                is_directory: true,
                byte_len: None,
                modified_at: None,
            }],
            directory_entries: vec![DirectoryEntryProjection {
                exact_name: Some("notes.txt".into()),
                relative_path: None,
                object_ref: Some(evidence.reference.clone()),
                parent_snapshot_id: root.snapshot_id.clone(),
                display_name: "notes.txt".into(),
                is_directory: false,
                byte_len: Some(3),
                modified_at: None,
            }],
            truncated: false,
            pagination_id: None,
            pagination_consistency: None,
            next_cursor: None,
        };
        let text = serde_json::to_string(&desk_agent_protocol::OperationOutput::ReadContext(
            desk_agent_protocol::ReadContextOutput::FileMetadataInspect(output.clone()),
        ))
        .unwrap();
        let proposal = ChatMessage::agent_tool_calls(
            "proposal",
            "",
            vec![ToolCallRef {
                id: source.id.clone(),
                name: source.name.clone(),
                arguments_json: source.arguments_json.clone(),
            }],
        );
        let mut receipt = ChatMessage::tool_result("receipt", &source.id, text.clone());
        receipt.data_envelope = crate::model_message_labels::named_envelope(
            &crate::model_content::ModelContent::builder()
                .unverified(&crate::model_content::Unverified::new(&text))
                .build(),
            owner.data_envelope.as_ref(),
            &source.id,
            &source.name,
            false,
        )
        .unwrap();
        receipt
            .data_envelope
            .as_mut()
            .unwrap()
            .provenance
            .source_provider_id = crate::ai_agent::FILE_WORKSPACE_PROVIDER_ID.into();
        session.conversation = vec![owner, proposal, receipt];
        let scoped = ResultFileRead::build(&session, &source, &destination, 1000).unwrap();
        let delivered = crate::seam::ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: crate::seam::ToolOutputFormat::Text,
            content: text.clone(),
            image_data_url: None,
            document_preview: None,
        };
        scoped.validate_output(&delivered).unwrap();
        let paged_source = ToolCall {
            arguments_json: serde_json::json!({"directory_request_id":"directory","paginate":true})
                .to_string(),
            ..source.clone()
        };
        let paged = ResultFileRead::build(&session, &paged_source, &destination, 1000).unwrap();
        assert!(paged.validate_output(&delivered).is_err());
        let mut paged_output = output.clone();
        paged_output.truncated = true;
        paged_output.pagination_id = Some("page-chain".into());
        paged_output.pagination_consistency = Some("best_effort".into());
        paged_output.next_cursor = Some("opaque-next".into());
        let paged_delivery = |metadata: FileMetadataInspectOutput| crate::seam::ToolRunOutput {
            directory_registration: false,
            authorization: None,
            content: serde_json::to_string(&desk_agent_protocol::OperationOutput::ReadContext(
                desk_agent_protocol::ReadContextOutput::FileMetadataInspect(metadata),
            ))
            .unwrap(),
            ..delivered.clone()
        };
        paged
            .validate_output(&paged_delivery(paged_output.clone()))
            .unwrap();
        paged_output.pagination_consistency = Some("snapshot".into());
        assert!(
            paged
                .validate_output(&paged_delivery(paged_output))
                .is_err()
        );
        let mut wrong = output;
        wrong.directory_entries[0].display_name = "other.txt".into();
        let wrong = crate::seam::ToolRunOutput {
            directory_registration: false,
            authorization: None,
            content: serde_json::to_string(&desk_agent_protocol::OperationOutput::ReadContext(
                desk_agent_protocol::ReadContextOutput::FileMetadataInspect(wrong),
            ))
            .unwrap(),
            ..delivered
        };
        assert!(scoped.validate_output(&wrong).is_err());
        assert_eq!(session.conversation[2].text, text);
        let mut call = ToolCall {
            id: "read-child".into(),
            name: "read_text_file".into(),
            arguments_json:
                serde_json::json!({"file_result_call_id":"metadata","entry_name":"notes.txt"})
                    .to_string(),
        };
        {
            use crate::conversation_key::{AgentConversationScope, derive_agent_conversation_key};
            let mut selected = session.clone();
            selected.device_id.clear();
            selected.conversation_id = derive_agent_conversation_key(
                "owner",
                AgentConversationScope::Personal,
                "selected-files",
            );
            selected.client_conversation_id = Some("selected-files".into());
            selected
                .bind_agent_request_targets(vec!["device-a".into(), "device-b".into()])
                .unwrap();
            selected.file_scope = Default::default();
            for (device, request_id) in [("device-a", "directory"), ("device-b", "other-directory")]
            {
                let mut proposal = session.file_scope.records()[0].proposal.clone();
                proposal.request_id = request_id.into();
                let subject = selected
                    .file_scope_subject("owner", device, &selected.conversation_id)
                    .unwrap();
                selected
                    .file_scope
                    .propose(&subject, selected.file_scope.revision(), proposal, 1000)
                    .unwrap();
                selected
                    .file_scope
                    .decide(
                        &subject,
                        selected.file_scope.revision(),
                        request_id,
                        true,
                        1000,
                    )
                    .unwrap();
            }
            selected.conversation[2]
                .data_envelope
                .as_mut()
                .unwrap()
                .provenance
                .source_object_id = Some("device-a:metadata".into());
            let file =
                ResultFileRead::build_for_device(&selected, "device-a", &call, &destination, 1000)
                    .unwrap();
            assert_eq!(file.files(), vec![evidence.reference.clone()]);
            assert!(
                ResultFileRead::build_for_device(&selected, "device-b", &call, &destination, 1000)
                    .is_err()
            );
            assert_selected_document_sources(&selected, &destination, &evidence.reference);
        }
        let missing_name = validate_read_permission_input(
            &session,
            &call.name,
            Some(r#"{"file_result_call_id":"metadata"}"#),
            1000,
        )
        .unwrap_err();
        assert!(missing_name.message.contains("file handle"));
        let attachments = crate::conversation_attachment::delivery::tests::Store::default();
        let mut externalized = session.clone();
        let desk_agent_protocol::OperationOutput::ReadContext(
            desk_agent_protocol::ReadContextOutput::FileMetadataInspect(mut large_metadata),
        ) = serde_json::from_str(&session.conversation[2].text).unwrap()
        else {
            panic!("metadata")
        };
        for index in 0..70 {
            let mut entry = large_metadata.directory_entries[0].clone();
            entry.display_name = format!("other-{index:03}-{}.txt", "a".repeat(220));
            entry.exact_name = None;
            entry.object_ref = None;
            large_metadata.directory_entries.push(entry);
        }
        let large_text = serde_json::to_string(&desk_agent_protocol::OperationOutput::ReadContext(
            desk_agent_protocol::ReadContextOutput::FileMetadataInspect(large_metadata),
        ))
        .unwrap();
        assert!(large_text.len() <= crate::conversation_attachment::INLINE_JSON_BYTES);
        externalized.conversation[1].tool_calls[0].arguments_json =
            r#"{"directory_request_id":"directory"}"#.into();
        let mut large_receipt = ChatMessage::tool_result("receipt", &source.id, &large_text);
        large_receipt.data_envelope = crate::model_message_labels::named_envelope(
            &crate::model_content::ModelContent::builder()
                .unverified(&crate::model_content::Unverified::new(&large_text))
                .build(),
            externalized.conversation[0].data_envelope.as_ref(),
            &source.id,
            &source.name,
            false,
        )
        .unwrap();
        large_receipt
            .data_envelope
            .as_mut()
            .unwrap()
            .provenance
            .source_provider_id = crate::ai_agent::FILE_WORKSPACE_PROVIDER_ID.into();
        externalized.conversation[2] = crate::conversation_attachment::delivery::externalize(
            &attachments,
            &externalized,
            large_receipt,
            crate::seam::ToolOutputFormat::Operation,
            None,
            Ok(1000),
        )
        .await
        .unwrap();
        // Valid JSON <= 32 KiB stays inline without attachment externalization.
        assert_eq!(externalized.conversation[2].text, large_text);
        assert!(externalized.conversation[2].raw_result.is_none());
        let encoded = externalized.encode_json_for_storage().unwrap();
        let restored = PersistedAgentSession::decode_json(&encoded).unwrap();
        assert_eq!(
            ResultFileRead::build(&restored, &call, &destination, 1000)
                .unwrap()
                .reference(),
            &evidence.reference
        );
        assert_document_sources(&restored, &destination, &evidence.reference);
        assert!(
            validate_read_permission_input(&restored, &call.name, Some(&call.arguments_json), 1000)
                .is_ok()
        );
        // Verify > 32 KiB externalized text attachment loss still invalidates resolved_result.
        let mut text_ext = session.clone();
        let big_body = "z".repeat(crate::conversation_attachment::INLINE_TEXT_BYTES + 128);
        let big_msg = ChatMessage::tool_result("big-text", &source.id, &big_body);
        text_ext.conversation[2] = crate::conversation_attachment::delivery::externalize(
            &attachments,
            &text_ext,
            big_msg,
            crate::seam::ToolOutputFormat::Text,
            None,
            Ok(1000),
        )
        .await
        .unwrap();
        let mut missing =
            PersistedAgentSession::decode_json(&text_ext.encode_json_for_storage().unwrap())
                .unwrap();
        crate::conversation_attachment::delivery::resolve_with(&mut missing, |_| async {
            Err::<crate::conversation_attachment::batch::PreparedAttachment, _>(unavailable())
        })
        .await
        .unwrap();
        assert!(missing.conversation[2].resolved_result.is_none());
        assert!(ResultFileRead::build(&missing, &call, &destination, 1000).is_err());
        let resolved = ResultFileRead::build(&session, &call, &destination, 1000).unwrap();
        assert_eq!(resolved.reference(), &evidence.reference);
        assert_document_sources(&session, &destination, &evidence.reference);
        assert!(
            validate_read_permission_input(&session, &call.name, Some(&call.arguments_json), 1000)
                .is_ok()
        );
        assert!(validate_read_permission_input(&session, &call.name, None, 1000).is_err());
        assert!(
            validate_read_permission_input(
                &session,
                &call.name,
                Some(r#"{"file_result_call_id":"metadata-snapshot","entry_name":"notes.txt"}"#),
                1000
            )
            .is_err()
        );
        assert!(session.scope_snapshot.granted.is_empty());
        // A metadata reference is never a complete version for a destructive operation.
        assert!(resolve_file_result(&session, "metadata", 1000).is_err());
        let original = call.arguments_json.clone();
        for name in ["../notes.txt", "missing.txt", "/notes.txt", "sub/notes.txt"] {
            call.arguments_json =
                serde_json::json!({"file_result_call_id":"metadata","entry_name":name}).to_string();
            assert!(ResultFileRead::build(&session, &call, &destination, 1000).is_err());
        }
        call.arguments_json = original;
        let mut changed = session.clone();
        changed.conversation[2].text.push(' ');
        assert!(ResultFileRead::build(&changed, &call, &destination, 1000).is_err());
        changed = session.clone();
        changed.conversation[2]
            .data_envelope
            .as_mut()
            .unwrap()
            .allowed_destinations
            .clear();
        assert!(ResultFileRead::build(&changed, &call, &destination, 1000).is_ok());
        assert!(changed.scope_snapshot.granted.is_empty());
        changed.conversation[2]
            .data_envelope
            .as_mut()
            .unwrap()
            .retention
            .expires_at_unix_ms = Some(2000);
        let fresh = ResultFileRead::build(&changed, &call, &destination, 1000).unwrap();
        assert_eq!(fresh.valid_until_unix_ms, 121_000);
        // Expired evidence still cannot be used to start another read.
        assert!(ResultFileRead::build(&changed, &call, &destination, 2000).is_err());
        changed.conversation[2]
            .data_envelope
            .as_mut()
            .unwrap()
            .allowed_destinations = vec![DestinationIdentity::Model {
            connection_id: "another-model".into(),
            connection_revision: 1,
            model_id: "other".into(),
            profile_revision: 1,
        }];
        assert!(ResultFileRead::build(&changed, &call, &destination, 1000).is_err());
        let subject = session
            .file_scope_subject("owner", "device", "conversation")
            .unwrap();
        session.file_scope.revoke(&subject, 2, "directory").unwrap();
        assert!(ResultFileRead::build(&session, &call, &destination, 1000).is_err());
    }

    fn assert_selected_document_sources(
        session: &PersistedAgentSession,
        destination: &desk_agent_protocol::data_lineage::DestinationIdentity,
        file: &ObjectRef,
    ) {
        let registry = crate::ai_agent::ai_agent_provider_registry_ref();
        let original = crate::input_read_context::ReadContextSelection::default();
        for descriptor in registry
            .providers()
            .flat_map(|provider| &provider.capabilities)
        {
            let name = descriptor.wire.tool_name.as_str();
            if !selection::supports(name) || name == "convert_document" {
                continue;
            }
            assert!(
                crate::request_devices::selected_read_descriptor(descriptor),
                "{name}: missing device routing"
            );
            let args = document_read_arguments(name);
            let call = ToolCall {
                id: "selected-document-read".into(),
                name: name.into(),
                arguments_json: args.to_string(),
            };
            let (capability, mut input) = crate::read_tools::build_read_operation(&call).unwrap();
            assert_eq!(capability, descriptor.required_capability, "{name}");
            let read =
                ResultFileRead::build_for_device(session, "device-a", &call, destination, 1000)
                    .unwrap();
            read.bind(&mut input).unwrap();
            assert_eq!(read.files(), vec![file.clone()], "{name}");
            let valid = crate::input_read_context::object_read::ObjectReadBinding {
                device_id: "device-a",
                original: &original,
                destination,
                now_unix_ms: 1000,
            };
            let other = crate::input_read_context::object_read::ObjectReadBinding {
                device_id: "device-b",
                ..valid
            };
            for surface in [
                ProductSurface::OssPersonalOwner,
                ProductSurface::ManagerPersonalOwner,
            ] {
                assert!(
                    super::super::read::ReadCallPreflight::build_file_result(
                        registry, surface, &call, &valid, session
                    )
                    .is_ok(),
                    "{name}/{surface:?}"
                );
                assert!(
                    super::super::read::ReadCallPreflight::build_file_result(
                        registry, surface, &call, &other, session
                    )
                    .is_err(),
                    "{name}/{surface:?}"
                );
            }
        }
    }

    fn document_read_arguments(name: &str) -> serde_json::Value {
        let mut args = if name == "preview_document" {
            serde_json::json!({})
        } else {
            serde_json::json!({"max_bytes":4096})
        };
        let selector = serde_json::json!({"kind":"directory_entry",
            "file_result_call_id":"metadata", "entry_name":"notes.txt"});
        if selection::multiple(name) {
            args["sources"] = serde_json::json!([selector]);
        } else {
            args["source"] = selector;
        }
        if name == "inspect_spreadsheet_cell" {
            args["sheet_name"] = "Sheet1".into();
            args["address"] = "A1".into();
        }
        if name == "inspect_presentation_file" {
            args["slide_number"] = 1.into();
        }
        if name == "preview_spreadsheet_merge" {
            args["columns"] =
                serde_json::json!([{"output_header":"name", "source_headers":["name"]}]);
        }
        args
    }

    fn assert_document_sources(
        session: &PersistedAgentSession,
        destination: &desk_agent_protocol::data_lineage::DestinationIdentity,
        file: &ObjectRef,
    ) {
        for name in [
            "inspect_presentation_file",
            "inspect_document_file",
            "inspect_spreadsheet_cell",
            "inspect_spreadsheets",
            "preview_spreadsheet_merge",
        ] {
            let mut args = document_read_arguments(name);
            let selector = serde_json::json!({"kind":"directory_entry",
                "file_result_call_id":"metadata", "entry_name":"notes.txt"});
            let call = ToolCall {
                id: "batch-read".into(),
                name: name.into(),
                arguments_json: args.to_string(),
            };
            let read = ResultFileRead::build(session, &call, destination, 1000).unwrap();
            assert_eq!(read.files(), vec![file.clone()]);
            let mut legacy_args = args.clone();
            if selection::multiple(name) {
                legacy_args.as_object_mut().unwrap().remove("sources");
                legacy_args["file_sources"] = serde_json::json!([{
                    "file_result_call_id":"metadata", "entry_name":"notes.txt"
                }]);
            } else {
                legacy_args.as_object_mut().unwrap().remove("source");
                legacy_args["file_result_call_id"] = "metadata".into();
                legacy_args["entry_name"] = "notes.txt".into();
            }
            let legacy_call = ToolCall {
                arguments_json: legacy_args.to_string(),
                ..call.clone()
            };
            assert!(ResultFileRead::build(session, &legacy_call, destination, 1000).is_err());
            let mut wrong_kind_args = args.clone();
            let wrong =
                serde_json::json!({"kind":"artifact_result","file_result_call_id":"metadata"});
            if selection::multiple(name) {
                wrong_kind_args["sources"] = serde_json::json!([wrong]);
            } else {
                wrong_kind_args["source"] = wrong;
            }
            let wrong_kind = ToolCall {
                arguments_json: wrong_kind_args.to_string(),
                ..call.clone()
            };
            assert!(ResultFileRead::build(session, &wrong_kind, destination, 1000).is_err());
            let mut mixed_args = args.clone();
            mixed_args["file_result_call_id"] = "metadata".into();
            let mixed = ToolCall {
                arguments_json: mixed_args.to_string(),
                ..call.clone()
            };
            assert!(ResultFileRead::build(session, &mixed, destination, 1000).is_err());
            assert!(
                validate_read_permission_input(session, name, Some(&call.arguments_json), 1000)
                    .is_ok()
            );
            let original = crate::input_read_context::ReadContextSelection {
                external_issues: Vec::new(),
                external_issue_sources: Vec::new(),
                tool_names: vec![name.into()],
                expires_at: None,
                terminal_outputs: Vec::new(),
                object_attachments: vec![],
                live_targets: vec![],
            };
            let binding = crate::input_read_context::object_read::ObjectReadBinding {
                device_id: &session.device_id,
                original: &original,
                destination,
                now_unix_ms: 1000,
            };
            for surface in [
                ProductSurface::OssPersonalOwner,
                ProductSurface::ManagerPersonalOwner,
            ] {
                assert!(
                    super::super::read::ReadCallPreflight::build_file_result(
                        &crate::ai_agent::ai_agent_provider_registry(),
                        surface,
                        &call,
                        &binding,
                        session
                    )
                    .is_ok(),
                    "{name}/{surface:?}"
                );
            }
            let (_, mut input) = crate::read_tools::build_read_operation(&call).unwrap();
            read.bind(&mut input).unwrap();
            let input_json = serde_json::to_value(&input).unwrap();
            assert!(input_json.to_string().contains(&file.token));
            assert!(input_json.to_string().contains("4096"));
            let mut revoked = session.clone();
            let subject = revoked
                .file_scope_subject("owner", "device", "conversation")
                .unwrap();
            revoked.file_scope.revoke(&subject, 2, "directory").unwrap();
            assert!(
                ResultFileRead::build(&revoked, &call, destination, 1000).is_err(),
                "{name}"
            );
            if selection::multiple(name) {
                args["sources"] = serde_json::json!([selector.clone(), selector]);
                let duplicate = ToolCall {
                    arguments_json: args.to_string(),
                    ..call
                };
                assert!(ResultFileRead::build(session, &duplicate, destination, 1000).is_err());
            }
        }
    }

    #[test]
    fn created_receipt_supports_exact_update_without_metadata_or_content_read() {
        use crate::chat::{ChatMessage, ToolCallRef};
        use desk_agent_protocol::computer_use::{
            ComputerActionCompleted, ComputerActionOutput, ComputerActionResultClass,
        };
        use desk_agent_protocol::data_lineage::{ContentRef, DestinationIdentity};
        let (mut session, evidence, call) = fixture();
        session.bind_agent_input_targets(&[]).unwrap();
        let tool = "create_text_file";
        let destination = DestinationIdentity::Model {
            connection_id: "test".into(),
            connection_revision: 1,
            model_id: "test".into(),
            profile_revision: 1,
        };
        let owner = crate::model_message_labels::model_bound_user_message(
            "owner".into(),
            "Change the created file to new".into(),
            destination.clone(),
        )
        .unwrap();
        let artifact = CreatedFileArtifactOutput {
            file: evidence.reference.clone(),
            file_name: "notes.txt".into(),
            media_type: TEXT_ARTIFACT_MEDIA_TYPE.into(),
            size_bytes: 3,
            digest_sha256: evidence.sha256.clone(),
            content: ContentRef::Artifact {
                artifact_id: evidence.reference.token.clone(),
                sha256: evidence.sha256.clone(),
                size_bytes: 3,
                media_type: TEXT_ARTIFACT_MEDIA_TYPE.into(),
            },
        };
        let completed = ComputerActionCompleted {
            work_id: "work".into(),
            action_request_id: "create".into(),
            execution_generation: "generation".into(),
            result: ComputerActionResultClass::Verified,
            facts: vec![],
            message: None,
            output: Some(ComputerActionOutput::TextCreate(
                desk_agent_protocol::computer_use::TextCreateOutput {
                    artifact: Some(artifact),
                    recovery: desk_agent_protocol::computer_use::FileRecoveryDescriptor {
                        recovery_id: "a".repeat(64),
                        created_at_unix_ms: 1,
                        expires_at_unix_ms: 100000,
                        cleanup_pending: false,
                    },
                },
            )),
        };
        let text = serde_json::to_string(&completed).unwrap();
        let mut receipt = ChatMessage::tool_result("receipt", "read-call", text.clone());
        receipt.data_envelope = crate::model_message_labels::named_envelope(
            &crate::model_content::ModelContent::builder()
                .unverified(&crate::model_content::Unverified::new(&text))
                .build(),
            owner.data_envelope.as_ref(),
            "read-call",
            tool,
            false,
        )
        .unwrap();
        let registry = crate::ai_agent::ai_agent_provider_registry();
        let descriptor = registry.capability_for_tool(tool).unwrap();
        receipt
            .data_envelope
            .as_mut()
            .unwrap()
            .provenance
            .source_provider_id = registry
            .provider_for_capability(&descriptor.wire.capability_id)
            .unwrap()
            .wire
            .provider_id
            .clone();
        session.conversation = vec![
            ChatMessage::agent_tool_calls(
                "creation",
                "",
                vec![ToolCallRef {
                    id: "read-call".into(),
                    name: tool.into(),
                    arguments_json: r#"{"file_name":"notes.txt","content_utf8":"old"}"#.into(),
                }],
            ),
            receipt,
            owner,
        ];
        session.conversation[1]
            .data_envelope
            .as_mut()
            .unwrap()
            .provenance
            .source_object_id = Some(format!("{}:read-call", session.device_id));
        let create = ToolCall {
            id: "read-call".into(),
            name: tool.into(),
            arguments_json: serde_json::json!({"directory_request_id":"directory"}).to_string(),
        };
        crate::file_handles::remember_call(&mut session, &create, &create);
        session
            .ui_references
            .observe_file_history(&session.conversation, &session.file_scope)
            .unwrap();
        let verified = resolve_file_result(&session, "read-call", 1000).unwrap();
        assert!(TextMutationPreflight::build(&session, &call, &verified, 1000).is_ok());
        assert_exact_mutation_grants(&session);
        assert!(session.scope_snapshot.granted.is_empty());
        assert!(
            session
                .conversation
                .iter()
                .flat_map(|m| &m.tool_calls)
                .all(|c| c.name != "read_text_file" && c.name != "inspect_files")
        );
        let bad = r#"{"file_result_call_id":"read-call","entry_name":"notes.txt"}"#;
        let failure = validate_read_permission_input(&session, "read_text_file", Some(bad), 1000)
            .unwrap_err();
        assert!(failure.message.contains("file handle"));
        let corrected = r#"{"file_result_call_id":"read-call"}"#;
        assert!(
            validate_read_permission_input(&session, "read_text_file", Some(corrected), 1000)
                .is_ok()
        );
        let artifact_read = ToolCall {
            id: "artifact-read".into(),
            name: "inspect_document_file".into(),
            arguments_json: serde_json::json!({
                "source":{"kind":"artifact_result","file_result_call_id":"read-call"},
                "max_bytes":4096
            })
            .to_string(),
        };
        assert_eq!(
            ResultFileRead::build(&session, &artifact_read, &destination, 1000)
                .unwrap()
                .files(),
            vec![evidence.reference.clone()]
        );
        let wrong_artifact_kind = ToolCall {
            arguments_json: serde_json::json!({
                "source":{"kind":"directory_entry","file_result_call_id":"read-call","entry_name":"notes.txt"},
                "max_bytes":4096
            })
            .to_string(),
            ..artifact_read
        };
        assert!(ResultFileRead::build(&session, &wrong_artifact_kind, &destination, 1000).is_err());
        let mut altered = call.clone();
        let mut arguments: serde_json::Value =
            serde_json::from_str(&altered.arguments_json).unwrap();
        arguments["expected_sha256"] = serde_json::json!("0".repeat(64));
        altered.arguments_json = arguments.to_string();
        assert!(TextMutationPreflight::build(&session, &altered, &verified, 1000).is_err());
        session.conversation[1].text.push(' ');
        assert!(resolve_file_result(&session, "read-call", 1000).is_err());
    }

    fn assert_new_mutation_result_window(original: &PersistedAgentSession) {
        use crate::chat::{ChatMessage, ToolCallRef};
        let mut session = original.clone();
        session.latest_input_seq = 1;
        session
            .begin_turn(
                "mutation-turn",
                None,
                None,
                1,
                session.scope_snapshot.clone(),
                "now",
            )
            .unwrap();
        session.conversation[1]
            .data_envelope
            .as_mut()
            .unwrap()
            .retention
            .expires_at_unix_ms = Some(2000);
        let call = fixture().2;
        let mut proposal = ChatMessage::agent_tool_calls(
            "mutation-proposal",
            "Modify the file",
            vec![ToolCallRef {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments_json: call.arguments_json.clone(),
            }],
        );
        proposal.data_envelope = crate::model_message_labels::named_envelope(
            &crate::model_content::ModelContent::builder()
                .unverified(&crate::model_content::Unverified::new(&proposal.text))
                .build(),
            session.conversation.last().unwrap().data_envelope.as_ref(),
            &call.id,
            "test_model_output",
            false,
        )
        .unwrap();
        proposal
            .data_envelope
            .as_mut()
            .unwrap()
            .retention
            .expires_at_unix_ms = Some(7000);
        proposal.turn_id = Some("mutation-turn".into());
        session.conversation.push(proposal);
        let origin = crate::action_result::ActionResultOrigin::capture(
            &crate::ai_agent::ai_agent_provider_registry(),
            &session,
            &call,
        )
        .unwrap();
        assert_eq!(origin.retention.expires_at_unix_ms, Some(7000));
        assert_eq!(
            session.conversation[1]
                .data_envelope
                .as_ref()
                .unwrap()
                .retention
                .expires_at_unix_ms,
            Some(2000)
        );
        assert!(
            origin
                .source_envelope_ids
                .iter()
                .any(|id| id == "device-result")
        );
        let action = crate::session::ActionIdentity::new(
            1,
            "action",
            "generation",
            crate::session::WorkKind::CapabilityProvider,
        );
        let output = crate::seam::ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: crate::seam::ToolOutputFormat::Text,
            content: "New device completion metadata".into(),
            image_data_url: None,
            document_preview: None,
        };
        let receipt = origin.receipt(action.clone(), 1, 3000, &output).unwrap();
        receipt
            .validate_for(&origin, action.clone(), 1, &output)
            .unwrap();
        assert!(receipt.envelope.allowed_destinations.is_empty());
        assert_eq!(receipt.envelope.retention.expires_at_unix_ms, Some(7000));
        assert_eq!(
            origin
                .receipt(action, 1, 6000, &output)
                .unwrap()
                .envelope
                .retention
                .expires_at_unix_ms,
            Some(7000)
        );
    }

    fn assert_exact_mutation_grants(session: &crate::session::PersistedAgentSession) {
        use crate::capability_availability::CapabilityAvailability;
        use crate::dynamic_run::{PermissionDecisionItem, PermissionItemDecision};
        use crate::permission_grant::{PermissionGrantIssuanceContext, build_permission_grants};
        let registry = crate::ai_agent::ai_agent_provider_registry();
        for tool in [UPDATE_TEXT_TOOL, DELETE_TEXT_TOOL] {
            let mut call = fixture().2;
            call.name = tool.into();
            if tool == DELETE_TEXT_TOOL {
                let mut value: serde_json::Value =
                    serde_json::from_str(&call.arguments_json).unwrap();
                value.as_object_mut().unwrap().remove("change");
                call.arguments_json = value.to_string();
            }
            let capability = registry.capability_for_tool(tool).unwrap();
            validate_mutation_permission_input(session, tool, Some(&call.arguments_json), 1000)
                .unwrap();
            let request_call = ToolCall { id: "permission".into(), name: crate::permission_tools::REQUEST_CAPABILITY_GRANTS_TOOL_NAME.into(), arguments_json: serde_json::json!({"items":[{
                "item_id":"mutation", "provider_id":crate::ai_agent::TEXT_FILE_PROVIDER_ID,
                "tool_name":tool,"expected_effect":"write_artifact", "exact_input":serde_json::from_str::<serde_json::Value>(&call.arguments_json).unwrap(),
                "suggested_max_uses":50,"reason":"Perform the requested exact text change"
            }]}).to_string() };
            let mut request = crate::permission_tools::build_permission_request(
                &request_call,
                &registry,
                "permission".into(),
                session.input_revision,
                "2026-09-05T00:00:00Z".into(),
            )
            .unwrap();
            for item in &mut request.items {
                item.selected_device_target = Some(crate::request_devices::SelectedDeviceTarget {
                    device_id: session.device_id.clone(),
                    target_ref: session.device_id.clone(),
                    connection_id: "host".into(),
                    readiness_revision: 1,
                });
            }
            assert_eq!(request.items[0].suggested_max_uses, 1);
            let decisions = vec![PermissionDecisionItem {
                item_id: "mutation".into(),
                decision: PermissionItemDecision::Approve {
                    resource_scope: request.items[0].resource_scope.clone(),
                    operation_scope: request.items[0].operation_scope.clone(),
                    export_destinations: vec![],
                    max_uses: 1,
                },
            }];
            let inventory = vec![CapabilityAvailability {
                provider_id: crate::ai_agent::TEXT_FILE_PROVIDER_ID.into(),
                capability_id: capability.wire.capability_id.clone(),
                tool_name: tool.into(),
                compiled: true,
                enabled: true,
                connected: true,
                ready: true,
                reason: None,
            }];
            for surface in [
                ProductSurface::OssPersonalOwner,
                ProductSurface::ManagerPersonalOwner,
            ] {
                let context = PermissionGrantIssuanceContext {
                    surface,
                    registry: &registry,
                    inventory: &inventory,
                    readiness_revision: 1,
                    now_unix_ms: 1000,
                    implicit_fresh_object_refs: &[],
                };
                let grants =
                    build_permission_grants(session, &request, &decisions, &context, None).unwrap();
                let input =
                    TextMutationPreflight::from_session(session, surface, &call, 1000).unwrap();
                let subject = ProviderCallSubject {
                    actor_id: &session.actor_id,
                    run_id: &session.conversation_id,
                    input_revision: session.input_revision,
                    target_device_id: &session.device_id,
                    policy_revision: session.policy_revision,
                    readiness_revision: 1,
                    now_unix_ms: 1000,
                };
                let authority = input.grant_call(&subject).unwrap();
                assert_eq!(grants[0].risk_tier, CapabilityRiskTier::R3);
                assert_eq!(
                    grants[0].use_policy,
                    desk_agent_protocol::capability_grant::CapabilityGrantUsePolicy::OneShotExact
                );
                assert_eq!(grants[0].resource_scope.len(), 2);
                crate::capability_grant::match_capability_grant(&grants[0], &authority).unwrap();
                let mut wrong = grants[0].clone();
                wrong.tool_name = "create_text_file".into();
                assert!(
                    crate::capability_grant::match_capability_grant(&wrong, &authority).is_err()
                );
                let mut revoked = session.clone();
                let subject = revoked
                    .file_scope_subject(
                        &revoked.actor_id,
                        &revoked.device_id,
                        &revoked.conversation_id,
                    )
                    .unwrap();
                revoked
                    .file_scope
                    .revoke(&subject, revoked.file_scope.revision(), "directory")
                    .unwrap();
                assert!(
                    build_permission_grants(&revoked, &request, &decisions, &context, None)
                        .is_err()
                );
            }
        }
    }
}
