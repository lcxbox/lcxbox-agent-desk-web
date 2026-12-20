//! Resolve conversation change handles once, before exact approval. Both
//! reviewers and dispatch consume the same frozen entries.
use super::*;
use crate::{change_handles::ChangeBinding, session::PersistedAgentSession};
use desk_agent_protocol::{
    computer_use::{ComputerActionCompleted, ComputerActionOutput, ComputerActionResultClass},
    exec::{
        ExecFileChangeKind, ExecSnapshotRoot, MAX_COMMAND_RESTORE_ENTRIES,
        RestoreAuthorizationSource, RestoreChangeEntry, RestoreOverwrite,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub const RESTORE_CHANGES_TOOL: &str = "restore_changes";

#[derive(Deserialize)]
#[serde(untagged)]
enum Selector {
    File(String),
    Path(DirectoryPath),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DirectoryPath {
    directory: String,
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    change: String,
    files: Option<Vec<Selector>>,
    overwrite: Option<Vec<Selector>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FrozenRecord {
    device: String,
    recovery_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    source_result_call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input_report: Option<crate::change_handles::InputReportSource>,
    source_envelope_id: String,
    overwrite_sources: Vec<OverwriteSources>,
    grant_paths: BTreeMap<String, String>,
    entries: Vec<RestoreChangeEntry>,
}

#[derive(Serialize, Deserialize)]
struct OverwriteSources {
    read_message_id: String,
    read_envelope_id: String,
    conflict_message_id: String,
    conflict_envelope_id: String,
}

pub struct RestoreChangesReview {
    pub change: String,
    pub source_result_call_id: String,
    pub input_snapshot_seq: Option<u64>,
    pub entries: Vec<RestoreChangeEntry>,
    root_paths: Vec<String>,
}

impl RestoreChangesReview {
    pub fn files(&self) -> impl Iterator<Item = (&RestoreChangeEntry, &str)> {
        self.entries
            .iter()
            .zip(self.root_paths.iter().map(String::as_str))
    }

    pub fn projection(&self) -> Value {
        json!({
            "change": self.change,
            "files": self.files().map(|(entry, root)| {
                json!({
                    "root":root, "authorization_source":entry.authorization_source, "path":entry.rel_path,
                    "restore": match entry.inverse_kind() {
                        ExecFileChangeKind::Added => "recreate",
                        ExecFileChangeKind::Modified => "rewrite_previous",
                        ExecFileChangeKind::Deleted => "delete",
                    },
                    "overwrite":entry.overwrite.is_some(),
                    "recreation":entry.recreation.filter(|_|entry.overwrite.is_none()),
                })
            }).collect::<Vec<_>>()
        })
    }
}

fn invalid(message: impl Into<String>) -> AgentError {
    error(AgentErrorKind::InvalidInput, message, false, true)
}

pub fn restore_model_schema() -> Value {
    let selector = json!({"oneOf":[crate::file_model_input::file_schema(),{
        "type":"object","properties":{"directory":crate::file_model_input::directory_schema(),
        "path":{"type":"string","minLength":1}},"required":["directory","path"],"additionalProperties":false}]});
    let list = json!({"type":"array","minItems":1,"maxItems":MAX_COMMAND_RESTORE_ENTRIES,"items":selector});
    json!({"type":"object","properties":{"change":{"type":"string","pattern":"^c[1-9][0-9]*$"},
        "files":list,"overwrite":list},"required":["change"],"additionalProperties":false})
}

pub(super) fn native_schema() -> Value {
    let mut schema = restore_model_schema();
    schema["properties"]["record"] = json!({"type":"object"});
    schema["required"] = json!(["change", "record"]);
    schema
}

#[allow(clippy::too_many_arguments)]
fn select(
    session: &PersistedAgentSession,
    binding: &ChangeBinding,
    change_alias: &str,
    device: &str,
    list_name: &str,
    selector_index: usize,
    selector: &Selector,
    selected_indices: Option<&BTreeSet<usize>>,
    now: u64,
) -> Result<usize, AgentError> {
    let file_scope = if list_name == "overwrite" {
        crate::result_candidates::CandidateScope::RestoreOverwrite {
            change: change_alias,
            selected: selected_indices,
        }
    } else {
        crate::result_candidates::CandidateScope::RestoreFile {
            change: change_alias,
        }
    };
    let dir_scope = crate::result_candidates::CandidateScope::RestoreDirectory {
        change: change_alias,
    };
    let (root, path, path_field) = match selector {
        Selector::File(alias) => {
            let field = format!("{list_name}[{selector_index}]");
            let file = crate::file_handles::file(session, alias, device, now).map_err(|err| {
                crate::result_candidates::format_field_error(
                    session,
                    Some(device),
                    &field,
                    &err.message,
                    file_scope,
                    now,
                )
            })?;
            let root = grant_index(binding, &file.directory_request_id).map_err(|err| {
                crate::result_candidates::format_field_error(
                    session,
                    Some(device),
                    &field,
                    &err.message,
                    file_scope,
                    now,
                )
            })?;
            (root, file.name.as_deref().ok_or_else(unavailable)?, field)
        }
        Selector::Path(DirectoryPath { directory, path }) => {
            let dir_field = format!("{list_name}[{selector_index}].directory");
            let root = if let Some(index) = binding.cwd_aliases.get(directory) {
                usize::from(*index)
            } else {
                let grant =
                    crate::file_handles::directory_request_id(session, directory, device, now)
                        .map_err(|err| {
                            crate::result_candidates::format_field_error(
                                session,
                                Some(device),
                                &dir_field,
                                &err.message,
                                dir_scope,
                                now,
                            )
                        })?;
                grant_index(binding, grant).map_err(|err| {
                    crate::result_candidates::format_field_error(
                        session,
                        Some(device),
                        &dir_field,
                        &err.message,
                        dir_scope,
                        now,
                    )
                })?
            };
            (
                root,
                path.as_str(),
                format!("{list_name}[{selector_index}].path"),
            )
        }
    };
    binding
        .entries
        .iter()
        .position(|entry| usize::from(entry.root) == root && entry.path == path)
        .ok_or_else(|| {
            crate::result_candidates::format_field_error(
                session,
                Some(device),
                &path_field,
                "Select a protected path exactly as reported by this change.",
                file_scope,
                now,
            )
        })
}

fn grant_index(binding: &ChangeBinding, id: &str) -> Result<usize, AgentError> {
    binding.roots.iter().position(|root| matches!(&root.root, ExecSnapshotRoot::Grant { directory_request_id, .. } if directory_request_id == id))
        .ok_or_else(|| invalid("This file's directory approval is not an original root of the change."))
}

pub(crate) fn overwrite_eligible(
    session: &PersistedAgentSession,
    binding: &ChangeBinding,
    index: usize,
    device: &str,
    now: u64,
) -> bool {
    overwrite_read(session, binding, index, device, now, &mut Vec::new()).is_ok()
}

fn overwrite_read(
    session: &PersistedAgentSession,
    binding: &ChangeBinding,
    index: usize,
    device: &str,
    now: u64,
    sources: &mut Vec<OverwriteSources>,
) -> Result<RestoreOverwrite, AgentError> {
    let change = &binding.entries[index];
    let failed = || {
        invalid(
            "Overwrite for this restore entry requires a verified read_text_file of this file after its conflict, in its original approved directory.",
        )
    };
    let ExecSnapshotRoot::Grant {
        directory_request_id,
        ..
    } = &binding.roots[usize::from(change.root)].root
    else {
        return Err(failed());
    };
    let alias = session
        .ui_references
        .file_alias_for_entry(device, directory_request_id, &change.path)
        .ok_or_else(failed)?;
    let file = crate::file_handles::file(session, alias, device, now)?;
    let version = file.version.as_ref().ok_or_else(failed)?;
    let conflict = binding
        .conflict_message(change.root, &change.path)
        .or(binding
            .outcome_unknown
            .then_some(binding.source_message_id.as_str()))
        .ok_or_else(failed)?;
    let mut history = session
        .conversation
        .iter()
        .skip_while(|m| m.message_id != conflict);
    let conflict_message = history.next().ok_or_else(failed)?;
    let read = history
        .find(|m| m.message_id == version.message_id)
        .ok_or_else(failed)?;
    let read_result = read.trusted_tool_result();
    let source = read_result.data_envelope.as_ref().ok_or_else(failed)?;
    let read_call = read.tool_call_id.as_deref().ok_or_else(failed)?;
    if source.provenance.source_tool_name != crate::tool_names::READ_TEXT_FILE {
        return Err(failed());
    }
    crate::result_model_ids::require_model_source(session, source)?;
    let evidence = resolve_file_result_from_history(&session.conversation, read_call, now)?;
    if evidence.source_envelope_id() != Some(&source.envelope_id)
        || evidence.sha256() != version.sha256
        || evidence.file_name() != change.path
    {
        return Err(failed());
    }
    if change.before_sha256.as_deref() == Some(evidence.sha256()) {
        return Err(invalid(format!(
            "The selected file {alias} already contains the version this change would restore. Omit this file to restore the remaining entries."
        )));
    }
    sources.push(OverwriteSources {
        read_message_id: read.message_id.clone(),
        read_envelope_id: source.envelope_id.clone(),
        conflict_message_id: conflict.into(),
        conflict_envelope_id: conflict_message
            .trusted_tool_result()
            .data_envelope
            .as_ref()
            .ok_or_else(failed)?
            .envelope_id
            .clone(),
    });
    Ok(RestoreOverwrite {
        read_call_id: read_call.into(),
        file: evidence.reference,
        sha256: version.sha256.clone(),
    })
}

#[inline(never)]
pub(crate) fn freeze_restore_input(
    session: &PersistedAgentSession,
    device: &str,
    value: &mut Value,
    now: u64,
) -> Result<(), AgentError> {
    if let Some(map) = value.as_object_mut() {
        for optional in ["files", "overwrite"] {
            if map.get(optional).is_some_and(Value::is_null) {
                map.remove(optional);
            }
        }
    }
    let change_alias = value
        .get("change")
        .filter(|v| !v.is_null())
        .and_then(Value::as_str)
        .ok_or_else(|| {
            crate::result_candidates::format_field_error(
                session,
                Some(device),
                "change",
                "Select a change handle from a protected change on this device.",
                crate::result_candidates::CandidateScope::Change,
                now,
            )
        })?
        .to_owned();
    let binding =
        crate::change_handles::resolve(session, &change_alias, device).map_err(|err| {
            crate::result_candidates::format_field_error(
                session,
                Some(device),
                "change",
                &err.message,
                crate::result_candidates::CandidateScope::Change,
                now,
            )
        })?;
    let selection: Selection = serde_json::from_value(value.clone()).map_err(|_| {
        crate::result_candidates::format_field_error(
            session,
            Some(device),
            "files",
            "Use change and optional files and overwrite selectors.",
            crate::result_candidates::CandidateScope::RestoreFile {
                change: &change_alias,
            },
            now,
        )
    })?;
    let change_alias = &selection.change;
    let resolve_list = |list_name: &str,
                        selectors: &[Selector],
                        selected_indices: Option<&BTreeSet<usize>>|
     -> Result<BTreeSet<usize>, AgentError> {
        if selectors.is_empty() || selectors.len() > MAX_COMMAND_RESTORE_ENTRIES {
            return Err(invalid(
                "Select a nonempty bounded subset of the recorded files.",
            ));
        }
        selectors
            .iter()
            .enumerate()
            .map(|(idx, s)| {
                select(
                    session,
                    binding,
                    change_alias,
                    device,
                    list_name,
                    idx,
                    s,
                    selected_indices,
                    now,
                )
            })
            .collect()
    };
    let selected = if let Some(files) = &selection.files {
        resolve_list("files", files, None)?
    } else if !binding.truncated && binding.input_report.is_none() {
        (0..binding.entries.len()).collect()
    } else {
        return Err(crate::result_candidates::format_field_error(
            session,
            Some(device),
            "files",
            if binding.input_report.is_some() {
                "Select the files to restore from this input explicitly."
            } else {
                "The change report was truncated. Select the protected files to restore explicitly."
            },
            crate::result_candidates::CandidateScope::RestoreFile {
                change: change_alias,
            },
            now,
        ));
    };
    let overwrite = selection
        .overwrite
        .as_deref()
        .map(|items| resolve_list("overwrite", items, Some(&selected)))
        .transpose()?
        .unwrap_or_default();
    if selected.is_empty() || selected.len() > MAX_COMMAND_RESTORE_ENTRIES {
        return Err(invalid(
            "Select a smaller nonempty group of protected files.",
        ));
    }
    let missing_overwrite = binding.outcome_unknown
        && selected.iter().any(|i| {
            binding.entries[*i].kind != ExecFileChangeKind::Deleted && !overwrite.contains(i)
        });
    if !overwrite.is_subset(&selected) || missing_overwrite {
        return Err(crate::result_candidates::format_field_error(
            session,
            Some(device),
            "overwrite",
            "Overwrite must be a subset of the selected files. An unknown original mutation requires a verified overwrite for every selected non-deleted entry.",
            crate::result_candidates::CandidateScope::RestoreOverwrite {
                change: change_alias,
                selected: Some(&selected),
            },
            now,
        ));
    }
    let mut entries = Vec::with_capacity(selected.len());
    let mut overwrite_sources = Vec::new();
    let grants = crate::file_scope::TrustedDirectoryGrants::from_session(session, device, now);
    let mut grant_paths = BTreeMap::new();
    for &i in &selected {
        let change = &binding.entries[i];
        let root = &binding.roots[usize::from(change.root)];
        let authorization_source = match &root.root {
            ExecSnapshotRoot::Cwd { .. } => RestoreAuthorizationSource::CommandPolicy,
            ExecSnapshotRoot::Grant {
                directory_request_id,
                directory,
            } => {
                let grant = grants
                    .find(directory_request_id, directory)
                    .ok_or_else(|| {
                        error(
                            AgentErrorKind::PermissionDenied,
                            "Original restore directory approval was revoked.",
                            false,
                            true,
                        )
                    })?;
                grant_paths.insert(directory_request_id.clone(), grant.canonical_path.clone());
                RestoreAuthorizationSource::DirectoryGrant
            }
        };
        entries.push(RestoreChangeEntry {
            recreation: change.recreation,
            target: root.directory.clone(),
            root: root.root.clone(),
            authorization_source,
            rel_path: change.path.clone(),
            kind: change.kind,
            before_sha256: change.before_sha256.clone(),
            after_sha256: change.after_sha256.clone(),
            overwrite: if overwrite.contains(&i) {
                Some(
                    overwrite_read(session, binding, i, device, now, &mut overwrite_sources)
                        .map_err(|err| {
                            crate::result_candidates::format_field_error(
                                session,
                                Some(device),
                                "overwrite",
                                &err.message,
                                crate::result_candidates::CandidateScope::RestoreOverwrite {
                                    change: change_alias,
                                    selected: Some(&selected),
                                },
                                now,
                            )
                        })?,
                )
            } else {
                None
            },
        });
    }
    check_restore_budget(&binding.recovery_id, &entries)?;
    let record = FrozenRecord {
        device: device.into(),
        recovery_id: binding.recovery_id.clone(),
        source_result_call_id: binding.source_call_id.clone(),
        input_report: binding.input_report.clone(),
        source_envelope_id: binding.source_envelope_id.clone(),
        overwrite_sources,
        grant_paths,
        entries,
    };
    value["record"] = serde_json::to_value(record).map_err(|_| unavailable())?;
    if value.to_string().len() > crate::dynamic_run::MAX_PERMISSION_EXACT_INPUT_BYTES {
        return Err(invalid(
            "The exact restore exceeds the approval limit. Select a smaller group of files.",
        ));
    }
    Ok(())
}

/// Reserve space for all inverse changes. Skipped entries cannot enlarge this report.
fn check_restore_budget(
    recovery_id: &str,
    entries: &[RestoreChangeEntry],
) -> Result<(), AgentError> {
    use desk_agent_protocol::exec::{
        ExecFileChange, ExecFileChangeRoot, ExecFileChanges, ExecSnapshotOutcome,
        MAX_EXEC_FILE_CHANGES_BYTES,
    };
    desk_agent_protocol::exec::validate_restore_changes(recovery_id, entries)
        .map_err(|_| invalid("Invalid protected restore entry."))?;
    let mut roots: Vec<ExecFileChangeRoot> = Vec::new();
    let mut changes = Vec::with_capacity(entries.len());
    for entry in entries {
        let root = roots
            .iter()
            .position(|r| r.root == entry.root)
            .unwrap_or_else(|| {
                let index = roots.len();
                roots.push(ExecFileChangeRoot {
                    root: entry.root.clone(),
                    directory: entry.target.clone(),
                });
                index
            });
        changes.push(ExecFileChange {
            recreation: Some(desk_agent_protocol::exec::Recreation::MissingAttributes),
            path: entry.rel_path.clone(),
            root: root as u16,
            kind: entry.inverse_kind(),
            before_sha256: entry.expected_sha256().map(str::to_owned),
            after_sha256: entry.before_sha256.clone(),
            size_bytes: u64::MAX,
            protected: true,
        });
    }
    let report = ExecFileChanges {
        snapshot: ExecSnapshotOutcome::Taken,
        recovery_id: Some(recovery_id.to_owned()),
        started_at_unix_ms: u64::MAX,
        finished_at_unix_ms: u64::MAX,
        roots,
        changes,
        truncated: false,
    };
    if serde_json::to_vec(&report)
        .map_err(|_| unavailable())?
        .len()
        > MAX_EXEC_FILE_CHANGES_BYTES
        || restore_resources(entries).len() > crate::dynamic_run::MAX_PERMISSION_SCOPE_VALUES
    {
        return Err(invalid(
            "The restore receipt or approval exceeds its limit. Select a smaller group of files.",
        ));
    }
    Ok(())
}

pub(crate) fn project_restore_input(value: &mut Value) {
    if let Some(object) = value.as_object_mut() {
        object.retain(|key, _| {
            matches!(
                key.as_str(),
                "change" | "files" | "overwrite" | "target_ref"
            )
        });
    }
}

fn frozen(canonical: &str) -> Result<FrozenRecord, AgentError> {
    #[derive(Deserialize)]
    struct Input {
        record: FrozenRecord,
    }
    serde_json::from_str::<Input>(canonical)
        .map(|input| input.record)
        .map_err(|_| invalid("The restore has no frozen change record."))
}

pub fn review_restore_input(canonical: Option<&str>) -> Option<RestoreChangesReview> {
    #[derive(Deserialize)]
    struct ReviewInput {
        change: String,
        record: FrozenRecord,
    }
    let input =
        canonical.filter(|s| s.len() <= crate::dynamic_run::MAX_PERMISSION_EXACT_INPUT_BYTES)?;
    let ReviewInput { change, record } = serde_json::from_str(input).ok()?;
    if !change.strip_prefix('c').is_some_and(|digits| {
        !digits.is_empty() && !digits.starts_with('0') && digits.bytes().all(|b| b.is_ascii_digit())
    }) {
        return None;
    }
    desk_agent_protocol::exec::validate_restore_changes(&record.recovery_id, &record.entries)
        .ok()?;
    let root_paths = record
        .entries
        .iter()
        .map(|entry| match &entry.root {
            ExecSnapshotRoot::Cwd { path } => Some(path.clone()),
            ExecSnapshotRoot::Grant {
                directory_request_id,
                ..
            } => record.grant_paths.get(directory_request_id).cloned(),
        })
        .collect::<Option<Vec<_>>>()?;
    Some(RestoreChangesReview {
        change,
        root_paths,
        source_result_call_id: record.source_result_call_id,
        input_snapshot_seq: record.input_report.map(|source| source.input_seq),
        entries: record.entries,
    })
}

pub(crate) fn restore_source_envelope_ids(
    _session: &PersistedAgentSession,
    device: &str,
    call: &ToolCall,
) -> Result<Vec<String>, AgentError> {
    let record = frozen(&call.arguments_json)?;
    if record.device != device {
        return Err(unavailable());
    }
    let mut ids = BTreeSet::from([record.source_envelope_id]);
    for sources in record.overwrite_sources {
        ids.extend([sources.read_envelope_id, sources.conflict_envelope_id]);
    }
    Ok(ids.into_iter().collect())
}

pub fn partition_restore_entries(
    session: &PersistedAgentSession,
    device: &str,
    entries: &[RestoreChangeEntry],
    commands_enabled: bool,
    now: u64,
) -> (Vec<RestoreChangeEntry>, Vec<RestoreChangeEntry>) {
    let grants = crate::file_scope::TrustedDirectoryGrants::from_session(session, device, now);
    entries
        .iter()
        .cloned()
        .partition(|entry| match &entry.root {
            ExecSnapshotRoot::Cwd { .. } => commands_enabled,
            ExecSnapshotRoot::Grant {
                directory_request_id,
                directory,
            } => grants.find(directory_request_id, directory).is_some(),
        })
}

pub(super) fn build(
    session: &PersistedAgentSession,
    device: &str,
    call: &ToolCall,
    commands_enabled: bool,
    now: u64,
    dispatch: bool,
) -> Result<TextMutationPreflight, AgentError> {
    let registry = crate::ai_agent::ai_agent_provider_registry_ref();
    let capability = registry
        .capability_for_tool(RESTORE_CHANGES_TOOL)
        .ok_or_else(unavailable)?;
    let provider = registry
        .provider_for_capability(&capability.wire.capability_id)
        .ok_or_else(unavailable)?;
    let json: Value = serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?;
    let alias = json["change"].as_str().ok_or_else(unavailable)?;
    let binding = crate::change_handles::resolve(session, alias, device)?;
    let canonical_input_json = canonical_tool_permission_input_json(RESTORE_CHANGES_TOOL, json)
        .map_err(|_| unavailable())?;
    check_input_budget(&canonical_input_json)?;
    let record = frozen(&canonical_input_json)?;
    if record.device != device
        || record.recovery_id != binding.recovery_id
        || record.source_result_call_id != binding.source_call_id
        || record.input_report != binding.input_report
        || record.source_envelope_id != binding.source_envelope_id
    {
        return Err(unavailable());
    }
    check_restore_budget(&record.recovery_id, &record.entries)?;
    let (active, revoked) =
        partition_restore_entries(session, device, &record.entries, commands_enabled, now);
    if !revoked.is_empty() && (!dispatch || active.is_empty()) {
        let handles: BTreeSet<&str> = revoked
            .iter()
            .filter_map(|entry| match &entry.root {
                ExecSnapshotRoot::Grant {
                    directory_request_id,
                    ..
                } => session
                    .ui_references
                    .directory_alias_for_request(directory_request_id),
                ExecSnapshotRoot::Cwd { .. } => None,
            })
            .collect();
        let message = if handles.is_empty() {
            "Original restore authorization was revoked for one or more selected entries.".into()
        } else {
            format!(
                "Original restore authorization was revoked ({}).",
                handles.into_iter().collect::<Vec<_>>().join(", ")
            )
        };
        return Err(error(
            AgentErrorKind::PermissionDenied,
            message,
            false,
            true,
        ));
    }
    let target = active.first().ok_or_else(unavailable)?.target.clone();
    let resource_scope = restore_resources(&record.entries);
    let mut valid_until_unix_ms = u64::MAX;
    for read in active.iter().filter_map(|e| e.overwrite.as_ref()) {
        let expiry = desk_utils::datetime::parse_rfc3339(&read.file.expires_at)
            .ok()
            .and_then(|dt| u64::try_from(desk_utils::datetime::unix_millis(dt)).ok())
            .filter(|expiry| *expiry > now)
            .ok_or_else(|| {
                invalid("The approved overwrite read has expired. Read the file again.")
            })?;
        valid_until_unix_ms = valid_until_unix_ms.min(expiry);
    }
    let action = FilePatchAction::RestoreChanges {
        recovery_id: record.recovery_id,
        entries: active,
    };
    Ok(TextMutationPreflight {
        capability: capability.clone(),
        provider_id: provider.wire.provider_id.clone(),
        surface: ProductSurface::OssPersonalOwner,
        operation_scope: canonical_compiled_scope(
            &capability.wire.authorization_hint.resources,
            capability.wire.effect,
        )
        .ok_or_else(unavailable)?
        .operations,
        resource_scope,
        target,
        action,
        canonical_input_digest_sha256: format!(
            "{:x}",
            Sha256::digest(canonical_input_json.as_bytes())
        ),
        canonical_input_json,
        valid_until_unix_ms,
    })
}

pub(super) fn restore_resources(entries: &[RestoreChangeEntry]) -> Vec<String> {
    let mut references = Vec::new();
    for entry in entries {
        if !references.contains(&entry.target) {
            references.push(entry.target.clone());
        }
        if let Some(version) = &entry.overwrite
            && !references.contains(&version.file)
        {
            references.push(version.file.clone());
        }
    }
    fresh_object_resource_scope(&references)
}

pub(super) fn frozen_resources(
    call: &ToolCall,
    target: &ObjectRef,
    recovery_id: &str,
    entries: &[RestoreChangeEntry],
) -> Result<Vec<String>, AgentError> {
    let record = frozen(&call.arguments_json)?;
    if record.recovery_id != recovery_id || entries.is_empty() || &entries[0].target != target {
        return Err(unavailable());
    }
    // A dispatched action may omit roots revoked after approval, in original order.
    let mut approved = record.entries.iter();
    if !entries
        .iter()
        .all(|entry| approved.any(|other| other == entry))
    {
        return Err(unavailable());
    }
    Ok(restore_resources(&record.entries))
}

pub fn validate_restore_completion(
    target: &ObjectRef,
    action: &ComputerActionKind,
    completed: &ComputerActionCompleted,
) -> Result<(), AgentError> {
    let ComputerActionKind::File(FilePatchAction::RestoreChanges { entries, .. }) = action else {
        return Err(unavailable());
    };
    if entries.first().map(|entry| &entry.target) != Some(target) {
        return Err(unavailable());
    }
    let Some(ComputerActionOutput::RestoreChanges(output)) = &completed.output else {
        return if completed.output.is_none()
            && matches!(
                completed.result,
                ComputerActionResultClass::DefinitelyNotStarted
                    | ComputerActionResultClass::Failed
                    | ComputerActionResultClass::OutcomeUnknown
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
    output.validate_for(entries).map_err(|_| unavailable())?;
    let changed = output.results.iter().any(|result| {
        matches!(
            result.outcome,
            desk_agent_protocol::exec::CommandChangeRestoreOutcome::Restored
                | desk_agent_protocol::exec::CommandChangeRestoreOutcome::OutcomeUnknown
        )
    });
    let verified = output.verified();
    let class = if verified {
        ComputerActionResultClass::Verified
    } else {
        ComputerActionResultClass::OutcomeUnknown
    };
    if completed.result != class
        || completed.facts.len() != 1
        || completed.facts[0].index != 0
        || completed.facts[0].changed != changed
        || completed.facts[0].verified != verified
    {
        return Err(unavailable());
    }
    Ok(())
}

/// Add the host's undispatched entries after validating the original device receipt.
pub fn settle_restore_completion(
    canonical: &str,
    completed: &ComputerActionCompleted,
) -> Result<ComputerActionCompleted, AgentError> {
    use desk_agent_protocol::exec::{CommandChangeRestoreOutcome, RestoreChangeResult};
    let mut settled = completed.clone();
    let Some(ComputerActionOutput::RestoreChanges(output)) = &mut settled.output else {
        return Ok(settled);
    };
    let approved = review_restore_input(Some(canonical))
        .ok_or_else(|| invalid("frozen approval is unavailable"))?;
    let mut executed = std::mem::take(&mut output.results).into_iter().peekable();
    for entry in approved.entries {
        if executed
            .peek()
            .is_some_and(|result| result.root == entry.root && result.rel_path == entry.rel_path)
        {
            output
                .results
                .push(executed.next().expect("matched an executed entry"));
        } else {
            output.results.push(RestoreChangeResult {
                root: entry.root,
                authorization_source: entry.authorization_source,
                rel_path: entry.rel_path,
                outcome: CommandChangeRestoreOutcome::Revoked,
            });
        }
    }
    if executed.next().is_some() {
        return Err(invalid("restore receipt does not match approval order"));
    }
    Ok(settled)
}

#[cfg(test)]
mod tests;
