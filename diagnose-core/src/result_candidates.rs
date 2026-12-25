//! Bounded per-handle delivery evidence and candidate error guidance.
//!
//! Candidates are built exclusively from handles that actually appeared in the
//! final projected model request, still pass current device scope and full
//! model-egress authorization, and carry only handle IDs, kinds, and fixed
//! guidance (never file names, paths, or device content).

use std::collections::BTreeSet;

use desk_agent_protocol::{AgentError, AgentErrorKind, exec::ExecSnapshotRoot};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[cfg(test)]
use crate::seam::ModelRequest;
use crate::{
    chat::{ChatMessage, ChatRole, ToolCall},
    session::PersistedAgentSession,
    ui_references::UiReferenceState,
};

pub(crate) const MAX_DELIVERED_HANDLES: usize = 256;
pub(crate) const MAX_CANDIDATES: usize = 4;
pub(crate) const MAX_CANDIDATE_GUIDANCE_BYTES: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum DeliveredSource {
    RuntimePrompt,
    Message { message_id: String },
    ChangeCwd { change: String, message_id: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DeliveredHandle {
    pub handle: String,
    pub source: DeliveredSource,
}

/// Bounded record of handles (`dN`, `fN`, `cN`) that actually appeared in the
/// final projected request sent to the model. Persisted across approval pause
/// and resume so continuation errors see identical delivery evidence.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DeliveredHandles {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<DeliveredHandle>,
}

impl DeliveredHandles {
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Projects `request` inside its own stack frame and extracts every handle
    /// that actually reached the model.
    #[cfg(test)]
    #[inline(never)]
    pub(crate) fn from_request(request: &ModelRequest, references: &UiReferenceState) -> Self {
        let projected = crate::ui_model_ids::project_request(request);
        Self::from_projected_messages(&projected.messages, references)
    }

    /// Merges handles observed in `request` onto existing delivered handles,
    /// retaining prior pre-compaction delivery evidence (with original
    /// `DeliveredSource`) within `MAX_DELIVERED_HANDLES`.
    #[cfg(test)]
    #[inline(never)]
    pub(crate) fn merge_from_request(
        &mut self,
        request: &ModelRequest,
        references: &UiReferenceState,
    ) {
        let observed = Self::from_request(request, references);
        self.merge_observed(observed);
    }

    /// Merges handles observed in already-projected messages without repeating
    /// `ui_model_ids::project_request`.
    pub(crate) fn merge_from_projected_messages(
        &mut self,
        messages: &[ChatMessage],
        references: &UiReferenceState,
    ) {
        let observed = Self::from_projected_messages(messages, references);
        self.merge_observed(observed);
    }

    fn merge_observed(&mut self, observed: Self) {
        if self.entries.is_empty() {
            *self = observed;
            return;
        }
        let mut combined = std::mem::take(&mut self.entries);
        combined.extend(observed.entries);
        let mut seen = BTreeSet::new();
        let mut deduped = Vec::new();
        for entry in combined.into_iter().rev() {
            if seen.insert((entry.handle.clone(), entry.source.clone())) {
                deduped.push(entry);
                if deduped.len() >= MAX_DELIVERED_HANDLES {
                    break;
                }
            }
        }
        deduped.reverse();
        self.entries = deduped;
    }

    /// Extracts delivered handles from already-projected model messages.
    /// User and assistant messages are skipped so user prose never counts as
    /// server delivery evidence.
    pub(crate) fn from_projected_messages(
        messages: &[ChatMessage],
        references: &UiReferenceState,
    ) -> Self {
        let mut raw = Vec::new();
        for message in messages {
            match message.role {
                ChatRole::System | ChatRole::SystemEvent => {
                    collect_runtime_directory_handles(&message.text, references, &mut raw);
                }
                ChatRole::Tool | ChatRole::UntrustedOutput => {
                    collect_tool_message_handles(message, references, &mut raw);
                }
                ChatRole::User | ChatRole::Assistant | ChatRole::ContextSummary => {}
            }
        }
        // Keep newest occurrence of each `(handle, source)` within the bounded cap.
        let mut seen = BTreeSet::new();
        let mut deduped = Vec::new();
        for entry in raw.into_iter().rev() {
            if seen.insert((entry.handle.clone(), entry.source.clone())) {
                deduped.push(entry);
                if deduped.len() >= MAX_DELIVERED_HANDLES {
                    break;
                }
            }
        }
        deduped.reverse();
        Self { entries: deduped }
    }
}

fn is_handle_shape(id: &str, prefix: char) -> bool {
    let Some(rest) = id.strip_prefix(prefix) else {
        return false;
    };
    !rest.is_empty()
        && rest.as_bytes()[0].is_ascii_digit()
        && rest.as_bytes()[0] != b'0'
        && rest.bytes().all(|b| b.is_ascii_digit())
}

fn is_known_directory_grant(alias: &str, references: &UiReferenceState) -> bool {
    is_handle_shape(alias, 'd') && references.files.has_directory_grant_alias(alias)
}

fn is_known_file(alias: &str, references: &UiReferenceState) -> bool {
    is_handle_shape(alias, 'f') && references.files.has_file_alias(alias)
}

fn is_known_change(alias: &str, references: &UiReferenceState) -> bool {
    is_handle_shape(alias, 'c') && references.files.changes.contains_key(alias)
}

fn owning_cwd_change<'a>(alias: &str, references: &'a UiReferenceState) -> Option<&'a str> {
    if !is_handle_shape(alias, 'd') {
        return None;
    }
    references
        .files
        .changes
        .iter()
        .find_map(|(change_alias, binding)| {
            binding
                .cwd_aliases
                .contains_key(alias)
                .then_some(change_alias.as_str())
        })
}

/// Extracts `"directory":"dN"` tokens actually emitted by `scope_prompt` or
/// `REQUEST DEVICES` in runtime system prompts.
fn collect_runtime_directory_handles(
    text: &str,
    references: &UiReferenceState,
    out: &mut Vec<DeliveredHandle>,
) {
    let mut rest = text;
    while let Some(pos) = rest.find("\"directory\"") {
        rest = &rest[pos + "\"directory\"".len()..];
        let trimmed = rest.trim_start();
        let Some(after_colon) = trimmed.strip_prefix(':') else {
            continue;
        };
        let after_ws = after_colon.trim_start();
        let Some(after_quote) = after_ws.strip_prefix('"') else {
            continue;
        };
        let Some(end) = after_quote.find('"') else {
            break;
        };
        let candidate = &after_quote[..end];
        if is_known_directory_grant(candidate, references) {
            out.push(DeliveredHandle {
                handle: candidate.to_owned(),
                source: DeliveredSource::RuntimePrompt,
            });
        }
        rest = &after_quote[end + 1..];
    }
}

fn collect_tool_message_handles(
    message: &ChatMessage,
    references: &UiReferenceState,
    out: &mut Vec<DeliveredHandle>,
) {
    // Window titles and control text never establish file capabilities.
    if crate::model_context::tool_history::name(message)
        == Some(crate::tool_names::INSPECT_DESKTOP_UI)
    {
        return;
    }
    if let Ok(value) = crate::image_input::structured_tool_result(&message.text) {
        walk_tool_json(&value, &message.message_id, None, references, out);
        return;
    }
    // Externalized receipts or attachment capacity placeholders may carry a
    // trailing JSON object or `"change":"cN"` marker without being a single
    // JSON document. Record only server-appended `change` handles that match a
    // registered change binding.
    let mut rest = message.text.as_str();
    while let Some(pos) = rest.find("\"change\"") {
        rest = &rest[pos + "\"change\"".len()..];
        let Some(after_colon) = rest.trim_start().strip_prefix(':') else {
            continue;
        };
        let Some(after_quote) = after_colon.trim_start().strip_prefix('"') else {
            continue;
        };
        let Some(end) = after_quote.find('"') else {
            break;
        };
        let candidate = &after_quote[..end];
        if is_known_change(candidate, references) {
            out.push(DeliveredHandle {
                handle: candidate.to_owned(),
                source: DeliveredSource::Message {
                    message_id: message.message_id.clone(),
                },
            });
        }
        rest = &after_quote[end + 1..];
    }
}

fn walk_tool_json(
    value: &Value,
    message_id: &str,
    enclosing_change: Option<&str>,
    references: &UiReferenceState,
    out: &mut Vec<DeliveredHandle>,
) {
    match value {
        Value::Object(map) => {
            let local_change = map
                .get("change")
                .and_then(Value::as_str)
                .filter(|alias| is_known_change(alias, references))
                .or(enclosing_change);
            if let Some(alias) = map
                .get("change")
                .and_then(Value::as_str)
                .filter(|alias| is_known_change(alias, references))
            {
                out.push(DeliveredHandle {
                    handle: alias.to_owned(),
                    source: DeliveredSource::Message {
                        message_id: message_id.to_owned(),
                    },
                });
            }
            if let Some(alias) = map
                .get("file")
                .and_then(Value::as_str)
                .filter(|alias| is_known_file(alias, references))
            {
                out.push(DeliveredHandle {
                    handle: alias.to_owned(),
                    source: DeliveredSource::Message {
                        message_id: message_id.to_owned(),
                    },
                });
            }
            if let Some(alias) = map.get("directory").and_then(Value::as_str) {
                if is_known_directory_grant(alias, references) {
                    out.push(DeliveredHandle {
                        handle: alias.to_owned(),
                        source: DeliveredSource::Message {
                            message_id: message_id.to_owned(),
                        },
                    });
                } else if let Some(owner_change) = owning_cwd_change(alias, references) {
                    let change_id = local_change
                        .filter(|c| *c == owner_change)
                        .unwrap_or(owner_change);
                    out.push(DeliveredHandle {
                        handle: alias.to_owned(),
                        source: DeliveredSource::ChangeCwd {
                            change: change_id.to_owned(),
                            message_id: message_id.to_owned(),
                        },
                    });
                }
            }
            for (key, child) in map {
                if crate::ui_references::is_business_content(key)
                    || matches!(key.as_str(), "stdout" | "stderr" | "output_text")
                {
                    continue;
                }
                walk_tool_json(child, message_id, local_change, references, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                walk_tool_json(item, message_id, enclosing_change, references, out);
            }
        }
        _ => {}
    }
}

/// Full-history model-egress authorization check for a delivered source message.
/// Mirrors `model_egress::ModelEgressPolicy::history_export_ids`: an empty
/// `allowed_destinations` relies on the issuing assistant call's gateway
/// authority, while a non-empty list must include the current gateway family.
pub(crate) fn message_egress_allowed(
    session: &PersistedAgentSession,
    message_id: &str,
    now: u64,
) -> bool {
    let Some(index) = session
        .conversation
        .iter()
        .position(|message| message.message_id == message_id)
    else {
        return false;
    };
    let message = &session.conversation[index];
    let current_destination = session
        .authorization_requirement()
        .and_then(|msg| msg.data_envelope.as_ref())
        .and_then(|env| match env.allowed_destinations.as_slice() {
            [dest] => Some(dest),
            _ => None,
        });
    let Some(source) = message.trusted_tool_result().data_envelope.as_ref() else {
        return current_destination.is_none();
    };
    if source.validate().is_err() || crate::model_egress::envelope_expires_by(source, now) {
        return false;
    }
    let Some(destination) = current_destination else {
        return true;
    };
    if !source.allowed_destinations.is_empty() {
        return source
            .allowed_destinations
            .iter()
            .any(|allowed| crate::model_egress::same_gateway(destination, allowed));
    }
    let Some(authority) =
        crate::model_egress::issuing_call_label(&session.conversation[..index], message)
    else {
        return false;
    };
    authority.validate().is_ok()
        && !crate::model_egress::envelope_expires_by(authority, now)
        && authority
            .allowed_destinations
            .iter()
            .any(|allowed| crate::model_egress::same_gateway(destination, allowed))
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum CandidateScope<'a> {
    Directory,
    File,
    CreatedFile,
    Change,
    RestoreFile {
        change: &'a str,
    },
    RestoreDirectory {
        change: &'a str,
    },
    RestoreOverwrite {
        change: &'a str,
        selected: Option<&'a BTreeSet<usize>>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct CandidateItem {
    pub id: String,
    pub kind: &'static str,
    pub guidance: &'static str,
}

fn fixed_guidance(scope: CandidateScope<'_>) -> &'static str {
    match scope {
        CandidateScope::Directory => {
            "Pass a directory handle (dN) from this conversation, or call request_directory first."
        }
        CandidateScope::File => {
            "Pass a file handle (fN) from a verified listing, read, creation, or update on this device."
        }
        CandidateScope::CreatedFile => {
            "Pass a file handle (fN) from a verified file creation receipt on this device."
        }
        CandidateScope::Change => {
            "Pass a change handle (cN) from a protected change receipt on this device."
        }
        CandidateScope::RestoreFile { .. } => {
            "Pass a file handle (fN) or {directory, path} belonging to a protected entry of this change."
        }
        CandidateScope::RestoreDirectory { .. } => {
            "Pass a directory handle (dN) belonging to an original root of this change."
        }
        CandidateScope::RestoreOverwrite { .. } => {
            "Read the conflicted file with read_text_file first, then pass its file handle in overwrite."
        }
    }
}

/// Returns up to `MAX_CANDIDATES` eligible delivered candidates (ID, kind,
/// fixed guidance — never file names, paths, or device content) for `scope` on `device`.
pub(crate) fn result_candidates(
    session: &PersistedAgentSession,
    device: Option<&str>,
    scope: CandidateScope<'_>,
    now: u64,
) -> Vec<CandidateItem> {
    result_candidates_with_limit(session, device, scope, now, MAX_CANDIDATES)
}

/// Parameterized variant of [`result_candidates`] used by `work_state` to
/// surface up to `limit` eligible delivered handles per kind and device.
pub(crate) fn result_candidates_with_limit(
    session: &PersistedAgentSession,
    device: Option<&str>,
    scope: CandidateScope<'_>,
    now: u64,
    limit: usize,
) -> Vec<CandidateItem> {
    let Some(device) = device.filter(|d| !d.is_empty()) else {
        return Vec::new();
    };
    let mut seen = BTreeSet::new();
    let mut items = Vec::new();
    for delivered in session.delivered_handles.entries.iter().rev() {
        if items.len() >= limit {
            break;
        }
        if !seen.insert(delivered.handle.as_str()) {
            continue;
        }
        let source_allowed = match &delivered.source {
            DeliveredSource::RuntimePrompt => true,
            DeliveredSource::Message { message_id } => {
                message_egress_allowed(session, message_id, now)
            }
            DeliveredSource::ChangeCwd { message_id, .. } => {
                message_egress_allowed(session, message_id, now)
            }
        };
        if !source_allowed {
            continue;
        }
        let candidate = match scope {
            CandidateScope::Directory => {
                if matches!(delivered.source, DeliveredSource::ChangeCwd { .. }) {
                    None
                } else if crate::file_handles::directory_request_id(
                    session,
                    &delivered.handle,
                    device,
                    now,
                )
                .is_ok()
                {
                    Some(CandidateItem {
                        id: delivered.handle.clone(),
                        kind: "directory",
                        guidance: "approved directory handle",
                    })
                } else {
                    None
                }
            }
            CandidateScope::File => {
                if crate::file_handles::file(session, &delivered.handle, device, now).is_ok() {
                    Some(CandidateItem {
                        id: delivered.handle.clone(),
                        kind: "file",
                        guidance: "verified file handle",
                    })
                } else {
                    None
                }
            }
            CandidateScope::CreatedFile => {
                let ok = crate::file_handles::file(session, &delivered.handle, device, now)
                    .ok()
                    .and_then(|binding| binding.created.as_deref())
                    .is_some_and(|created_id| {
                        crate::result_model_ids::created_source(
                            session, device, created_id, now, true,
                        )
                        .is_ok()
                    });
                ok.then(|| CandidateItem {
                    id: delivered.handle.clone(),
                    kind: "file",
                    guidance: "verified created file handle",
                })
            }
            CandidateScope::Change => {
                if crate::change_handles::resolve(session, &delivered.handle, device).is_ok() {
                    Some(CandidateItem {
                        id: delivered.handle.clone(),
                        kind: "change",
                        guidance: "protected change record",
                    })
                } else {
                    None
                }
            }
            CandidateScope::RestoreFile { change } => {
                let ok = crate::change_handles::resolve(session, change, device)
                    .ok()
                    .is_some_and(|binding| {
                        crate::file_handles::file(session, &delivered.handle, device, now)
                            .ok()
                            .is_some_and(|file| {
                                let Some(name) = file.name.as_deref() else {
                                    return false;
                                };
                                binding.entries.iter().any(|entry| {
                                    entry.path == name
                                        && matches!(
                                            &binding.roots[usize::from(entry.root)].root,
                                            ExecSnapshotRoot::Grant {
                                                directory_request_id,
                                                ..
                                            } if directory_request_id == &file.directory_request_id
                                        )
                                })
                            })
                    });
                ok.then(|| CandidateItem {
                    id: delivered.handle.clone(),
                    kind: "file",
                    guidance: "protected entry of this change",
                })
            }
            CandidateScope::RestoreDirectory { change } => {
                let ok = crate::change_handles::resolve(session, change, device)
                    .ok()
                    .is_some_and(|binding| match &delivered.source {
                        DeliveredSource::ChangeCwd {
                            change: owner_change,
                            ..
                        } => {
                            owner_change == change
                                && binding.cwd_aliases.contains_key(&delivered.handle)
                        }
                        _ => crate::file_handles::directory_request_id(
                            session,
                            &delivered.handle,
                            device,
                            now,
                        )
                        .ok()
                        .is_some_and(|req_id| {
                            binding.roots.iter().any(|root| {
                                matches!(
                                    &root.root,
                                    ExecSnapshotRoot::Grant {
                                        directory_request_id,
                                        ..
                                    } if directory_request_id == req_id
                                )
                            })
                        }),
                    });
                ok.then(|| CandidateItem {
                    id: delivered.handle.clone(),
                    kind: "directory",
                    guidance: if matches!(delivered.source, DeliveredSource::ChangeCwd { .. }) {
                        "restore-only cwd root for this change"
                    } else {
                        "approved root of this change"
                    },
                })
            }
            CandidateScope::RestoreOverwrite { change, selected } => {
                let ok = crate::change_handles::resolve(session, change, device)
                    .ok()
                    .is_some_and(|binding| {
                        crate::file_handles::file(session, &delivered.handle, device, now)
                            .ok()
                            .is_some_and(|file| {
                                let Some(name) = file.name.as_deref() else {
                                    return false;
                                };
                                binding.entries.iter().enumerate().any(|(idx, entry)| {
                                    selected.is_none_or(|set| set.contains(&idx))
                                        && entry.path == name
                                        && matches!(
                                            &binding.roots[usize::from(entry.root)].root,
                                            ExecSnapshotRoot::Grant {
                                                directory_request_id,
                                                ..
                                            } if directory_request_id == &file.directory_request_id
                                        )
                                        && crate::provider_preflight::text_file::restore_overwrite_eligible(
                                            session,
                                            binding,
                                            idx,
                                            device,
                                            now,
                                        )
                                })
                            })
                    });
                ok.then(|| CandidateItem {
                    id: delivered.handle.clone(),
                    kind: "file",
                    guidance: "verified overwrite read handle",
                })
            }
        };
        if let Some(item) = candidate {
            items.push(item);
        }
    }
    items
}

/// Formats whole-entry UTF-8-bounded candidate guidance for `field`.
pub(crate) fn format_guidance(
    session: &PersistedAgentSession,
    device: Option<&str>,
    field: &str,
    scope: CandidateScope<'_>,
    now: u64,
) -> String {
    let candidates = result_candidates(session, device, scope, now);
    let fixed = fixed_guidance(scope);
    if candidates.is_empty() {
        return format!("Invalid field `{field}`: {fixed}");
    }
    let prefix = format!("Invalid field `{field}`: {fixed} Delivered candidates: [");
    let suffix = "]";
    let mut out = prefix;
    let mut included = 0usize;
    for candidate in &candidates {
        let entry = serde_json::to_string(candidate).expect("candidate serializes");
        let sep = if included == 0 { "" } else { "," };
        if out.len() + sep.len() + entry.len() + suffix.len() > MAX_CANDIDATE_GUIDANCE_BYTES {
            break;
        }
        out.push_str(sep);
        out.push_str(&entry);
        included += 1;
    }
    if included == 0 {
        return format!("Invalid field `{field}`: {fixed}");
    }
    out.push_str(suffix);
    out
}

pub(crate) fn format_field_error(
    session: &PersistedAgentSession,
    device: Option<&str>,
    field: &str,
    reason: &str,
    scope: CandidateScope<'_>,
    now: u64,
) -> AgentError {
    let guidance = format_guidance(session, device, field, scope, now);
    AgentError {
        kind: AgentErrorKind::InvalidInput,
        message: format!("{reason} {guidance}"),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

/// Determines the target device for a tool call from accepted context (without
/// fabricating or expanding authority).
pub(crate) fn accepted_device<'a>(
    session: &'a PersistedAgentSession,
    call: &ToolCall,
) -> Option<&'a str> {
    if !session.uses_request_device_tools() {
        return (!session.device_id.is_empty()).then_some(session.device_id.as_str());
    }
    let parsed = serde_json::from_str::<Value>(&call.arguments_json).ok();
    if let Some(reference) = parsed
        .as_ref()
        .and_then(|v| v.get("target_ref"))
        .and_then(Value::as_str)
    {
        let native = session
            .ui_references
            .resolve_device_alias(reference)
            .unwrap_or(reference);
        return session
            .agent_request_device(native)
            .map(|target| target.device_id.as_str());
    }
    let targets = session.admitted_agent_request_targets()?;
    if targets.len() == 1 {
        return Some(targets[0].device_id.as_str());
    }
    None
}

/// Enriches a JSON-schema failure on a handle-using tool with exact nested
/// field guidance and eligible delivered candidates.
#[inline(never)]
pub(crate) fn enrich_schema_error(
    session: &PersistedAgentSession,
    call: &ToolCall,
    schema_path: Option<&str>,
    raw_error: &str,
    now: u64,
) -> String {
    if !crate::file_model_input::uses_handles(&call.name) {
        return raw_error.to_owned();
    }
    let device = accepted_device(session, call);
    let parsed = serde_json::from_str::<Value>(&call.arguments_json).ok();
    let Some((field, scope)) = detect_schema_field(&call.name, schema_path, parsed.as_ref()) else {
        return raw_error.to_owned();
    };
    let guidance = format_guidance(session, device, &field, scope, now);
    format!("{raw_error} {guidance}")
}

fn detect_schema_field<'a>(
    tool: &str,
    schema_path: Option<&str>,
    input: Option<&'a Value>,
) -> Option<(String, CandidateScope<'a>)> {
    let change = input
        .and_then(|v| v.get("change"))
        .and_then(Value::as_str)
        .filter(|s| is_handle_shape(s, 'c'));

    // First inspect normalized schema_path if present (e.g. "/sources/1/file", "/output/directory").
    if let Some(path) = schema_path {
        let field = pointer_to_field_path(path);
        if tool == crate::provider_preflight::text_file::RESTORE_CHANGES_TOOL {
            if field == "change" || field.is_empty() && change.is_none() {
                return Some(("change".into(), CandidateScope::Change));
            }
            if field.starts_with("files") {
                if let Some(c) = change {
                    if field.ends_with(".directory") {
                        return Some((field, CandidateScope::RestoreDirectory { change: c }));
                    }
                    return Some((field, CandidateScope::RestoreFile { change: c }));
                }
                return Some((field, CandidateScope::Change));
            }
            if field.starts_with("overwrite") {
                if let Some(c) = change {
                    if field.ends_with(".directory") {
                        return Some((field, CandidateScope::RestoreDirectory { change: c }));
                    }
                    return Some((
                        field,
                        CandidateScope::RestoreOverwrite {
                            change: c,
                            selected: None,
                        },
                    ));
                }
                return Some((field, CandidateScope::Change));
            }
        }
        if field == "attachment.file" {
            return Some((field, CandidateScope::CreatedFile));
        }
        if field == "output.directory" || field == "directory" {
            return Some((field, CandidateScope::Directory));
        }
        if field == "file" || field == "source.file" || field.ends_with(".file") {
            return Some((field, CandidateScope::File));
        }
    }

    // Fallback: inspect raw input for missing / null / `"null"` / invalid handle fields.
    let obj = input?.as_object()?;
    if tool == crate::provider_preflight::text_file::RESTORE_CHANGES_TOOL {
        if !obj
            .get("change")
            .and_then(Value::as_str)
            .is_some_and(|s| is_handle_shape(s, 'c'))
        {
            return Some(("change".into(), CandidateScope::Change));
        }
        let c = obj["change"].as_str()?;
        for list in ["files", "overwrite"] {
            if let Some(items) = obj.get(list).and_then(Value::as_array) {
                for (i, item) in items.iter().enumerate() {
                    if let Some(map) = item.as_object() {
                        if let Some(dir) = map.get("directory")
                            && !dir.as_str().is_some_and(|s| is_handle_shape(s, 'd'))
                        {
                            return Some((
                                format!("{list}[{i}].directory"),
                                CandidateScope::RestoreDirectory { change: c },
                            ));
                        }
                        if let Some(f) = map.get("file")
                            && !f.as_str().is_some_and(|s| is_handle_shape(s, 'f'))
                        {
                            let scope = if list == "overwrite" {
                                CandidateScope::RestoreOverwrite {
                                    change: c,
                                    selected: None,
                                }
                            } else {
                                CandidateScope::RestoreFile { change: c }
                            };
                            return Some((format!("{list}[{i}].file"), scope));
                        }
                    } else if !item.as_str().is_some_and(|s| is_handle_shape(s, 'f')) {
                        let scope = if list == "overwrite" {
                            CandidateScope::RestoreOverwrite {
                                change: c,
                                selected: None,
                            }
                        } else {
                            CandidateScope::RestoreFile { change: c }
                        };
                        return Some((format!("{list}[{i}]"), scope));
                    }
                }
            }
        }
        return None;
    }

    if tool == "browser_upload_file" {
        if !obj
            .get("file")
            .and_then(Value::as_str)
            .is_some_and(|s| is_handle_shape(s, 'f'))
        {
            return Some(("file".into(), CandidateScope::File));
        }
        return None;
    }

    if crate::document_model_ids::copy_tool(tool)
        && let Some(out) = obj.get("output").and_then(Value::as_object)
        && let Some(dir) = out.get("directory")
        && !dir.as_str().is_some_and(|s| is_handle_shape(s, 'd'))
    {
        return Some(("output.directory".into(), CandidateScope::Directory));
    }

    if crate::provider_preflight::text_file::selection::supports(tool) {
        if crate::provider_preflight::text_file::selection::multiple(tool) {
            if let Some(sources) = obj.get("sources").and_then(Value::as_array) {
                for (i, item) in sources.iter().enumerate() {
                    if !item
                        .get("file")
                        .and_then(Value::as_str)
                        .is_some_and(|s| is_handle_shape(s, 'f'))
                    {
                        return Some((format!("sources[{i}].file"), CandidateScope::File));
                    }
                }
            } else {
                return Some(("sources[0].file".into(), CandidateScope::File));
            }
        } else if !obj
            .get("source")
            .and_then(|s| s.get("file"))
            .and_then(Value::as_str)
            .is_some_and(|s| is_handle_shape(s, 'f'))
        {
            return Some(("source.file".into(), CandidateScope::File));
        }
    }

    if tool == crate::tool_names::INSPECT_FILES
        || tool == crate::tool_names::SEARCH_TEXT_FILES
        || crate::provider_preflight::ArtifactCallPreflight::supports(tool)
        || tool == crate::tool_names::MATERIALIZE_SKILL_BUNDLE
    {
        let required = matches!(
            tool,
            crate::tool_names::INSPECT_FILES | crate::tool_names::SEARCH_TEXT_FILES
        );
        match obj.get("directory") {
            None if required => return Some(("directory".into(), CandidateScope::Directory)),
            Some(v) if !v.as_str().is_some_and(|s| is_handle_shape(s, 'd')) => {
                return Some(("directory".into(), CandidateScope::Directory));
            }
            _ => {}
        }
    }

    if tool == crate::tool_names::READ_TEXT_FILE {
        if obj.get("directory").is_some() || obj.get("relative_path").is_some() {
            if !obj
                .get("directory")
                .and_then(Value::as_str)
                .is_some_and(|s| is_handle_shape(s, 'd'))
            {
                return Some(("directory".into(), CandidateScope::Directory));
            }
            return None;
        }
        if !obj
            .get("file")
            .and_then(Value::as_str)
            .is_some_and(|s| is_handle_shape(s, 'f'))
        {
            return Some(("file".into(), CandidateScope::File));
        }
        return None;
    }

    if crate::provider_preflight::text_file::TextMutationPreflight::selects_directory(tool)
        && !obj
            .get("file")
            .and_then(Value::as_str)
            .is_some_and(|s| is_handle_shape(s, 'f'))
    {
        return Some(("file".into(), CandidateScope::File));
    }

    None
}

fn pointer_to_field_path(pointer: &str) -> String {
    let cleaned = pointer
        .strip_prefix("$.")
        .or_else(|| pointer.strip_prefix('$'))
        .unwrap_or(pointer);
    if !cleaned.contains('/') {
        return cleaned.to_owned();
    }
    let mut out = String::new();
    for segment in cleaned.trim_start_matches('/').split('/') {
        if segment.is_empty() {
            continue;
        }
        if segment.bytes().all(|b| b.is_ascii_digit()) {
            out.push('[');
            out.push_str(segment);
            out.push(']');
        } else {
            if !out.is_empty() {
                out.push('.');
            }
            out.push_str(segment);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{ChatMessage, ToolCall};
    use desk_agent_protocol::{
        OperationOutput, ReadContextOutput,
        computer_use::{
            DirectoryEntryProjection, FileMetadataInspectOutput, FileMetadataProjection,
            ObjectKind, ObjectRef,
        },
        data_lineage::DestinationIdentity,
    };
    use serde_json::json;

    fn dest(connection_id: &str, model_id: &str) -> DestinationIdentity {
        DestinationIdentity::Model {
            connection_id: connection_id.into(),
            connection_revision: 1,
            model_id: model_id.into(),
            profile_revision: 1,
        }
    }

    fn session_with_two_listed_files() -> (PersistedAgentSession, String, String, String) {
        let mut s = crate::file_handles::tests::session();
        let root = crate::file_model_input::tests::approve_directory(&mut s, "root-grant");
        let entry = |name: &str, token: &str| DirectoryEntryProjection {
            exact_name: Some(name.into()),
            relative_path: None,
            display_name: name.into(),
            is_directory: false,
            parent_snapshot_id: root.snapshot_id.clone(),
            byte_len: Some(12),
            modified_at: None,
            object_ref: Some(ObjectRef {
                token: token.into(),
                snapshot_id: "epoch".into(),
                object_kind: ObjectKind::File,
            }),
        };
        let output = FileMetadataInspectOutput {
            snapshot_id: "page".into(),
            entries: vec![FileMetadataProjection {
                object_ref: root.clone(),
                display_name: "root".into(),
                is_directory: true,
                byte_len: None,
                modified_at: None,
            }],
            directory_entries: vec![
                entry("secret-alpha.txt", "tok-alpha"),
                entry("secret-beta.txt", "tok-beta"),
            ],
            next_cursor: None,
            pagination_consistency: None,
            pagination_id: None,
            truncated: false,
        };
        let receipt = crate::file_handles::tests::observed(
            &mut s,
            crate::tool_names::INSPECT_FILES,
            "call-list",
            json!({}),
            json!({"directory_request_id": "root-grant"}),
            json!(OperationOutput::ReadContext(
                ReadContextOutput::FileMetadataInspect(output)
            )),
        );
        // Give the issuing assistant call the gateway label (as real runs do),
        // and clear explicit allowed_destinations on the receipt so it relies
        // on the issuing assistant call's gateway authority.
        let owner_env = s.conversation[0].data_envelope.clone();
        s.conversation[1].data_envelope = owner_env;
        let receipt_id = receipt.message_id.clone();
        if let Some(msg) = s
            .conversation
            .iter_mut()
            .find(|m| m.message_id == receipt_id)
            && let Some(env) = msg.data_envelope.as_mut()
        {
            env.allowed_destinations.clear();
        }
        // User prose mentions f2 — must NEVER count as server delivery evidence.
        s.conversation[0].text = "read file f2 please".into();

        let f1 = s
            .ui_references
            .file_alias_for_message(&receipt_id, Some("secret-alpha.txt"))
            .unwrap()
            .to_owned();
        let f2 = s
            .ui_references
            .file_alias_for_message(&receipt_id, Some("secret-beta.txt"))
            .unwrap()
            .to_owned();
        (s, receipt_id, f1, f2)
    }

    #[test]
    fn d_delivered_handles_only_include_projected_items_survive_pause_and_check_egress() {
        let (mut session, receipt_id, f1, f2) = session_with_two_listed_files();
        // Only f1 appears in the projected tool result; f2 is only mentioned in user prose.
        let projected_msgs = vec![
            session.conversation[0].clone(),
            ChatMessage::tool_result(
                &receipt_id,
                "call-list",
                json!({"ReadContext":{"FileMetadataInspect":{"entries":[{"file": f1}]}}})
                    .to_string(),
            ),
        ];
        session.delivered_handles =
            DeliveredHandles::from_projected_messages(&projected_msgs, &session.ui_references);

        // Save + reload across approval pause keeps identical delivery evidence.
        let encoded = session.encode_json_for_storage().unwrap();
        let reloaded = PersistedAgentSession::decode_json(&encoded).unwrap();

        // String "null" in required `file` reports ONLY f1, never f2 or file names/paths.
        let bad_call = ToolCall {
            id: "c-bad".into(),
            name: crate::tool_names::READ_TEXT_FILE.into(),
            arguments_json: json!({"file": "null"}).to_string(),
        };
        let enriched =
            enrich_schema_error(&reloaded, &bad_call, Some("/file"), "invalid file", 100);
        assert!(
            enriched.contains(&f1),
            "delivered handle f1 should be suggested: {enriched}"
        );
        assert!(
            !enriched.contains(&f2),
            "undelivered handle f2 must not be suggested: {enriched}"
        );
        assert!(
            !enriched.contains("secret-alpha.txt"),
            "file name must never leak: {enriched}"
        );

        // Retrying with the suggested f1 passes file_model_input::expand_handles.
        let mut retry_val = json!({"file": f1});
        crate::file_model_input::expand_handles(
            crate::tool_names::READ_TEXT_FILE,
            &mut retry_val,
            &reloaded,
            "device",
            "c-retry",
            100,
        )
        .expect("retrying with suggested f1 must pass");

        // Nested fields: Office `sources[1].file`.
        let office_bad = ToolCall {
            id: "c-office".into(),
            name: crate::tool_names::INSPECT_SPREADSHEETS.into(),
            arguments_json: json!({"sources": [{"file": f1}, {"file": "bad"}]}).to_string(),
        };
        let office_err = enrich_schema_error(
            &reloaded,
            &office_bad,
            Some("/sources/1/file"),
            "invalid pattern",
            100,
        );
        assert!(office_err.contains("sources[1].file"), "{office_err}");
        assert!(office_err.contains(&f1), "{office_err}");

        // Switching gateway invalidates empty-allowed_destinations receipt whose
        // issuing assistant call was bound to the original gateway.
        let mut switched = reloaded.clone();
        switched.conversation[0]
            .data_envelope
            .as_mut()
            .unwrap()
            .allowed_destinations = vec![dest("gw-other", "m2")];
        let after_switch = result_candidates(&switched, Some("device"), CandidateScope::File, 100);
        assert!(
            after_switch.is_empty(),
            "switching gateway must filter out candidates whose issuing authority no longer matches"
        );
    }

    #[test]
    fn d_read_tools_descriptions_cover_subdirectory_and_file_handle_usage() {
        let tools = crate::read_tools::ai_agent_read_tool_registry();
        let inspect = tools
            .iter()
            .find(|t| t.name() == crate::tool_names::INSPECT_FILES)
            .unwrap();
        let relative_path_desc =
            inspect.spec.parameters_schema["properties"]["relative_path"]["description"]
                .as_str()
                .unwrap();
        assert!(
            relative_path_desc.contains("POSIX relative subdirectory path")
                && inspect.spec.description.contains("relative_path")
        );

        let read_text = tools
            .iter()
            .find(|t| t.name() == crate::tool_names::READ_TEXT_FILE)
            .unwrap();
        assert!(
            read_text
                .spec
                .description
                .contains(r#"Pass EITHER {file: "fN"}"#)
        );
        assert!(
            read_text
                .spec
                .description
                .contains(r#"OR {directory: "dN", relative_path: "path/to/file"}"#)
        );
    }

    #[test]
    fn merge_from_projected_messages_matches_merge_from_request() {
        let (s, _, _, _) = session_with_two_listed_files();
        let mut req = ModelRequest::text_only(
            s.conversation.clone(),
            crate::prompt::ResponseFormatSpec::None,
        );
        req.ui_references = Some(s.ui_references.clone());
        let projected = crate::ui_model_ids::project_request(&req);
        let mut by_request = DeliveredHandles::default();
        by_request.merge_from_request(&req, &s.ui_references);
        let mut by_projected = DeliveredHandles::default();
        by_projected.merge_from_projected_messages(&projected.messages, &s.ui_references);
        assert_eq!(by_projected, by_request);
        assert!(!by_projected.is_empty());
    }
}
