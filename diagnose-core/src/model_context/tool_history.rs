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
    Changes(String),
    FileOverlap(String),
}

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

pub(crate) fn eligible(message: &ChatMessage) -> bool {
    message.role == ChatRole::Tool
        && message.is_tool_evidence()
        && message.raw_result.is_none()
        && message.image_data_url.is_none()
        && message.background_task_id.is_none()
        && message.attachment_read.is_none()
        && matches!(
            name(message),
            Some(
                "read_text_file"
                    | "inspect_files"
                    | "search_text_files"
                    | "exec_command"
                    | "inspect_desktop_ui"
            )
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
        !self.files.is_empty()
            || self
                .active
                .values()
                .any(|d| matches!(d.replay, Replay::Receipt | Replay::Prefix(_)))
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
    pub(crate) fn capture(
        state: &ModelContextState,
        key: &ContextPolicyKey,
        request: &ModelRequest,
        sent: &HashSet<String>,
    ) -> Option<Box<Self>> {
        let history = state.tools(key)?;
        let projected = std::cell::LazyCell::new(|| crate::ui_model_ids::project_request(request));
        let mut updates = Vec::new();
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
            let Some(locator) = request
                .result_locators
                .iter()
                .find(|l| l.message_id == msg.message_id)
            else {
                continue;
            };
            // A proposed file overlap may have reverted to full after redaction.
            let locator = if matches!(locator.replay, Replay::FileOverlap(_)) {
                projected
                    .result_locators
                    .iter()
                    .find(|l| l.message_id == msg.message_id)?
            } else {
                locator
            };
            let old = history.active.get(&msg.message_id);
            if old.is_some_and(|d| d.replay == locator.replay) {
                continue;
            }
            if old.is_none() && history.active.len() + updates.len() >= 512 {
                continue;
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
            for m in &projected.messages {
                let Some((_, d)) = updates.iter_mut().find(|(id, _)| *id == m.message_id) else {
                    continue;
                };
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

/// Only typed, completed observation results may be replaced. Never infer
/// success, stream boundaries or limits from rendered tool text.
fn facts(m: &ChatMessage, refs: &UiReferenceState) -> Option<Value> {
    if !eligible(m) || m.tool_status != Some(ToolStatus::Completed) {
        return None;
    }
    let output = if name(m) == Some("inspect_desktop_ui") {
        crate::ui_model_output::deserialize(&m.text).ok()?
    } else {
        serde_json::from_str::<OperationOutput>(&m.text).ok()?
    };
    let mut value = match output {
        OperationOutput::ReadContext(ReadContextOutput::DesktopUiInspect(r))
            if !r.truncated && r.wait.is_none() =>
        {
            json!({"nodes":r.nodes.len(),"truncated":false,"superseded":true,"historical_only":true})
        }
        OperationOutput::ReadContext(ReadContextOutput::FileContentRead(r)) => {
            let alias = refs.file_alias_for_message(&m.message_id, None)?;
            json!({"file":alias,"lines":[r.start_line,r.end_line],"matches":r.matches.len(),"segments":r.segments.iter().map(|s|(s.returned,&s.reason,s.next_start_byte)).collect::<Vec<_>>(),"truncated":r.truncated,"next_start_byte":r.next_start_byte})
        }
        OperationOutput::ReadContext(ReadContextOutput::FileMetadataInspect(r)) => {
            json!({"entries":r.entries.len(),"children":r.directory_entries.len(),"truncated":r.truncated,"has_more":r.next_cursor.is_some()})
        }
        OperationOutput::ReadContext(ReadContextOutput::FileContentSearch(r)) => {
            json!({"scanned":r.files_scanned,"matched":r.files_matched,"skipped_sensitive":r.skipped_credential_files,"skipped_binary_or_large":r.skipped_binary_or_large_files,"truncated":r.truncated,"limit":r.truncation_reason.as_deref().filter(|s|matches!(*s,"max_bytes"|"max_files"|"max_matches"|"max_depth"))})
        }
        OperationOutput::Exec(r)
            if r.started
                && r.exit_code == Some(0)
                && r.termination_signal.is_none()
                && r.failure.is_none()
                && r.file_changes.is_none()
                && r.diagnostics.is_empty() =>
        {
            let ExecOutputStreams::Split {
                stdout_total_bytes,
                stderr_total_bytes,
                stdout_truncated,
                stderr_truncated,
                ..
            } = r.streams
            else {
                return None;
            };
            json!({"started":true,"exit_code":0,"stdout_bytes":stdout_total_bytes,"stderr_bytes":stderr_total_bytes,"stdout_truncated":stdout_truncated,"stderr_truncated":stderr_truncated})
        }
        _ => return None,
    };
    value["kind"] = name(m)?.into();
    value["result_message_id"] = refs
        .message_alias(&m.message_id)
        .unwrap_or("msg4294967295")
        .into();
    value["body"] = "omitted".into();
    (value.to_string().len() <= 512).then_some(value)
}

pub(crate) fn projections(request: &ModelRequest) -> BTreeMap<String, (Replay, Value)> {
    let Some(refs) = &request.ui_references else {
        return BTreeMap::new();
    };
    request
        .result_locators
        .iter()
        .filter(|l| matches!(l.replay, Replay::Receipt | Replay::Prefix(_)))
        .filter_map(|l| {
            refs.message_alias(&l.message_id)?;
            let m = request
                .messages
                .iter()
                .find(|m| m.message_id == l.message_id)?;
            Some((l.message_id.clone(), (l.replay.clone(), facts(m, refs)?)))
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
        "exec_command" => args["pty"] != true,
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

pub(crate) fn reserve(growth: &[usize], history: usize) -> usize {
    let mut sizes = growth.to_vec();
    sizes.sort_unstable();
    let median = if sizes.is_empty() {
        history * 8 / 100
    } else {
        sizes[sizes.len() / 2].saturating_add(sizes[(sizes.len() - 1) / 2]) / 2
    };
    median
        .saturating_mul(2)
        .clamp(history / 10, history * 3 / 10)
}

struct Cut {
    at: usize,
    ids: Vec<String>,
    expand: Option<String>,
    gain: usize,
}

pub(crate) struct Candidates {
    old: Vec<Cut>,
    new: Vec<(String, usize)>,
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
        let mut ui = BTreeMap::new();
        let projected = crate::ui_model_ids::project_request(request);
        let messages = &view.messages;
        let groups = super::group_messages_for_policy(messages, policy).ok()?;
        for g in groups.iter().rev() {
            let batch = &messages[g.start..g.end];
            if !batch.iter().any(|m| !m.tool_calls.is_empty()) {
                continue;
            }
            let delivered = batch.iter().filter(|m| m.role == ChatRole::Tool).all(|m| {
                view.tools.active.contains_key(&m.message_id)
                    || m.sent_model_output.as_ref().is_some_and(|o| o.is_frozen())
            });
            if delivered {
                recent += 1;
            }
            if (delivered && (recent <= 2 || protection.protects_group(batch)))
                || native.protects_group(batch)
                || batch
                    .iter()
                    .filter(|m| m.role == ChatRole::Tool)
                    .any(|m| !eligible(m) || m.tool_status != Some(ToolStatus::Completed))
            {
                continue;
            }
            for m in batch.iter().rev().filter(|m| m.role == ChatRole::Tool) {
                let id = &m.message_id;
                if !request.result_locators.iter().any(|l| l.message_id == *id)
                    || view
                        .tools
                        .active
                        .get(id)
                        .is_some_and(|d| d.replay == Replay::Receipt)
                {
                    continue;
                }
                let Some(f) = facts(m, refs) else { continue };
                let Some(body) = projected.messages.iter().find(|p| p.message_id == *id) else {
                    continue;
                };
                let len = body.text.len();
                if name(m) == Some("inspect_desktop_ui") {
                    if delivered && m.sent_model_output.as_ref().is_some_and(|o| o.is_frozen()) {
                        ui.insert(id.clone(), (g.start, len, f.to_string().len() + 32));
                    }
                    continue;
                }
                if len < 1024 {
                    continue;
                }
                let gain = len.saturating_sub(f.to_string().len() + 64);
                if delivered && view.tools.active.contains_key(id) && gain > 0 {
                    old.push(Cut {
                        at: g.start,
                        ids: vec![id.clone()],
                        expand: None,
                        gain,
                    });
                }
                if !delivered
                    && !view.tools.active.contains_key(id)
                    && gain > 2048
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
        // One atomic cut per observation chain. Rebuilding the retained head
        // costs its complete projected size, even for a no-change delta.
        if !ui.is_empty() {
            let mut full = request.clone();
            for loc in &mut full.result_locators {
                if matches!(loc.replay, Replay::Changes(_)) {
                    loc.replay = Replay::Observation;
                }
            }
            let standalone = crate::ui_model_ids::project_request(&full);
            let successor = view
                .tools
                .active
                .iter()
                .filter_map(|(id, d)| match &d.replay {
                    Replay::Changes(base) => Some((base, id)),
                    _ => None,
                })
                .collect::<BTreeMap<_, _>>();
            for (head, d) in &view.tools.active {
                if d.replay != Replay::Observation {
                    continue;
                }
                let Some(&(at, _, _)) = ui.get(head) else {
                    continue;
                };
                let mut id = head;
                let mut removed = vec![];
                let mut bytes = 0usize;
                let mut receipts = 0usize;
                let mut best = None::<Cut>;
                while let Some(&(pos, size, receipt)) = ui.get(id)
                    && let Some(&next) = successor.get(id)
                    && let Some(&(next_pos, next_size, _)) = ui.get(next)
                    && next_pos > pos
                    && let Some(expanded) =
                        standalone.messages.iter().find(|m| m.message_id == *next)
                {
                    removed.push(id.clone());
                    bytes += size;
                    receipts += receipt;
                    let gain = (bytes + next_size).saturating_sub(receipts + expanded.text.len());
                    if bytes >= 1024 && gain > 0 && best.as_ref().is_none_or(|cut| cut.gain < gain)
                    {
                        best = Some(Cut {
                            at,
                            ids: removed.clone(),
                            expand: Some(next.clone()),
                            gain,
                        });
                    }
                    id = next;
                }
                old.extend(best);
            }
            old.sort_by_key(|c| std::cmp::Reverse(c.at));
        }
        Some(Self { old, new })
    }

    pub(crate) fn shorten(&self, history: &mut ToolHistory, mut needed: usize) -> (usize, bool) {
        let mut changed = 0;
        for cut in &self.old {
            if needed == 0 {
                break;
            }
            if history.active[&cut.ids[0]].replay == Replay::Receipt {
                continue;
            }
            for id in &cut.ids {
                history.active.get_mut(id).expect("accepted result").replay = Replay::Receipt;
            }
            if let Some(next) = &cut.expand {
                history
                    .active
                    .get_mut(next)
                    .expect("retained successor")
                    .replay = Replay::Observation;
            }
            changed += 1;
            needed = needed.saturating_sub(cut.gain);
        }
        (
            changed,
            self.old
                .iter()
                .any(|cut| history.active[&cut.ids[0]].replay != Replay::Receipt),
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
            || history.active.len() + self.new.len() > 512
            || self.new.len() > calls
            || self.new.len() * 8192 > available
        {
            return false;
        }
        let gains = self.new.iter().map(|(_, g)| *g).sum::<usize>();
        if gains < need + self.new.len() * 512 {
            return false;
        }
        let share = ((gains - need) / self.new.len()).clamp(512, 4096);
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
}
