//! Per-policy evidence acknowledged by an accepted model turn.
//! Keep positions in immutable receipts, never duplicate content or grants.
pub(crate) mod file_overlap;

use super::{ContextPolicyKey, ModelContextState};
use crate::{
    chat::{ChatMessage, ChatRole},
    seam::ModelRequest,
    ui_references::UiReferenceState,
};
use desk_agent_protocol::computer_use::{FileContentReadOutput, TextLineRange, TextSegmentEnd};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Replay {
    #[default]
    Full,
    Receipt,
    Prefix(usize),
    Observation,
    UiReceipt(UiReceiptReason),
    Superseded(SupersededReason),
    FileOverlap(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiReceiptReason {
    Superseded,
    RootRequeried,
    WindowClosed,
    ProcessExited,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupersededReason {
    FileVersionChanged,
    FileRangeCovered,
    CommandRerun,
}

impl Replay {
    pub(crate) fn needs_history(&self) -> bool {
        matches!(
            self,
            Self::Receipt | Self::Prefix(_) | Self::UiReceipt(_) | Self::Superseded(_)
        )
    }
}

pub(super) const ACTIVE_LIMIT: usize = 512;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delivery {
    pub replay: Replay,
    pub lines: Vec<TextLineRange>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSource {
    pub message: String,
    pub shown: Vec<TextLineRange>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolHistory {
    pub active: BTreeMap<String, Delivery>,
    pub files: Vec<Vec<FileSource>>,
    pub growth: Vec<usize>,
}

pub(crate) fn name(message: &ChatMessage) -> Option<&str> {
    Some(&message.data_envelope.as_ref()?.provenance.source_tool_name)
}

pub(crate) const POST_ANSWER_RELEASE_MIN_BYTES: usize = 8 * 1024;

pub(crate) fn eligible(message: &ChatMessage) -> bool {
    if message.raw_result.is_some()
        || !message.image_data_urls.is_empty()
        || message.attachment_read.is_some()
    {
        return false;
    }
    let Some(tool) = name(message) else {
        return false;
    };
    if tool == "exec_command" {
        if message.data_envelope.is_none()
            || message.tool_call_id.as_deref().is_none_or(str::is_empty)
        {
            return false;
        }
        let is_settled_exec = || {
            matches!(
                serde_json::from_str::<OperationOutput>(&message.text),
                Ok(OperationOutput::Exec(exec)) if !exec.outcome_unknown()
            )
        };
        return match message.role {
            ChatRole::Tool => {
                let status_ok = matches!(
                    message.tool_status,
                    Some(ToolStatus::Completed | ToolStatus::Failed)
                ) || (message.tool_status.is_none() && message.tool_ok.is_some());
                status_ok && (message.background_task_id.is_none() || is_settled_exec())
            }
            ChatRole::UntrustedOutput => {
                // Align with `model_egress::is_provider_output` so `exact.rs`
                // recall passes egress authorization.
                message
                    .background_task_id
                    .as_deref()
                    .is_some_and(|id| !id.is_empty())
                    && is_settled_exec()
            }
            _ => false,
        };
    }
    message.role == ChatRole::Tool
        && message.is_tool_evidence()
        && message.background_task_id.is_none()
        && matches!(
            tool,
            "read_text_file"
                | "inspect_files"
                | "search_text_files"
                | "inspect_desktop_ui"
                | "read_terminal_output"
                | "read_process_list"
                | "read_network_ports"
                | "read_service_status"
                | "read_container_list"
                | "list_applications"
                | "fetch_public_web_page"
        )
}

pub(crate) fn file(message: &ChatMessage) -> Option<FileContentReadOutput> {
    if name(message) != Some("read_text_file") {
        return None;
    }
    let desk_agent_protocol::OperationOutput::ReadContext(
        desk_agent_protocol::ReadContextOutput::FileContentRead(read),
    ) = serde_json::from_str(&message.text).ok()?
    else {
        return None;
    };
    Some(read)
}

pub(crate) fn merge_lines(rows: &mut Vec<TextLineRange>) {
    rows.sort_by_key(|r| r.start_line);
    rows.dedup_by(|r, prior| {
        if r.start_line <= prior.end_line.saturating_add(1) {
            prior.end_line = prior.end_line.max(r.end_line);
            true
        } else {
            false
        }
    });
    rows.truncate(32);
}

pub(crate) fn complete_lines(read: &FileContentReadOutput) -> Vec<TextLineRange> {
    if !read.segments.is_empty() {
        return read
            .segments
            .iter()
            .filter(|s| s.reason != TextSegmentEnd::PartialLine)
            .filter_map(|s| s.returned)
            .collect();
    }
    let end_line = read
        .end_line
        .saturating_sub(u64::from(read.next_start_byte.is_some()));
    if read.start_line == 0 || end_line < read.start_line {
        return Vec::new();
    }
    vec![TextLineRange {
        start_line: read.start_line,
        end_line,
    }]
}

impl ToolHistory {
    pub(crate) fn handoff<'a>(
        &'a self,
        refs: &'a UiReferenceState,
    ) -> impl Iterator<Item = String> + 'a {
        self.files.iter().enumerate().flat_map(move |(group, sources)| {
            sources.iter().filter_map(move |source| {
                let file = refs.file_alias_for_message(&source.message, None)?;
                let id = refs.message_alias(&source.message)?;
                let ranges = source.shown.iter()
                    .map(|r| format!("{}-{}", r.start_line, r.end_line))
                    .collect::<Vec<_>>().join(",");
                Some(format!("Saved {file} (historical group {}) {id}, shown [{ranges}]. Recall with load_conversation_history(result_message_id).", group + 1))
            })
        })
    }

    pub(crate) fn needs_history(&self) -> bool {
        !self.files.is_empty() || self.active.values().any(|d| d.replay.needs_history())
    }
    pub(crate) fn aliases(&self) -> impl Iterator<Item = &str> {
        self.files
            .iter()
            .flatten()
            .map(|s| s.message.as_str())
            .chain(
                self.active
                    .iter()
                    .filter(|(_, d)| !matches!(d.replay, Replay::Full))
                    .map(|(id, _)| id.as_str()),
            )
    }

    pub(crate) fn checkpoint(
        &self,
        conversation: &[ChatMessage],
        through: &str,
        refs: &UiReferenceState,
    ) -> Self {
        let mut next = Self {
            active: self.active.clone(),
            ..Self::default()
        };
        let Some(end) = conversation.iter().position(|m| m.message_id == through) else {
            return Self::default();
        };
        let mut versions = Vec::new();
        let mut extra = Vec::new();
        let previous = self
            .files
            .iter()
            .flatten()
            .map(|s| (s.message.as_str(), s))
            .collect::<BTreeMap<_, _>>();
        for m in conversation[..=end].iter().rev() {
            let delivery = next.active.remove(&m.message_id);
            let existing = previous.get(m.message_id.as_str());
            if delivery.is_none() && existing.is_none() {
                continue;
            }
            let Some(read) = file(m) else { continue };
            let recoverable = complete_lines(&read);
            if recoverable.is_empty() {
                continue;
            }
            let source = FileSource {
                message: m.message_id.clone(),
                shown: delivery
                    .map(|d| d.lines)
                    .unwrap_or_else(|| existing.unwrap().shown.clone()),
            };
            let Some(alias) = refs.file_alias_for_message(&m.message_id, None) else {
                continue;
            };
            let identity = (alias, read.sha256, read.byte_len);
            if let Some(i) = versions.iter().position(|v| v == &identity) {
                extra.push((i, source));
            } else if versions.len() < 32 {
                versions.push(identity);
                next.files.push(vec![source]);
            }
        }
        while serde_json::to_vec(&next.files).unwrap().len() > 16384 {
            next.files.pop();
        }
        for (i, s) in extra {
            let Some(group) = next.files.get_mut(i) else {
                continue;
            };
            if group.len() >= 8
                || group
                    .iter()
                    .any(|old| old.shown == s.shown && !s.shown.is_empty())
            {
                continue;
            }
            group.push(s);
            if serde_json::to_vec(&next.files).unwrap().len() > 16384 {
                next.files[i].pop();
                break;
            }
        }
        next
    }
}

impl ModelContextState {
    pub(crate) fn tools(&self, key: &ContextPolicyKey) -> Option<&ToolHistory> {
        self.entries
            .iter()
            .find(|e| &e.policy_key == key)
            .map(|e| &e.tools)
    }

    pub(crate) fn result_aliases(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().flat_map(|e| e.tools.aliases())
    }
}

pub(crate) struct Accepted {
    key: ContextPolicyKey,
    updates: Vec<(String, Delivery)>,
    growth: usize,
    recalled: Vec<(String, Vec<TextLineRange>)>,
}

impl Accepted {
    #[cfg(test)]
    pub(crate) fn capture(
        state: &ModelContextState,
        key: &ContextPolicyKey,
        request: &ModelRequest,
        sent: &HashSet<String>,
    ) -> Option<Box<Self>> {
        Self::capture_inner(state, key, request, sent, None)
    }

    pub(crate) fn capture_with_projected(
        state: &ModelContextState,
        key: &ContextPolicyKey,
        request: &ModelRequest,
        sent: &HashSet<String>,
        projected_request: &ModelRequest,
    ) -> Option<Box<Self>> {
        Self::capture_inner(state, key, request, sent, Some(projected_request))
    }

    fn capture_inner(
        state: &ModelContextState,
        key: &ContextPolicyKey,
        request: &ModelRequest,
        sent: &HashSet<String>,
        pre_projected: Option<&ModelRequest>,
    ) -> Option<Box<Self>> {
        let history = state.tools(key)?;
        let projected = std::cell::LazyCell::new(|| {
            let req: std::borrow::Cow<'_, ModelRequest> = match pre_projected {
                Some(existing) => std::borrow::Cow::Borrowed(existing),
                None => std::borrow::Cow::Owned(crate::ui_model_ids::project_request(request)),
            };
            let loc_map: std::collections::HashMap<String, usize> = req
                .result_locators
                .iter()
                .enumerate()
                .map(|(i, l)| (l.message_id.clone(), i))
                .collect();
            let msg_map: std::collections::HashMap<String, usize> = req
                .messages
                .iter()
                .enumerate()
                .map(|(i, m)| (m.message_id.clone(), i))
                .collect();
            (req, loc_map, msg_map)
        });
        let req_locators: std::collections::HashMap<&str, &crate::result_model_ids::ResultLocator> =
            request
                .result_locators
                .iter()
                .map(|l| (l.message_id.as_str(), l))
                .collect();
        let mut updates = Vec::new();
        // Reserve space for explicit views first. Rewriting an existing entry
        // consumes no slot, even if hundreds of observations retire together.
        let mut free = ACTIVE_LIMIT.saturating_sub(history.active.len());
        for loc in &request.result_locators {
            if !matches!(loc.replay, Replay::Full | Replay::FileOverlap(_))
                && !history.active.contains_key(&loc.message_id)
                && sent.contains(&loc.message_id)
            {
                free = free.checked_sub(1)?;
            }
        }
        let mut recalled = Vec::new();
        let mut growth = 0usize;
        for msg in &request.messages {
            if !sent.contains(&msg.message_id) {
                continue;
            }
            if crate::ui_references::is_history_result(msg)
                && msg.tool_ok == Some(true)
                && let Some(refs) = request.ui_references.as_ref()
                && let Ok(page) = serde_json::from_str::<Value>(&msg.text)
                && let Some(alias) = page["source"].as_str()
                && let Ok(source) = refs.expand_strict_message_id(alias)
                && let Ok(rows) =
                    serde_json::from_value::<Vec<TextLineRange>>(page["shown_lines"].clone())
            {
                recalled.push((source, rows));
            }
            if !eligible(msg) {
                continue;
            }
            let Some(&locator) = req_locators.get(msg.message_id.as_str()) else {
                continue;
            };
            // Only commit views which survived the final wire projection.
            let locator = if matches!(
                locator.replay,
                Replay::FileOverlap(_)
                    | Replay::UiReceipt(_)
                    | Replay::Superseded(_)
                    | Replay::Receipt
            ) {
                let (ref req, ref loc_map, _) = *projected;
                let idx = *loc_map.get(msg.message_id.as_str())?;
                &req.result_locators[idx]
            } else {
                locator
            };
            let old = history.active.get(&msg.message_id);
            if old.is_some_and(|d| d.replay == locator.replay) {
                continue;
            }
            if old.is_none() && matches!(locator.replay, Replay::Full | Replay::FileOverlap(_)) {
                if free == 0 {
                    continue;
                }
                free -= 1;
            }
            let mut delivery = old.cloned().unwrap_or_default();
            delivery.replay = locator.replay.clone();
            if matches!(delivery.replay, Replay::Full)
                && let Some(read) = file(msg)
            {
                delivery.lines = complete_lines(&read);
                if locator.text_read
                    == Some(
                        crate::provider_preflight::text_file::read_window::ReadMode::Continuation,
                    )
                {
                    for r in &mut delivery.lines {
                        r.start_line += 1;
                    }
                    delivery.lines.retain(|r| r.start_line <= r.end_line);
                }
            }
            updates.push((msg.message_id.clone(), delivery));
        }
        if !updates.is_empty() {
            let (ref req, _, ref msg_map) = *projected;
            for (msg_id, d) in &mut updates {
                let Some(&idx) = msg_map.get(msg_id.as_str()) else {
                    continue;
                };
                let m = &req.messages[idx];
                if matches!(d.replay, Replay::FileOverlap(_)) {
                    d.lines = file_overlap::shown(m);
                } else if matches!(d.replay, Replay::Prefix(_))
                    && let Ok(v) = serde_json::from_str::<Value>(&m.text)
                    && let Some(start) = v["lines"][0].as_u64().filter(|n| *n > 0)
                    && let Some(text) = v["text_fragment"].as_str()
                {
                    let count = text.matches('\n').count() as u64;
                    if count > 0 && start + count - 1 <= v["lines"][1].as_u64().unwrap_or(0) {
                        d.lines = vec![TextLineRange {
                            start_line: start,
                            end_line: start + count - 1,
                        }];
                    }
                }
                if !history.active.contains_key(&m.message_id) {
                    growth = growth.saturating_add(m.text.len());
                }
            }
        }
        Some(Box::new(Self {
            key: key.clone(),
            updates,
            growth,
            recalled,
        }))
    }

    pub(crate) fn apply(
        self,
        state: &mut ModelContextState,
        refs: &mut UiReferenceState,
    ) -> Result<(), desk_agent_protocol::AgentError> {
        let Some(entry) = state.entries.iter_mut().find(|e| e.policy_key == self.key) else {
            return Ok(());
        };
        entry.tools.active.extend(self.updates);
        for (id, rows) in self.recalled {
            if let Some(active) = entry.tools.active.get_mut(&id) {
                active.lines.extend(rows);
                merge_lines(&mut active.lines);
            } else if let Some(source) = entry
                .tools
                .files
                .iter_mut()
                .flatten()
                .find(|s| s.message == id)
            {
                source.shown.extend(rows);
                merge_lines(&mut source.shown);
            }
        }
        while serde_json::to_vec(&entry.tools.files).unwrap().len() > 16384 {
            entry.tools.files.pop();
        }
        entry.tools.growth.push(self.growth);
        if entry.tools.growth.len() > 4 {
            entry.tools.growth.remove(0);
        }
        refs.register_message_ids(entry.tools.aliases())?;
        Ok(())
    }
}

use desk_agent_protocol::{
    ExecOutputStreams, OperationOutput, ReadContextOutput, agent_event::ToolStatus,
};
use serde_json::{Value, json};

/// Only typed, settled observation results may be replaced. Never infer
/// success, stream boundaries or limits from rendered tool text.
pub(crate) fn facts(m: &ChatMessage, refs: &UiReferenceState, replay: &Replay) -> Option<Value> {
    if !eligible(m) {
        return None;
    }
    let tool_name = name(m)?;
    let is_exec = tool_name == "exec_command";
    if is_exec {
        match m.role {
            ChatRole::Tool => {
                if !matches!(
                    m.tool_status,
                    Some(ToolStatus::Completed | ToolStatus::Failed) | None
                ) {
                    return None;
                }
            }
            ChatRole::UntrustedOutput => {}
            _ => return None,
        }
    } else if m.tool_status != Some(ToolStatus::Completed) {
        return None;
    }
    let mut reserve_host_call = false;
    let mut value = if tool_name == "fetch_public_web_page" {
        // Parse only non-sensitive metadata: `facts()` runs before redaction,
        // so raw URLs, `sha256`, and excerpt bodies must never be copied here.
        let raw = serde_json::from_str::<Value>(&m.text).ok()?;
        let raw_content_type = raw.get("content_type").and_then(Value::as_str)?;
        // Strip parameters and allow only safe MIME characters since `render()`
        // runs after `redact_message()`.
        let content_type = raw_content_type
            .split(';')
            .next()
            .unwrap_or_default()
            .trim();
        if content_type.is_empty()
            || content_type.len() > 64
            || !content_type
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'+' | b'.' | b'-'))
        {
            return None;
        }
        let body_bytes = raw.get("body_bytes").and_then(Value::as_u64)?;
        let excerpt_bytes = raw.get("excerpt").and_then(Value::as_str)?.len();
        let truncated = raw.get("truncated").and_then(Value::as_bool)?;
        let mut receipt = json!({
            "content_type": content_type,
            "body_bytes": body_bytes,
            "excerpt_bytes": excerpt_bytes,
            "truncated": truncated,
        });
        if let Some(doc) = raw.get("document").and_then(Value::as_object)
            && let (Some(source_pages), Some(converted_pages)) = (
                doc.get("source_pages").and_then(Value::as_u64),
                doc.get("converted_pages").and_then(Value::as_u64),
            )
        {
            receipt["document"] = json!({
                "source_pages": source_pages,
                "converted_pages": converted_pages,
            });
        }
        receipt
    } else {
        let output = serde_json::from_str::<OperationOutput>(&m.text).ok()?;
        match output {
            OperationOutput::ReadContext(ReadContextOutput::DesktopUiInspect(r)) => {
                let Replay::UiReceipt(reason) = replay else {
                    return None;
                };
                let mut receipt = json!({"nodes":r.nodes.len(),"truncated":r.truncated,"reason":reason,"historical_only":true});
                if let Some(wait) = r.wait {
                    receipt["wait"] = json!(wait);
                }
                receipt
            }
            OperationOutput::ReadContext(ReadContextOutput::FileContentRead(r)) => {
                let alias = refs.file_alias_for_message(&m.message_id, None)?;
                let mut receipt = json!({"file":alias,"lines":[r.start_line,r.end_line],"matches":r.matches.len(),"segments":r.segments.iter().map(|s|(s.returned,&s.reason,s.next_start_byte)).collect::<Vec<_>>(),"truncated":r.truncated,"next_start_byte":r.next_start_byte});
                if let Replay::Superseded(reason) = replay {
                    receipt["reason"] = json!(reason);
                }
                receipt
            }
            OperationOutput::ReadContext(ReadContextOutput::FileMetadataInspect(r)) => {
                json!({"entries":r.entries.len(),"children":r.directory_entries.len(),"truncated":r.truncated,"has_more":r.next_cursor.is_some()})
            }
            OperationOutput::ReadContext(ReadContextOutput::FileContentSearch(r)) => {
                json!({"scanned":r.files_scanned,"matched":r.files_matched,"skipped_sensitive":r.skipped_credential_files,"skipped_binary_or_large":r.skipped_binary_or_large_files,"truncated":r.truncated,"limit":r.truncation_reason.as_deref().filter(|s|matches!(*s,"max_bytes"|"max_files"|"max_matches"|"max_depth"))})
            }
            OperationOutput::ReadContext(ReadContextOutput::TerminalOutputInspect(r)) => {
                let total_bytes: usize = r.entries.iter().map(|e| e.content.len()).sum();
                let source_truncated = r.entries.iter().any(|e| e.source_truncated);
                let read_truncated = r.entries.iter().any(|e| e.read_truncated);
                json!({"entries":r.entries.len(),"total_bytes":total_bytes,"source_truncated":source_truncated,"read_truncated":read_truncated,"truncated":r.truncated})
            }
            OperationOutput::ReadContext(ReadContextOutput::ProcessList(r)) => {
                json!({"processes":r.processes.len(),"truncated":r.truncated})
            }
            OperationOutput::ReadContext(ReadContextOutput::NetworkPorts(r)) => {
                json!({"ports":r.ports.len(),"truncated":r.truncated})
            }
            OperationOutput::ReadContext(ReadContextOutput::ServiceStatus(r)) => {
                json!({"services":r.services.len(),"complete":r.complete,"unknown_count":r.unknown_count,"errors_count":r.errors.len(),"truncated":r.truncated,"has_more":r.next_cursor.is_some()})
            }
            OperationOutput::ReadContext(ReadContextOutput::ContainerList(r)) => {
                json!({"containers":r.containers.len(),"truncated":r.truncated})
            }
            OperationOutput::ReadContext(ReadContextOutput::ApplicationList(r)) => {
                json!({"entries":r.entries.len(),"enumeration_complete":r.enumeration_complete,"warnings_count":r.warnings.len(),"has_more":r.next_cursor.is_some()})
            }
            OperationOutput::Exec(r) if !r.outcome_unknown() => {
                use desk_agent_protocol::agent_event::{ToolAuthority, ToolAuthorization};
                let omits_host_call = m.tool_status == Some(ToolStatus::Completed)
                    && m.tool_ok != Some(false)
                    && matches!(
                        m.authorization,
                        None | Some(ToolAuthorization {
                            authority: ToolAuthority::PolicyAuto | ToolAuthority::DirectoryScope,
                            concrete_call_reviewed: false,
                        })
                    );
                reserve_host_call = !omits_host_call;
                let mut receipt = match r.streams {
                    ExecOutputStreams::Split {
                        stdout_total_bytes,
                        stderr_total_bytes,
                        stdout_truncated,
                        stderr_truncated,
                        ..
                    } => json!({
                        "started": r.started,
                        "exit_code": r.exit_code,
                        "stdout_bytes": stdout_total_bytes,
                        "stderr_bytes": stderr_total_bytes,
                        "stdout_truncated": stdout_truncated,
                        "stderr_truncated": stderr_truncated,
                    }),
                    ExecOutputStreams::PtyCombined {
                        terminal,
                        truncated,
                    } => json!({
                        "started": r.started,
                        "exit_code": r.exit_code,
                        "terminal_bytes": terminal.len(),
                        "truncated": truncated,
                    }),
                };
                if let Some(signal) = r.termination_signal {
                    receipt["termination_signal"] = json!(signal);
                }
                if let Some(failure) = r.failure {
                    receipt["failure_kind"] = json!(failure.kind);
                }
                if !r.diagnostics.is_empty() {
                    receipt["diagnostics_count"] = json!(r.diagnostics.len());
                }
                if let Some(fc) = r.file_changes {
                    receipt["file_changes"] = json!({
                        "count": fc.changes.len(),
                        "snapshot": fc.snapshot,
                        "truncated": fc.truncated,
                        "has_recovery_id": fc.recovery_id.is_some(),
                    });
                }
                if let Replay::Superseded(reason) = replay {
                    receipt["reason"] = json!(reason);
                }
                receipt
            }
            _ => return None,
        }
    };
    value["kind"] = tool_name.into();
    value["result_message_id"] = refs
        .message_alias(&m.message_id)
        .unwrap_or("msg4294967295")
        .into();
    value["body"] = "omitted".into();
    let limit = if reserve_host_call { 384 } else { 512 };
    (value.to_string().len() <= limit).then_some(value)
}

pub(crate) fn projections(request: &ModelRequest) -> BTreeMap<String, (Replay, Value)> {
    let Some(refs) = &request.ui_references else {
        return BTreeMap::new();
    };
    let msg_by_id: std::collections::HashMap<&str, &ChatMessage> = request
        .messages
        .iter()
        .map(|m| (m.message_id.as_str(), m))
        .collect();
    request
        .result_locators
        .iter()
        .filter(|l| l.replay.needs_history())
        .filter_map(|l| {
            refs.message_alias(&l.message_id)?;
            let &m = msg_by_id.get(l.message_id.as_str())?;
            Some((
                l.message_id.clone(),
                (l.replay.clone(), facts(m, refs, &l.replay)?),
            ))
        })
        .collect()
}

fn allow_partial(tool: &str, arguments: &str, facts: &Value) -> bool {
    let Ok(args) = serde_json::from_str::<Value>(arguments) else {
        return false;
    };
    match tool {
        "read_text_file" => {
            use desk_agent_protocol::computer_use::TextReadSelection::*;
            matches!(
                crate::provider_preflight::text_file::read_window::model_selection(args),
                Some(
                    Whole
                        | Lines {
                            max_lines: None,
                            ..
                        }
                        | Search { .. }
                )
            ) && facts["next_start_byte"].is_null()
        }
        "inspect_files" => facts["has_more"] == false,
        "search_text_files" => args["output_mode"] != "lines",
        "exec_command" => args["io_mode"] != "pty" && args["run_in_background"] != true,
        _ => false,
    }
}

// Work only on already authorized and redacted text. A unit that cannot
// stand on its own stays full and is charged by the final wire measurement.
fn partial_view(tool: &str, projected: &Value, bytes: usize, mut value: Value) -> Option<Value> {
    value["body"] = "partial; use load_conversation_history for saved content".into();
    match tool {
        "read_text_file" if projected["content_utf8"].is_string() => {
            let text = projected["content_utf8"].as_str()?;
            let start = value["lines"][0].as_u64()?;
            let end = value["lines"][1].as_u64()?;
            if text.len() <= bytes || text.lines().count() as u64 != end.checked_sub(start)? + 1 {
                return None;
            }
            let head = &text[..text.floor_char_boundary(bytes)];
            let shown = &head[..=head.rfind('\n')?];
            let next = start + shown.matches('\n').count() as u64;
            value["text_fragment"] = shown.into();
            value["shown_lines"] = json!([start, next - 1]);
            value["next_saved_line"] = next.into();
        }
        "exec_command" => {
            let mut left = bytes;
            for stream in ["stderr", "stdout"] {
                let Some(text) = projected[stream].as_str().filter(|s| !s.is_empty()) else {
                    continue;
                };
                let size = if stream == "stderr"
                    && projected["stdout"].as_str().is_some_and(|s| !s.is_empty())
                {
                    left / 2
                } else {
                    left
                };
                let start = text.ceil_char_boundary(text.len().saturating_sub(size));
                value[format!("{stream}_tail")] = text[start..].into();
                value[format!("{stream}_omitted_bytes")] = start.into();
                left -= text.len() - start;
            }
            if left == bytes {
                return None;
            }
        }
        "read_text_file" | "search_text_files" | "inspect_files" => {
            let keys: &[&str] = match tool {
                "read_text_file" => &["matches"],
                "search_text_files" => &["files"],
                _ => &["directories", "files"],
            };
            let mut left = bytes;
            for &key in keys {
                let Some(rows) = projected[key].as_array() else {
                    continue;
                };
                let mut selected = Vec::new();
                for row in rows {
                    let mut item = row.clone();
                    if tool == "search_text_files" {
                        let hits = row["text"]
                            .as_str()?
                            .lines()
                            .filter(|line| {
                                line.split_once(':')
                                    .is_some_and(|(line, _)| line.parse::<u64>().is_ok())
                            })
                            .collect::<Vec<_>>();
                        if hits.is_empty() {
                            return None;
                        }
                        item["text"] = hits.join("\n").into();
                    }
                    let size = item.to_string().len() + 1;
                    if size > left {
                        break;
                    }
                    left -= size;
                    selected.push(item);
                }
                if !selected.is_empty() {
                    value[key] = Value::Array(selected);
                }
            }
            if left == bytes {
                return None;
            }
        }
        _ => return None,
    }
    Some(value)
}

pub(crate) fn render(m: &mut ChatMessage, (replay, mut value): (Replay, Value)) {
    if let Replay::Prefix(bytes) = replay {
        let Ok(projected) = serde_json::from_str::<Value>(&m.text) else {
            return;
        };
        let Some(partial) = partial_view(name(m).unwrap_or_default(), &projected, bytes, value)
        else {
            return;
        };
        value = partial;
    }
    m.replace_identifiers(value.to_string());
}

pub(crate) fn clear_retired_overlap_bases(active: &mut BTreeMap<String, Delivery>) -> bool {
    let retired_bases: HashSet<String> = active
        .iter()
        .filter(|(_, d)| {
            matches!(
                d.replay,
                Replay::Receipt | Replay::Prefix(_) | Replay::UiReceipt(_) | Replay::Superseded(_)
            )
        })
        .map(|(id, _)| id.clone())
        .collect();
    if retired_bases.is_empty() {
        return false;
    }
    let mut cleared = false;
    for delivery in active.values_mut() {
        if let Replay::FileOverlap(base) = &delivery.replay
            && retired_bases.contains(base)
        {
            delivery.replay = Replay::Full;
            cleared = true;
        }
    }
    cleared
}

pub(crate) fn reserve(growth: &[usize], history: usize) -> usize {
    let mut sizes = growth.to_vec();
    sizes.sort_unstable();
    let median = if sizes.is_empty() {
        history.saturating_mul(8) / 100
    } else {
        sizes[sizes.len() / 2].saturating_add(sizes[(sizes.len() - 1) / 2]) / 2
    };
    median.saturating_mul(3).clamp(
        history.saturating_mul(15) / 100,
        history.saturating_mul(35) / 100,
    )
}

struct Cut {
    id: String,
    gain: usize,
}

struct OverlapDependent {
    id: String,
    expand_cost: usize,
}

pub(crate) struct Candidates {
    old: Vec<Cut>,
    new: Vec<(String, usize)>,
    overlap_dependents: std::collections::HashMap<String, Vec<OverlapDependent>>,
}

impl Candidates {
    pub(crate) fn collect(
        view: &super::ModelContextView,
        refs: &UiReferenceState,
        request: &ModelRequest,
        policy: &super::PinnedContextPolicy,
        protection: &super::ContextProtectionSet,
        native: &super::ContextProtectionSet,
    ) -> Option<Self> {
        let mut old = Vec::new();
        let mut new = Vec::new();
        let mut recent = 0;
        let projected = crate::ui_model_ids::project_request(request);
        let locator_ids: HashSet<&str> = request
            .result_locators
            .iter()
            .map(|l| l.message_id.as_str())
            .collect();
        let projected_by_id: std::collections::HashMap<&str, &ChatMessage> = projected
            .messages
            .iter()
            .map(|m| (m.message_id.as_str(), m))
            .collect();
        let raw_len_by_id: std::collections::HashMap<&str, usize> = request
            .messages
            .iter()
            .map(|m| {
                (
                    m.message_id.as_str(),
                    crate::token_estimate::estimate_text_tokens(&m.text),
                )
            })
            .collect();
        let mut overlap_dependents: std::collections::HashMap<String, Vec<OverlapDependent>> =
            std::collections::HashMap::new();
        for (dep_id, delivery) in &view.tools.active {
            if let Replay::FileOverlap(base_id) = &delivery.replay {
                // `projected_by_id` holds the already-folded overlap text; use the
                // unprojected message text length from `request` as a conservative
                // upper bound for expanding this dependent back to `Replay::Full`.
                let folded_len = projected_by_id
                    .get(dep_id.as_str())
                    .map_or(0, |m| crate::token_estimate::estimate_text_tokens(&m.text));
                let full_len = raw_len_by_id
                    .get(dep_id.as_str())
                    .copied()
                    .unwrap_or(folded_len);
                overlap_dependents
                    .entry(base_id.clone())
                    .or_default()
                    .push(OverlapDependent {
                        id: dep_id.clone(),
                        expand_cost: full_len.saturating_sub(folded_len),
                    });
            }
        }
        let messages = &view.messages;
        let groups = super::group_messages_for_policy(messages, policy).ok()?;
        for g in groups.iter().rev() {
            let batch = &messages[g.start..g.end];
            if !batch.iter().any(|m| !m.tool_calls.is_empty()) {
                continue;
            }
            let tool_msgs = batch.iter().filter(|m| {
                m.role == ChatRole::Tool || (m.role == ChatRole::UntrustedOutput && eligible(m))
            });
            let delivered = tool_msgs.clone().all(|m| {
                (name(m) != Some("inspect_desktop_ui")
                    && view.tools.active.contains_key(&m.message_id))
                    || m.sent_model_output.as_ref().is_some_and(|o| o.is_frozen())
            });
            if delivered {
                recent += 1;
            }
            if (delivered && (recent <= 2 || protection.protects_group(batch)))
                || native.protects_group(batch)
            {
                continue;
            }
            for m in batch
                .iter()
                .rev()
                .filter(|m| matches!(m.role, ChatRole::Tool | ChatRole::UntrustedOutput))
            {
                let id = &m.message_id;
                if name(m) == Some("inspect_desktop_ui")
                    || !eligible(m)
                    || !locator_ids.contains(id.as_str())
                    || view.tools.active.get(id).is_some_and(|d| {
                        matches!(
                            d.replay,
                            Replay::Receipt | Replay::Superseded(_) | Replay::UiReceipt(_)
                        )
                    })
                {
                    continue;
                }
                let Some(f) = facts(m, refs, &Replay::Receipt) else {
                    continue;
                };
                let Some(&body) = projected_by_id.get(id.as_str()) else {
                    continue;
                };
                let len = crate::token_estimate::estimate_text_tokens(&body.text);
                if len < 256 {
                    continue;
                }
                let gain =
                    len.saturating_sub(crate::token_estimate::estimate_value_tokens(&f) + 16);
                if delivered && view.tools.active.contains_key(id) && gain > 0 {
                    old.push(Cut {
                        id: id.clone(),
                        gain,
                    });
                }
                if !delivered
                    && !view.tools.active.contains_key(id)
                    && gain > 512
                    && let Some(call) = batch
                        .iter()
                        .flat_map(|a| &a.tool_calls)
                        .find(|call| Some(call.id.as_str()) == m.tool_call_id.as_deref())
                    && allow_partial(&call.name, &call.arguments_json, &f)
                    && let Ok(projected) = serde_json::from_str::<Value>(&body.text)
                    && partial_view(&call.name, &projected, 512, f).is_some()
                {
                    new.push((id.clone(), gain));
                }
            }
        }
        // Evict oldest eligible results first (FIFO) while preserving the
        // newest two delivered batches and protected groups.
        old.reverse();
        Some(Self {
            old,
            new,
            overlap_dependents,
        })
    }

    pub(crate) fn shorten(&self, history: &mut ToolHistory, mut needed: usize) -> (usize, bool) {
        let mut changed = 0;
        let force_all = needed == usize::MAX;
        for cut in &self.old {
            if needed == 0 {
                break;
            }
            if matches!(
                history.active[&cut.id].replay,
                Replay::Receipt | Replay::Superseded(_) | Replay::UiReceipt(_)
            ) {
                continue;
            }
            let expand_cost = self.overlap_dependents.get(&cut.id).map_or(0, |deps| {
                deps.iter()
                    .filter(|dep| {
                        matches!(
                            history.active.get(&dep.id).map(|d| &d.replay),
                            Some(Replay::FileOverlap(base)) if base == &cut.id
                        )
                    })
                    .map(|dep| dep.expand_cost)
                    .fold(0usize, usize::saturating_add)
            });
            let net_gain = cut.gain.saturating_sub(expand_cost);
            if !force_all && expand_cost > 0 && net_gain == 0 {
                continue;
            }
            history
                .active
                .get_mut(&cut.id)
                .expect("accepted result")
                .replay = Replay::Receipt;
            if let Some(deps) = self.overlap_dependents.get(&cut.id) {
                for dep in deps {
                    if let Some(delivery) = history.active.get_mut(&dep.id)
                        && matches!(&delivery.replay, Replay::FileOverlap(base) if base == &cut.id)
                    {
                        delivery.replay = Replay::Full;
                    }
                }
            }
            changed += 1;
            needed = needed.saturating_sub(net_gain);
        }
        (
            changed,
            self.old.iter().any(|cut| {
                !matches!(
                    history.active[&cut.id].replay,
                    Replay::Receipt | Replay::Superseded(_) | Replay::UiReceipt(_)
                )
            }),
        )
    }

    pub(crate) fn partial(
        &self,
        history: &mut ToolHistory,
        calls: usize,
        available: usize,
        need: usize,
    ) -> bool {
        if self.new.is_empty()
            || history.active.len() + self.new.len() > ACTIVE_LIMIT
            || self.new.len() > calls
            || self.new.len() * 8192 > available
        {
            return false;
        }
        let gains = self.new.iter().map(|(_, g)| *g).sum::<usize>();
        if gains < need + self.new.len() * 128 {
            return false;
        }
        let token_share = (gains - need) / self.new.len();
        let share = token_share.saturating_mul(3).clamp(512, 4096);
        for (id, _) in &self.new {
            history.active.insert(
                id.clone(),
                Delivery {
                    replay: Replay::Prefix(share),
                    lines: vec![],
                },
            );
        }
        true
    }
}

/// Release large delivered inline tool results to `Replay::Receipt` after a
/// normal turn answer (`>= POST_ANSWER_RELEASE_MIN_BYTES`), keeping the
/// underlying durable conversation intact. Any `FileOverlap` whose base is
/// released in this pass is downgraded to `Replay::Receipt` as well.
#[inline(never)]
pub(crate) fn release_large_inline_results(
    state: &mut ModelContextState,
    key: &ContextPolicyKey,
    conversation: &[ChatMessage],
    protection: &super::ContextProtectionSet,
    refs: &mut UiReferenceState,
) -> Result<usize, desk_agent_protocol::AgentError> {
    let Some(entry) = state.entries.iter_mut().find(|e| &e.policy_key == key) else {
        return Ok(0);
    };
    let protected_ids = &protection.protected_message_ids;
    let protected_calls = &protection.protected_tool_call_ids;
    let mut released = HashSet::new();
    let mut snapshot: Vec<(String, Replay)> = Vec::new();
    let mut overlap_dependents: Vec<(String, String)> = Vec::new();
    for msg in conversation {
        let Some(delivery) = entry.tools.active.get(&msg.message_id) else {
            continue;
        };
        let is_protected = protected_ids.contains(&msg.message_id)
            || msg
                .tool_call_id
                .as_ref()
                .is_some_and(|cid| protected_calls.contains(cid));
        if is_protected || name(msg) == Some("inspect_desktop_ui") || !eligible(msg) {
            continue;
        }
        if let Replay::FileOverlap(base_id) = &delivery.replay {
            if facts(msg, refs, &Replay::Receipt).is_some() {
                overlap_dependents.push((msg.message_id.clone(), base_id.clone()));
            }
            continue;
        }
        if !matches!(delivery.replay, Replay::Full) {
            continue;
        }
        if msg.text.len() < POST_ANSWER_RELEASE_MIN_BYTES {
            continue;
        }
        if facts(msg, refs, &Replay::Receipt).is_none() {
            continue;
        }
        released.insert(msg.message_id.clone());
    }
    if released.is_empty() {
        return Ok(0);
    }
    for (dep_id, base_id) in overlap_dependents {
        if released.contains(&base_id) {
            released.insert(dep_id);
        }
    }
    let mut to_register: Vec<String> = Vec::with_capacity(released.len());
    for id in &released {
        if let Some(d) = entry.tools.active.get_mut(id) {
            snapshot.push((id.clone(), d.replay.clone()));
            d.replay = Replay::Receipt;
            to_register.push(id.clone());
        }
    }
    if let Err(err) = refs.register_message_ids(to_register.iter().map(String::as_str)) {
        for (id, prev) in snapshot {
            if let Some(d) = entry.tools.active.get_mut(&id) {
                d.replay = prev;
            }
        }
        return Err(err);
    }
    Ok(snapshot.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_delivery_respects_explicit_selection_and_does_not_split_rows() {
        let facts = json!({"lines":[8,10],"next_start_byte":null});
        for args in [
            json!({"start_line":8,"max_lines":3}),
            json!({"ranges":[{"start_line":8,"end_line":10}]}),
            json!({"start_byte":128}),
        ] {
            assert!(!allow_partial("read_text_file", &args.to_string(), &facts));
        }
        assert!(allow_partial(
            "read_text_file",
            r#"{"start_line":8}"#,
            &facts
        ));
        assert!(!allow_partial(
            "read_text_file",
            "{}",
            &json!({"next_start_byte":50})
        ));
        assert!(!allow_partial(
            "inspect_files",
            "{}",
            &json!({"has_more":true})
        ));
        assert!(!allow_partial(
            "search_text_files",
            r#"{"output_mode":"lines"}"#,
            &json!({})
        ));
        let body = json!({"content_utf8":"start\nmiddle\nlast"});
        assert!(partial_view("read_text_file", &body, 4, facts.clone()).is_none());
        let fragment = partial_view("read_text_file", &body, 7, facts).unwrap();
        assert_eq!(fragment["text_fragment"], "start\n");
        assert_eq!(fragment["shown_lines"], json!([8, 8]));
        assert_eq!(fragment["next_saved_line"], 9);
    }

    #[test]
    fn first_delivery_keeps_separate_tails_hits_and_whole_entries() {
        let streams = json!({"stdout":"abcdefghijklmno","stderr":"retry"});
        let shown = partial_view("exec_command", &streams, 10, json!({})).unwrap();
        assert_eq!(shown["stderr_tail"], "retry");
        assert_eq!(shown["stdout_tail"], "klmno");
        assert_eq!(shown["stdout_omitted_bytes"], 10);
        let files =
            json!({"files":[{"file":"f1","text":"7-context\n8:hit\n9-context\n--\n11:hit"}]});
        let shown = partial_view("search_text_files", &files, 128, json!({})).unwrap();
        assert_eq!(shown["files"][0]["text"], "8:hit\n11:hit");
        let listing = json!({"files":[{"name":"a"},{"name":"a second long entry"}]});
        let shown = partial_view("inspect_files", &listing, 16, json!({})).unwrap();
        assert_eq!(shown["files"], json!([{"name":"a"}]));
    }

    fn test_envelope(
        tool: &str,
        call_id: &str,
        bytes: &[u8],
    ) -> desk_agent_protocol::data_lineage::DataEnvelope {
        use desk_agent_protocol::data_lineage::{
            ContentRef, DATA_ENVELOPE_SCHEMA_VERSION, DataEnvelope, DataProvenance,
            RetentionBoundary, Sensitivity,
        };
        use sha2::{Digest, Sha256};
        DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: format!("env-{call_id}"),
            content: ContentRef::ImmutableBlob {
                blob_id: format!("blob-{call_id}"),
                sha256: format!("{:x}", Sha256::digest(bytes)),
                size_bytes: bytes.len() as u64,
                media_type: "application/json".into(),
            },
            provenance: DataProvenance {
                source_provider_id: "provider".into(),
                source_tool_name: tool.into(),
                source_object_id: Some(format!("dev1:{call_id}")),
                source_envelope_ids: vec![],
            },
            sensitivity: Sensitivity::Sensitive,
            retention: RetentionBoundary {
                expires_at_unix_ms: None,
                delete_with_run: true,
            },
            allowed_destinations: vec![],
        }
    }

    fn tool_msg(
        id: &str,
        call_id: &str,
        tool: &str,
        text: String,
        status: ToolStatus,
    ) -> ChatMessage {
        let mut msg = ChatMessage::tool_result(id, call_id, text.clone());
        msg.tool_status = Some(status);
        msg.tool_ok = Some(status == ToolStatus::Completed);
        msg.data_envelope = Some(test_envelope(tool, call_id, text.as_bytes()));
        msg
    }

    #[test]
    fn allow_partial_uses_io_mode_and_excludes_background_commands() {
        let empty = json!({});
        assert!(allow_partial(
            "exec_command",
            r#"{"command":"ls","io_mode":"non_interactive"}"#,
            &empty
        ));
        assert!(!allow_partial(
            "exec_command",
            r#"{"command":"top","io_mode":"pty"}"#,
            &empty
        ));
        assert!(!allow_partial(
            "exec_command",
            r#"{"command":"sleep 10","run_in_background":true}"#,
            &empty
        ));
    }

    #[test]
    fn exec_command_relaxed_eligibility_and_facts_keep_facts_without_leaking_failure_message() {
        let refs = UiReferenceState::default();
        let failed =
            serde_json::to_string(&OperationOutput::Exec(desk_agent_protocol::ExecOutput {
                started: true,
                exit_code: Some(101),
                termination_signal: None,
                failure: Some(desk_agent_protocol::AgentError {
                    kind: desk_agent_protocol::AgentErrorKind::InvalidInput,
                    message: "SECRET_INTERNAL_POLICY_DETAIL".into(),
                    retryable: false,
                    safe_for_model: false,
                    error_code: None,
                }),
                diagnostics: vec![desk_agent_protocol::native_diagnostic::NativeDiagnostic {
                    stage: desk_agent_protocol::native_diagnostic::DiagnosticStage::ProcessCreation,
                    operation: "spawn".into(),
                    domain: "test".into(),
                    code: Some(1),
                    name: None,
                    message: "raw detail".into(),
                }],
                streams: desk_agent_protocol::ExecOutputStreams::Split {
                    stdout: "out".into(),
                    stderr: "err".repeat(500),
                    stdout_truncated: false,
                    stderr_truncated: true,
                    stdout_total_bytes: 3,
                    stderr_total_bytes: 1500,
                },
                duration_ms: 42,
                redactions: vec![],
                file_changes: Some(desk_agent_protocol::exec::ExecFileChanges {
                    snapshot: desk_agent_protocol::exec::ExecSnapshotOutcome::Taken,
                    recovery_id: Some("rec-1".into()),
                    started_at_unix_ms: 1,
                    finished_at_unix_ms: 2,
                    roots: vec![],
                    changes: vec![],
                    truncated: false,
                }),
            }))
            .unwrap();
        let m = tool_msg("m1", "c1", "exec_command", failed, ToolStatus::Failed);
        assert!(eligible(&m));
        let receipt = facts(
            &m,
            &refs,
            &Replay::Superseded(SupersededReason::CommandRerun),
        )
        .unwrap();
        let encoded = receipt.to_string();
        assert!(
            encoded.len() <= 384,
            "failed exec receipt must leave room for host_call: {encoded}"
        );
        assert!(!encoded.contains("SECRET_INTERNAL_POLICY_DETAIL"));
        assert!(!encoded.contains("raw detail"));
        assert_eq!(receipt["exit_code"], 101);
        assert_eq!(receipt["diagnostics_count"], 1);
        assert_eq!(receipt["file_changes"]["has_recovery_id"], true);
        assert_eq!(receipt["reason"], "command_rerun");

        let pty = serde_json::to_string(&OperationOutput::Exec(desk_agent_protocol::ExecOutput {
            started: true,
            exit_code: Some(0),
            termination_signal: None,
            failure: None,
            diagnostics: vec![],
            streams: desk_agent_protocol::ExecOutputStreams::PtyCombined {
                terminal: "t".repeat(2048),
                truncated: true,
            },
            duration_ms: 10,
            redactions: vec![],
            file_changes: None,
        }))
        .unwrap();
        let m_pty = tool_msg(
            "m2",
            "c2",
            "exec_command",
            pty.clone(),
            ToolStatus::Completed,
        );
        assert!(eligible(&m_pty));
        let pty_receipt = facts(&m_pty, &refs, &Replay::Receipt).unwrap();
        assert_eq!(pty_receipt["terminal_bytes"], 2048);
        assert_eq!(pty_receipt["truncated"], true);

        let mut bg = tool_msg("m3", "c3", "exec_command", pty, ToolStatus::Completed);
        bg.role = ChatRole::UntrustedOutput;
        bg.background_task_id = None;
        assert!(!eligible(&bg));
        bg.background_task_id = Some("task-1".into());
        assert!(eligible(&bg));

        let mut running = tool_msg(
            "m4",
            "c4",
            "exec_command",
            r#"{"status":"running"}"#.into(),
            ToolStatus::Running,
        );
        running.background_task_id = Some("task-2".into());
        assert!(!eligible(&running));

        let unknown =
            serde_json::to_string(&OperationOutput::Exec(desk_agent_protocol::ExecOutput {
                started: true,
                exit_code: None,
                termination_signal: None,
                failure: None,
                diagnostics: vec![],
                streams: desk_agent_protocol::ExecOutputStreams::Split {
                    stdout: String::new(),
                    stderr: String::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    stdout_total_bytes: 0,
                    stderr_total_bytes: 0,
                },
                duration_ms: 5,
                redactions: vec![],
                file_changes: None,
            }))
            .unwrap();
        let m_unknown = tool_msg("m5", "c5", "exec_command", unknown, ToolStatus::Completed);
        assert!(facts(&m_unknown, &refs, &Replay::Receipt).is_none());
    }

    #[test]
    fn extended_readonly_tools_and_web_fetch_facts_redact_sensitive_fields() {
        let refs = UiReferenceState::default();
        let fetch_json = json!({
            "schema_version": 1,
            "untrusted_external_content": true,
            "requested_url": "https://example.com/?token=SUPER_SECRET",
            "final_url": "https://example.com/final?secret=ANOTHER_SECRET",
            "title": "Doc",
            "published_at": null,
            "fetched_at": "2026-12-25T00:00:00Z",
            "content_type": "application/pdf",
            "body_bytes": 12345,
            "sha256": "deadbeef",
            "truncated": true,
            "document": { "source_pages": 10, "converted_pages": 4 },
            "excerpt": "SECRET_EXCERPT_BODY"
        })
        .to_string();
        let m_fetch = tool_msg(
            "f1",
            "cf1",
            "fetch_public_web_page",
            fetch_json,
            ToolStatus::Completed,
        );
        assert!(eligible(&m_fetch));
        let receipt = facts(&m_fetch, &refs, &Replay::Receipt).unwrap();
        let s = receipt.to_string();
        assert!(!s.contains("SUPER_SECRET"));
        assert!(!s.contains("ANOTHER_SECRET"));
        assert!(!s.contains("deadbeef"));
        assert!(!s.contains("SECRET_EXCERPT_BODY"));
        assert_eq!(receipt["content_type"], "application/pdf");
        assert_eq!(receipt["body_bytes"], 12345);
        assert_eq!(receipt["excerpt_bytes"], "SECRET_EXCERPT_BODY".len());
        assert_eq!(receipt["document"]["source_pages"], 10);
        assert_eq!(receipt["document"]["converted_pages"], 4);

        let apps = serde_json::to_string(&OperationOutput::ReadContext(
            ReadContextOutput::ApplicationList(
                desk_agent_protocol::application_launch::ApplicationCatalogPage {
                    entries: vec![],
                    next_cursor: Some("c2".into()),
                    enumeration_complete: false,
                    warnings: vec!["partial".into()],
                },
            ),
        ))
        .unwrap();
        let m_apps = tool_msg(
            "a1",
            "ca1",
            "list_applications",
            apps,
            ToolStatus::Completed,
        );
        let apps_receipt = facts(&m_apps, &refs, &Replay::Receipt).unwrap();
        assert_eq!(apps_receipt["entries"], 0);
        assert_eq!(apps_receipt["enumeration_complete"], false);
        assert_eq!(apps_receipt["warnings_count"], 1);
        assert_eq!(apps_receipt["has_more"], true);

        let svc = serde_json::to_string(&OperationOutput::ReadContext(
            ReadContextOutput::ServiceStatus(
                desk_agent_protocol::service_status::ServiceStatusOutput {
                    services: vec![],
                    truncated: true,
                    next_cursor: None,
                    scope: "system".into(),
                    collected_at_unix_ms: 1,
                    complete: false,
                    unknown_count: 2,
                    errors: vec![],
                },
            ),
        ))
        .unwrap();
        let m_svc = tool_msg(
            "s1",
            "cs1",
            "read_service_status",
            svc,
            ToolStatus::Completed,
        );
        let svc_receipt = facts(&m_svc, &refs, &Replay::Receipt).unwrap();
        assert_eq!(svc_receipt["complete"], false);
        assert_eq!(svc_receipt["unknown_count"], 2);
        assert_eq!(svc_receipt["truncated"], true);

        let term = serde_json::to_string(&OperationOutput::ReadContext(
            ReadContextOutput::TerminalOutputInspect(
                desk_agent_protocol::computer_use::TerminalOutputInspectOutput {
                    entries: vec![
                        desk_agent_protocol::computer_use::TerminalOutputProjection {
                            snapshot_id: "snap".into(),
                            display_summary: "d".into(),
                            content: "abcdef".into(),
                            redaction_count: 0,
                            recent_tail: true,
                            source_truncated: true,
                            read_truncated: false,
                            truncated: true,
                        },
                    ],
                    truncated: true,
                },
            ),
        ))
        .unwrap();
        let m_term = tool_msg(
            "t1",
            "ct1",
            "read_terminal_output",
            term,
            ToolStatus::Completed,
        );
        let term_receipt = facts(&m_term, &refs, &Replay::Receipt).unwrap();
        assert_eq!(term_receipt["entries"], 1);
        assert_eq!(term_receipt["total_bytes"], 6);
        assert_eq!(term_receipt["source_truncated"], true);
        assert_eq!(term_receipt["read_truncated"], false);
    }

    #[test]
    fn post_answer_release_releases_large_inline_and_overlap_dependents_only_for_target_policy() {
        let large_exec =
            serde_json::to_string(&OperationOutput::Exec(desk_agent_protocol::ExecOutput {
                started: true,
                exit_code: Some(0),
                termination_signal: None,
                failure: None,
                diagnostics: vec![],
                streams: desk_agent_protocol::ExecOutputStreams::Split {
                    stdout: "x".repeat(9 * 1024),
                    stderr: String::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    stdout_total_bytes: 9 * 1024,
                    stderr_total_bytes: 0,
                },
                duration_ms: 1,
                redactions: vec![],
                file_changes: None,
            }))
            .unwrap();
        let small_exec =
            serde_json::to_string(&OperationOutput::Exec(desk_agent_protocol::ExecOutput {
                started: true,
                exit_code: Some(0),
                termination_signal: None,
                failure: None,
                diagnostics: vec![],
                streams: desk_agent_protocol::ExecOutputStreams::Split {
                    stdout: "y".repeat(2 * 1024),
                    stderr: String::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    stdout_total_bytes: 2 * 1024,
                    stderr_total_bytes: 0,
                },
                duration_ms: 1,
                redactions: vec![],
                file_changes: None,
            }))
            .unwrap();
        let m_large = tool_msg(
            "big",
            "c-big",
            "exec_command",
            large_exec,
            ToolStatus::Completed,
        );
        let m_small = tool_msg(
            "small",
            "c-small",
            "exec_command",
            small_exec,
            ToolStatus::Completed,
        );
        let m_dep = ChatMessage::tool_result("dep", "c-dep", "overlap");
        let source = crate::replay::SourceContextKey::derive(
            crate::model_profile::WireProtocol::OpenAiChatCompletions,
            "t",
            "m",
            "1",
        );
        let k1 = crate::model_context::PinnedContextPolicy::new(
            source.clone(),
            1,
            crate::MIN_MODEL_CONTEXT_TOKENS,
        )
        .unwrap()
        .key();
        let k2 = crate::model_context::PinnedContextPolicy::new(
            source,
            2,
            crate::MIN_MODEL_CONTEXT_TOKENS,
        )
        .unwrap()
        .key();
        let mut active1 = BTreeMap::new();
        active1.insert(
            "big".into(),
            Delivery {
                replay: Replay::Full,
                lines: vec![],
            },
        );
        active1.insert(
            "small".into(),
            Delivery {
                replay: Replay::Full,
                lines: vec![],
            },
        );
        active1.insert(
            "dep".into(),
            Delivery {
                replay: Replay::FileOverlap("big".into()),
                lines: vec![],
            },
        );
        let mut active2 = BTreeMap::new();
        active2.insert(
            "big".into(),
            Delivery {
                replay: Replay::Full,
                lines: vec![],
            },
        );
        let mut state = ModelContextState {
            schema_version: crate::model_context::MODEL_CONTEXT_STATE_SCHEMA_VERSION,
            entries: vec![
                crate::model_context::ModelContextEntry {
                    tools: ToolHistory {
                        active: active1,
                        files: vec![],
                        growth: vec![],
                    },
                    policy_key: k1.clone(),
                    floor_group_head_message_id: None,
                    floor_after_group_head_message_id: None,
                    checkpoint: None,
                    last_used_session_version: 1,
                },
                crate::model_context::ModelContextEntry {
                    tools: ToolHistory {
                        active: active2,
                        files: vec![],
                        growth: vec![],
                    },
                    policy_key: k2.clone(),
                    floor_group_head_message_id: None,
                    floor_after_group_head_message_id: None,
                    checkpoint: None,
                    last_used_session_version: 1,
                },
            ],
        };
        let mut refs = UiReferenceState::default();
        let mut protected = crate::model_context::ContextProtectionSet::default();
        let count = release_large_inline_results(
            &mut state,
            &k1,
            &[m_large.clone(), m_small.clone(), m_dep.clone()],
            &protected,
            &mut refs,
        )
        .unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            state.tools(&k1).unwrap().active["big"].replay,
            Replay::Receipt
        );
        // `m_dep` lacks a valid envelope/`facts()`, so it must NOT be downgraded.
        assert_eq!(
            state.tools(&k1).unwrap().active["dep"].replay,
            Replay::FileOverlap("big".into())
        );
        assert_eq!(
            state.tools(&k1).unwrap().active["small"].replay,
            Replay::Full
        );
        assert_eq!(state.tools(&k2).unwrap().active["big"].replay, Replay::Full);
        assert!(refs.message_alias("big").is_some());

        let dep_exec =
            serde_json::to_string(&OperationOutput::Exec(desk_agent_protocol::ExecOutput {
                started: true,
                exit_code: Some(0),
                termination_signal: None,
                failure: None,
                diagnostics: vec![],
                streams: desk_agent_protocol::ExecOutputStreams::Split {
                    stdout: "z".repeat(2048),
                    stderr: String::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    stdout_total_bytes: 2048,
                    stderr_total_bytes: 0,
                },
                duration_ms: 1,
                redactions: vec![],
                file_changes: None,
            }))
            .unwrap();
        let m_dep_valid = tool_msg(
            "dep",
            "c-dep",
            "exec_command",
            dep_exec,
            ToolStatus::Completed,
        );
        state
            .entries
            .iter_mut()
            .find(|e| e.policy_key == k1)
            .unwrap()
            .tools
            .active
            .get_mut("big")
            .unwrap()
            .replay = Replay::Full;
        protected.protect_message("dep");
        let count_prot = release_large_inline_results(
            &mut state,
            &k1,
            &[m_large.clone(), m_small.clone(), m_dep_valid.clone()],
            &protected,
            &mut refs,
        )
        .unwrap();
        assert_eq!(count_prot, 1);
        assert_eq!(
            state.tools(&k1).unwrap().active["dep"].replay,
            Replay::FileOverlap("big".into())
        );
        state
            .entries
            .iter_mut()
            .find(|e| e.policy_key == k1)
            .unwrap()
            .tools
            .active
            .get_mut("big")
            .unwrap()
            .replay = Replay::Full;
        let count_unprot = release_large_inline_results(
            &mut state,
            &k1,
            &[m_large, m_small, m_dep_valid],
            &crate::model_context::ContextProtectionSet::default(),
            &mut refs,
        )
        .unwrap();
        assert_eq!(count_unprot, 2);
        assert_eq!(
            state.tools(&k1).unwrap().active["dep"].replay,
            Replay::Receipt
        );
        assert!(refs.message_alias("dep").is_some());
    }

    #[test]
    fn candidates_collect_allows_individual_eviction_in_mixed_batch() {
        let policy = crate::model_context::PinnedContextPolicy::new(
            crate::replay::SourceContextKey::derive(
                crate::model_profile::WireProtocol::OpenAiChatCompletions,
                "t",
                "m",
                "1",
            ),
            1,
            crate::MIN_MODEL_CONTEXT_TOKENS * 8,
        )
        .unwrap();
        let make_exec_batch = |idx: &str, include_non_eligible: bool| {
            let cid = format!("mc-{idx}");
            let mut calls = vec![crate::chat::ToolCallRef {
                id: cid.clone(),
                name: "exec_command".into(),
                arguments_json: r#"{"command":"cargo build"}"#.into(),
            }];
            if include_non_eligible {
                calls.push(crate::chat::ToolCallRef {
                    id: format!("edit-{idx}"),
                    name: "edit_text_file".into(),
                    arguments_json: "{}".into(),
                });
            }
            let a = ChatMessage::agent_tool_calls_with_replay(
                format!("ma-{idx}"),
                "",
                calls,
                crate::replay::ReplayDisposition::NotRequired {
                    source_context_key: policy.source_context_key.clone(),
                },
            );
            let payload =
                serde_json::to_string(&OperationOutput::Exec(desk_agent_protocol::ExecOutput {
                    started: true,
                    exit_code: Some(0),
                    termination_signal: None,
                    failure: None,
                    diagnostics: vec![],
                    streams: desk_agent_protocol::ExecOutputStreams::Split {
                        stdout: "o".repeat(4096),
                        stderr: String::new(),
                        stdout_truncated: false,
                        stderr_truncated: false,
                        stdout_total_bytes: 4096,
                        stderr_total_bytes: 0,
                    },
                    duration_ms: 1,
                    redactions: vec![],
                    file_changes: None,
                }))
                .unwrap();
            let mut r = tool_msg(
                &format!("mr-{idx}"),
                &cid,
                "exec_command",
                payload,
                ToolStatus::Completed,
            );
            r.sent_model_output = Some(crate::chat::SentModelOutput::Identical);
            let mut out = vec![a, r];
            if include_non_eligible {
                let mut e = tool_msg(
                    &format!("me-{idx}"),
                    &format!("edit-{idx}"),
                    "edit_text_file",
                    "edited".repeat(600),
                    ToolStatus::Completed,
                );
                e.sent_model_output = Some(crate::chat::SentModelOutput::Identical);
                out.push(e);
            }
            out
        };
        let mut msgs = Vec::new();
        msgs.extend(make_exec_batch("0", true));
        msgs.extend(make_exec_batch("1", false));
        msgs.extend(make_exec_batch("2", false));
        let mut active = BTreeMap::new();
        for id in ["mr-0", "mr-1", "mr-2"] {
            active.insert(
                id.to_owned(),
                Delivery {
                    replay: Replay::Full,
                    lines: vec![],
                },
            );
        }
        let view = crate::model_context::ModelContextView {
            tools: ToolHistory {
                active,
                files: vec![],
                growth: vec![],
            },
            notice_kind: None,
            messages: msgs.clone(),
            policy_key: policy.key(),
            floor_group_head_message_id: None,
            floor_advanced: false,
        };
        let mut req = ModelRequest::text_only(msgs, crate::prompt::ResponseFormatSpec::None);
        req.result_locators = ["0", "1", "2"]
            .into_iter()
            .map(|i| crate::result_model_ids::ResultLocator {
                message_id: format!("mr-{i}"),
                call_id: format!("mc-{i}"),
                handoff_id: None,
                replay: Replay::Full,
                literal_pipe: false,
                search: None,
                text_read: None,
                review_evidence: None,
                web_source_ordinals: vec![],
            })
            .collect();
        let candidates = Candidates::collect(
            &view,
            &UiReferenceState::default(),
            &req,
            &policy,
            &crate::model_context::ContextProtectionSet::default(),
            &crate::model_context::ContextProtectionSet::default(),
        )
        .unwrap();
        let old_ids: Vec<&str> = candidates.old.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(old_ids, vec!["mr-0"]);
    }

    #[test]
    fn candidates_evict_oldest_first_and_reserve_uses_widened_margin() {
        assert_eq!(reserve(&[], 100_000), 24_000);
        assert_eq!(reserve(&[1_000], 100_000), 15_000);
        assert_eq!(reserve(&[50_000], 100_000), 35_000);

        let policy = crate::model_context::PinnedContextPolicy::new(
            crate::replay::SourceContextKey::derive(
                crate::model_profile::WireProtocol::OpenAiChatCompletions,
                "t",
                "m",
                "1",
            ),
            1,
            crate::MIN_MODEL_CONTEXT_TOKENS,
        )
        .unwrap();
        let make_batch = |idx: &str| {
            let cid = format!("mc-{idx}");
            let a = ChatMessage::agent_tool_calls(
                format!("ma-{idx}"),
                "",
                vec![crate::chat::ToolCallRef {
                    id: cid.clone(),
                    name: "exec_command".into(),
                    arguments_json: "{}".into(),
                }],
            );
            let payload =
                serde_json::to_string(&OperationOutput::Exec(desk_agent_protocol::ExecOutput {
                    started: true,
                    exit_code: Some(0),
                    termination_signal: None,
                    failure: None,
                    diagnostics: vec![],
                    streams: desk_agent_protocol::ExecOutputStreams::Split {
                        stdout: "o".repeat(4096),
                        stderr: String::new(),
                        stdout_truncated: false,
                        stderr_truncated: false,
                        stdout_total_bytes: 4096,
                        stderr_total_bytes: 0,
                    },
                    duration_ms: 1,
                    redactions: vec![],
                    file_changes: None,
                }))
                .unwrap();
            let mut r = tool_msg(
                &format!("mr-{idx}"),
                &cid,
                "exec_command",
                payload,
                ToolStatus::Completed,
            );
            r.sent_model_output = Some(crate::chat::SentModelOutput::Identical);
            vec![a, r]
        };
        let mut msgs = Vec::new();
        for idx in ["0", "1", "2", "3", "4"] {
            msgs.extend(make_batch(idx));
        }
        let mut active = BTreeMap::new();
        for idx in ["0", "1", "2", "3", "4"] {
            active.insert(
                format!("mr-{idx}"),
                Delivery {
                    replay: Replay::Full,
                    lines: vec![],
                },
            );
        }
        let view = crate::model_context::ModelContextView {
            tools: ToolHistory {
                active,
                files: vec![],
                growth: vec![],
            },
            notice_kind: None,
            messages: msgs.clone(),
            policy_key: policy.key(),
            floor_group_head_message_id: None,
            floor_advanced: false,
        };
        let mut req = ModelRequest::text_only(msgs, crate::prompt::ResponseFormatSpec::None);
        req.result_locators = ["0", "1", "2", "3", "4"]
            .into_iter()
            .map(|i| crate::result_model_ids::ResultLocator {
                message_id: format!("mr-{i}"),
                call_id: format!("mc-{i}"),
                handoff_id: None,
                replay: Replay::Full,
                literal_pipe: false,
                search: None,
                text_read: None,
                review_evidence: None,
                web_source_ordinals: vec![],
            })
            .collect();
        let candidates = Candidates::collect(
            &view,
            &UiReferenceState::default(),
            &req,
            &policy,
            &crate::model_context::ContextProtectionSet::default(),
            &crate::model_context::ContextProtectionSet::default(),
        )
        .unwrap();
        let old_ids: Vec<&str> = candidates.old.iter().map(|c| c.id.as_str()).collect();
        // Oldest three batches first; newest two ("mr-3", "mr-4") stay protected.
        assert_eq!(old_ids, vec!["mr-0", "mr-1", "mr-2"]);

        let mut history = view.tools.clone();
        let (changed, more) = candidates.shorten(&mut history, 1);
        assert_eq!(changed, 1);
        assert!(more);
        assert_eq!(history.active["mr-0"].replay, Replay::Receipt);
        assert_eq!(history.active["mr-1"].replay, Replay::Full);
        assert_eq!(history.active["mr-2"].replay, Replay::Full);
    }

    #[test]
    fn shorten_clears_file_overlap_dependent_and_skips_non_positive_net_gain() {
        let mut active = BTreeMap::new();
        active.insert(
            "base".into(),
            Delivery {
                replay: Replay::Full,
                lines: vec![],
            },
        );
        active.insert(
            "dep".into(),
            Delivery {
                replay: Replay::FileOverlap("base".into()),
                lines: vec![],
            },
        );
        active.insert(
            "other".into(),
            Delivery {
                replay: Replay::Full,
                lines: vec![],
            },
        );
        let mut history = ToolHistory {
            active,
            files: vec![],
            growth: vec![],
        };
        let mut deps = std::collections::HashMap::new();
        deps.insert(
            "base".to_owned(),
            vec![OverlapDependent {
                id: "dep".into(),
                expand_cost: 3_000,
            }],
        );
        let candidates = Candidates {
            old: vec![
                Cut {
                    id: "base".into(),
                    gain: 2_500,
                },
                Cut {
                    id: "other".into(),
                    gain: 1_500,
                },
            ],
            new: vec![],
            overlap_dependents: deps,
        };
        // Non-forced pass skips `base` (net gain == 0) and evicts `other`.
        let (changed, more) = candidates.shorten(&mut history, 1_000);
        assert_eq!(changed, 1);
        assert!(more);
        assert_eq!(history.active["base"].replay, Replay::Full);
        assert_eq!(
            history.active["dep"].replay,
            Replay::FileOverlap("base".into())
        );
        assert_eq!(history.active["other"].replay, Replay::Receipt);

        // Forced pass evicts `base` and restores `dep` back to `Replay::Full`.
        candidates.shorten(&mut history, usize::MAX);
        assert_eq!(history.active["base"].replay, Replay::Receipt);
        assert_eq!(history.active["dep"].replay, Replay::Full);

        // Shared helper clears any remaining retired base reference.
        history.active.insert(
            "dep".into(),
            Delivery {
                replay: Replay::FileOverlap("base".into()),
                lines: vec![],
            },
        );
        assert!(clear_retired_overlap_bases(&mut history.active));
        assert_eq!(history.active["dep"].replay, Replay::Full);
    }
}
