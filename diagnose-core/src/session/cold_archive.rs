//! Safe cold-archive partitioning and terminalization for `PersistedAgentSession`.
//!
//! Only immutable historical prefixes strictly earlier than every active
//! checkpoint's `covered_through_message_id` `MessageGroup` and all 12 anchor
//! families may move to `agent_session_history_chunk`.

use std::collections::{BTreeSet, HashSet};

use serde::{Deserialize, Serialize};

use super::{
    ExecutionState, PersistedAgentSession, RECOVER_INTERRUPTED, RECOVER_NOT_EXECUTED,
    RECOVER_OUTCOME_UNKNOWN, recovery_message_id, unclosed_tool_call_ids, wire,
};
use crate::chat::{ChatMessage, ChatRole};
use crate::dynamic_run::PermissionRequestState;
use crate::model_context::{ContextCheckpoint, MAX_CONTEXT_POLICY_ENTRIES};
use crate::replay::{ReplayCodec, ReplayDisposition, ReplayUnavailableReason};

/// Target number of messages per append-only cold history chunk (aligned to `MessageGroup`).
pub const COLD_CHUNK_TARGET_MESSAGES: usize = 32;

/// Maximum UTF-8 bytes kept in `first_question_summary`.
const MAX_FIRST_QUESTION_SUMMARY_BYTES: usize = 256;

/// Directory entry stored in the hot session row for one append-only cold chunk.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchivedChunkRef {
    pub chunk_seq: u32,
    pub start_index: u32,
    pub message_count: u32,
    pub first_message_id: String,
    pub last_message_id: String,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) skill_refs: BTreeSet<(Option<String>, String)>,
}

/// Cumulative metadata-only evidence counts for archived history prefixes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchivedEvidenceSummary {
    #[serde(default)]
    pub nodes: u32,
    #[serde(default)]
    pub artifacts: u32,
}

/// One newly cut immutable chunk ready to be inserted in the same DB transaction
/// that persists the trimmed hot `PersistedAgentSession`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColdArchiveChunk {
    pub meta: ArchivedChunkRef,
    pub chunk_json: String,
    pub created_at_ms: i64,
}

/// Decoded cold history chunk loaded on demand by a host adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedHistoryChunk {
    pub chunk_seq: u32,
    pub start_index: u32,
    pub messages: Vec<ChatMessage>,
}

/// Compute contiguous `MessageGroup` start indices so cold cuts never split an
/// assistant tool-call message from its closing tool/untrusted results.
fn group_bounds(conversation: &[ChatMessage]) -> Vec<(usize, usize)> {
    let mut bounds: Vec<(usize, usize)> = Vec::new();
    let mut idx = 0usize;
    while idx < conversation.len() {
        let start = idx;
        let msg = &conversation[idx];
        if msg.role == ChatRole::Assistant && !msg.tool_calls.is_empty() {
            let mut open: HashSet<&str> =
                msg.tool_calls.iter().map(|call| call.id.as_str()).collect();
            idx += 1;
            while idx < conversation.len() && !open.is_empty() {
                let next = &conversation[idx];
                if matches!(next.role, ChatRole::Tool | ChatRole::UntrustedOutput)
                    && let Some(call_id) = next.tool_call_id.as_deref()
                    && open.contains(call_id)
                {
                    open.remove(call_id);
                    idx += 1;
                    continue;
                }
                break;
            }
        } else {
            idx += 1;
        }
        bounds.push((start, idx));
    }
    bounds
}

fn align_down_to_group_start(bounds: &[(usize, usize)], raw_limit: usize) -> usize {
    if raw_limit == 0 || bounds.is_empty() {
        return 0;
    }
    let mut aligned = 0usize;
    for &(start, end) in bounds {
        if end <= raw_limit {
            aligned = end;
        } else {
            if start < raw_limit {
                return start;
            }
            break;
        }
    }
    aligned
}

fn group_start_of(bounds: &[(usize, usize)], index: usize) -> usize {
    bounds
        .iter()
        .find(|&&(start, end)| index >= start && index < end)
        .map_or(index, |&(start, _)| start)
}

fn truncate_utf8_prefix(text: &str, max_bytes: usize) -> String {
    let trimmed = text.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].to_owned()
}

fn is_recovery_placeholder_needing_label(message: &ChatMessage) -> bool {
    let Some(call_id) = message.tool_call_id.as_deref() else {
        return false;
    };
    if message.role != ChatRole::Tool
        || message.data_envelope.is_some()
        || message.message_id != recovery_message_id(call_id)
    {
        return false;
    }
    if matches!(
        message.text.as_str(),
        RECOVER_NOT_EXECUTED | RECOVER_OUTCOME_UNKNOWN | RECOVER_INTERRUPTED
    ) {
        return true;
    }
    message.background_task_id.as_deref().is_some_and(|bg_id| {
        message.text
            == crate::chat::background_task_running_result(
                bg_id,
                desk_agent_protocol::exec::ExecRunMode::Foreground,
            )
            || message.text
                == crate::chat::background_task_running_result(
                    bg_id,
                    desk_agent_protocol::exec::ExecRunMode::Background,
                )
    })
}

impl PersistedAgentSession {
    /// Total logical message count including both archived chunks and hot tail.
    pub fn total_message_count(&self) -> usize {
        (self.archived_message_count as usize).saturating_add(self.conversation.len())
    }

    /// Capture the immutable summary of the first valid user question before
    /// early messages leave the hot row.
    pub fn refresh_first_question_summary(&mut self) {
        if self.first_question_summary.is_some() {
            return;
        }
        let found = self.conversation.iter().find(|message| {
            message.role == ChatRole::User
                && !crate::permission_resume::is_resume_control_message(message)
                && !message.text.trim().is_empty()
        });
        if let Some(message) = found {
            self.first_question_summary = Some(truncate_utf8_prefix(
                &message.text,
                MAX_FIRST_QUESTION_SUMMARY_BYTES,
            ));
        }
    }

    /// Drop stale policy entries lacking a checkpoint (or over the cap) when a
    /// newer checkpointed policy exists, preventing an obsolete policy from
    /// pinning the cold-archive watermark forever.
    pub fn prune_stale_context_policies(&mut self) -> usize {
        let entries = &self.model_context_state.entries;
        if entries.len() <= 1 {
            return 0;
        }
        let has_checkpointed = entries.iter().any(|entry| entry.checkpoint.is_some());
        if !has_checkpointed {
            return 0;
        }
        let newest_version = entries
            .iter()
            .filter(|entry| entry.checkpoint.is_some())
            .map(|entry| entry.last_used_session_version)
            .max()
            .unwrap_or(0);
        let active_key = self
            .latest_model_context
            .as_ref()
            .and_then(|ctx| ctx.source_context_key.as_ref())
            .map(|key| key.as_str());
        let before = entries.len();
        self.model_context_state.entries.retain(|entry| {
            if let Some(ContextCheckpoint::V1(cp)) = &entry.checkpoint {
                let _ = cp;
                return true;
            }
            // Keep an uncheckpointed entry only if it matches the latest active model
            // context or was touched at least as recently as the newest checkpoint.
            active_key.is_some_and(|active| {
                entry
                    .checkpoint
                    .as_ref()
                    .is_some_and(|c| c.v1().creation_policy.source_context_key.as_str() == active)
            }) || entry.last_used_session_version >= newest_version
        });
        if self.model_context_state.entries.len() >= MAX_CONTEXT_POLICY_ENTRIES {
            let mut keep_keys: HashSet<_> = HashSet::new();
            if let Some(active) = active_key {
                for entry in &self.model_context_state.entries {
                    if entry.checkpoint.as_ref().is_some_and(|c| {
                        c.v1().creation_policy.source_context_key.as_str() == active
                    }) {
                        keep_keys.insert(entry.policy_key.clone());
                    }
                }
            }
            if let Some(newest) = self
                .model_context_state
                .entries
                .iter()
                .filter(|entry| entry.checkpoint.is_some())
                .max_by_key(|entry| entry.last_used_session_version)
            {
                keep_keys.insert(newest.policy_key.clone());
            }
            if !keep_keys.is_empty() {
                self.model_context_state
                    .entries
                    .retain(|entry| keep_keys.contains(&entry.policy_key));
            }
        }
        before.saturating_sub(self.model_context_state.entries.len())
    }

    /// Compute the exclusive hot-row prefix length `0..watermark` that is 100%
    /// safe to move to the append-only cold table.
    pub fn safe_cold_archive_watermark(&self) -> usize {
        if self.conversation.is_empty() {
            return 0;
        }
        let entries = &self.model_context_state.entries;
        if entries.is_empty() {
            return 0;
        }
        let bounds = group_bounds(&self.conversation);
        let mut limit = self.conversation.len();
        let mut protected_message_ids: HashSet<&str> = HashSet::new();
        let mut protected_call_ids: HashSet<&str> = HashSet::new();

        // Checkpoint boundary invariant: every retained policy must have a
        // checkpoint, and `covered_through_message_id` (plus its entire
        // `MessageGroup`) MUST stay hot.
        for entry in entries {
            let Some(ContextCheckpoint::V1(cp)) = &entry.checkpoint else {
                // Uncheckpointed restriction-only floor freezes archiving.
                return 0;
            };
            let Some(through_idx) = self
                .conversation
                .iter()
                .position(|m| m.message_id == cp.covered_through_message_id)
            else {
                return 0;
            };
            limit = limit.min(group_start_of(&bounds, through_idx));
            for id in &cp.unconsumed_tool_result_ids {
                protected_message_ids.insert(id.as_str());
            }
        }

        // Helper closure: clamp limit before a message index (and its group).
        let clamp_idx = |cur: &mut usize, idx: usize| {
            *cur = (*cur).min(group_start_of(&bounds, idx));
        };

        // Anchor 1: pending_delivery_format.is_some() or deferred safety review.
        for (idx, msg) in self.conversation.iter().enumerate() {
            if msg.pending_delivery_format.is_some()
                || msg.safety_review_status == Some(crate::chat::MessageSafetyReviewStatus::Pending)
            {
                clamp_idx(&mut limit, idx);
            }
        }

        // Anchor 2: unfrozen sent_model_output waiting to be finalized.
        for (idx, msg) in self.conversation.iter().enumerate() {
            if let Some(sent) = msg.sent_model_output.as_ref()
                && !sent.is_frozen()
            {
                clamp_idx(&mut limit, idx);
            }
        }

        // Anchor 3: active task_control background task anchors.
        let execution_active = !matches!(self.execution_state, ExecutionState::None);
        for (idx, msg) in self.conversation.iter().enumerate() {
            if msg.background_task_id.is_some() && execution_active {
                clamp_idx(&mut limit, idx);
                if let Some(call_id) = msg.tool_call_id.as_deref() {
                    protected_call_ids.insert(call_id);
                }
            }
        }

        // Anchor 4: Waiting subagent wait receipts.
        if let Some(wait) = &self.subagent_wait {
            for (idx, msg) in self.conversation.iter().enumerate() {
                if msg.tool_call_id.as_deref() == Some(wait.tool_call_id.as_str())
                    || msg.background_task_id.is_some()
                {
                    clamp_idx(&mut limit, idx);
                    protected_call_ids.insert(wait.tool_call_id.as_str());
                }
            }
        }

        // Anchor 5: current_turn_id, awaiting/released permission, pending
        // permission requests, owner_question, and unclosed tool calls.
        let open_calls = unclosed_tool_call_ids(&self.conversation);
        for call_id in &open_calls {
            protected_call_ids.insert(call_id.as_str());
        }
        if let Some(turn_id) = self.current_turn_id.as_deref()
            && self.turn_state.is_active()
            && let Some(idx) = self
                .conversation
                .iter()
                .position(|m| m.turn_id.as_deref() == Some(turn_id))
        {
            clamp_idx(&mut limit, idx);
        }
        if let Some(paused) = &self.awaiting_permission {
            if !paused.issuing_message_id.is_empty() {
                protected_message_ids.insert(paused.issuing_message_id.as_str());
            }
            if !paused.tool_call_id.is_empty() {
                protected_call_ids.insert(paused.tool_call_id.as_str());
            }
        }
        if let Some(released) = &self.released_permission_call {
            if !released.issuing_message_id.is_empty() {
                protected_message_ids.insert(released.issuing_message_id.as_str());
            }
            if !released.tool_call_id.is_empty() {
                protected_call_ids.insert(released.tool_call_id.as_str());
            }
        }
        for req in &self.permission_requests {
            if matches!(
                req.state,
                PermissionRequestState::Pending | PermissionRequestState::NeedsRevalidation
            ) {
                protected_call_ids.insert(req.request_id.as_str());
            }
        }
        if let Some(q) = &self.owner_question
            && !q.issuing_message_id.is_empty()
        {
            protected_message_ids.insert(q.issuing_message_id.as_str());
        }

        // Anchor 6: ONLY active/unconsumed/non-restorable-in-active-turn raw_result.
        // Never use `raw_result.is_some()` because `resolve_with` never clears it.
        for (idx, msg) in self.conversation.iter().enumerate() {
            if let Some(raw) = msg.raw_result.as_deref() {
                let referenced_active = protected_message_ids.contains(msg.message_id.as_str())
                    || msg
                        .tool_call_id
                        .as_deref()
                        .is_some_and(|cid| protected_call_ids.contains(cid));
                let active_turn_unrestorable = !raw.restorable
                    && self.turn_state.is_active()
                    && self.current_turn_id.as_deref().is_some()
                    && msg.turn_id.as_deref() == self.current_turn_id.as_deref();
                if referenced_active || active_turn_unrestorable {
                    clamp_idx(&mut limit, idx);
                }
            }
        }

        // Anchor 7: ExecutionState::{Executing, OutcomeUnknown} anchors and
        // unlabeled recovery placeholders waiting for `repair_recovery_result_labels`.
        match &self.execution_state {
            ExecutionState::None | ExecutionState::Interrupted { .. } => {}
            ExecutionState::Executing { action, .. } => {
                for (idx, msg) in self.conversation.iter().enumerate() {
                    if msg.background_task_id.as_deref() == Some(action.action_request_id.as_str())
                    {
                        clamp_idx(&mut limit, idx);
                        if let Some(cid) = msg.tool_call_id.as_deref() {
                            protected_call_ids.insert(cid);
                        }
                    }
                }
            }
            ExecutionState::OutcomeUnknown {
                action,
                placeholder_message_id,
                ..
            } => {
                protected_message_ids.insert(placeholder_message_id.as_str());
                for (idx, msg) in self.conversation.iter().enumerate() {
                    if msg.message_id == *placeholder_message_id
                        || msg.background_task_id.as_deref()
                            == Some(action.action_request_id.as_str())
                    {
                        clamp_idx(&mut limit, idx);
                        if let Some(cid) = msg.tool_call_id.as_deref() {
                            protected_call_ids.insert(cid);
                        }
                    }
                }
            }
            ExecutionState::Concurrent { tasks, .. } => {
                for task in tasks {
                    let placeholder = task
                        .unknown
                        .as_ref()
                        .map(|u| u.placeholder_message_id.as_str());
                    if let Some(id) = placeholder {
                        protected_message_ids.insert(id);
                    }
                    for (idx, msg) in self.conversation.iter().enumerate() {
                        if placeholder.is_some_and(|id| msg.message_id == id)
                            || msg.background_task_id.as_deref()
                                == Some(task.action.action_request_id.as_str())
                        {
                            clamp_idx(&mut limit, idx);
                            if let Some(cid) = msg.tool_call_id.as_deref() {
                                protected_call_ids.insert(cid);
                            }
                        }
                    }
                }
            }
        }
        for (idx, msg) in self.conversation.iter().enumerate() {
            if is_recovery_placeholder_needing_label(msg) {
                clamp_idx(&mut limit, idx);
                if let Some(cid) = msg.tool_call_id.as_deref() {
                    protected_call_ids.insert(cid);
                }
            }
        }

        // Anchor 8: computer_delivery in-flight/unterminated tool calls are
        // covered by `open_calls`, `execution_state`, and `background_task_id`.
        // Also keep any `command_exemptions` issuing/call messages hot.
        for exemption in &self.command_exemptions {
            protected_message_ids.insert(exemption.issuing_message_id.as_str());
            protected_call_ids.insert(exemption.tool_call_id.as_str());
        }

        // Anchor 9: pending_visual_verification fence source agent message.
        if let Some(pending) = &self.pending_visual_verification {
            protected_message_ids.insert(pending.source_agent_message_id.as_str());
            protected_call_ids.insert(pending.source_tool_call_id.as_str());
        }

        // Anchor 10: tool_views (response_id, baseline, and suffix) + protected
        // signed thinking chain.
        for view in &self.tool_views {
            protected_message_ids.insert(view.baseline());
            if let Some(view_idx) = self
                .conversation
                .iter()
                .position(|m| m.message_id == view.response_id())
            {
                clamp_idx(&mut limit, view_idx);
            }
        }
        let protected_replay = crate::thinking_context::protected_replay_ids(self);
        for id in &protected_replay {
            protected_message_ids.insert(id.as_str());
        }
        // Guard against splitting inside an active Anthropic signed thinking chain.
        let mut chain_protected: BTreeSet<String> = protected_message_ids
            .iter()
            .map(|id| (*id).to_owned())
            .collect();
        for call_id in &protected_call_ids {
            if let Some(issuer) = self.issuing_message_id(call_id) {
                chain_protected.insert(issuer.to_owned());
            }
        }
        let protection = crate::model_context::ContextProtectionSet {
            protected_message_ids: chain_protected,
            protected_tool_call_ids: protected_call_ids
                .iter()
                .map(|id| (*id).to_owned())
                .collect(),
        };
        if crate::thinking_context::thinking_chain_blocks_release(self, &protection, None) {
            return 0;
        }

        // Anchor 11: approval review core anchors (latest authorization
        // requirement, its nearest prior owner/agent dialogue, and recent window).
        let recent_window = crate::approval_review::MAX_REVIEW_RECENT_MESSAGES;
        if self.conversation.len() > recent_window {
            clamp_idx(&mut limit, self.conversation.len() - recent_window);
        }
        if let Some(req) = self.authorization_requirement()
            && let Some(req_idx) = self
                .conversation
                .iter()
                .rposition(|m| m.message_id == req.message_id)
        {
            clamp_idx(&mut limit, req_idx);
            if self.agent_role.is_main() {
                let prior = &self.conversation[..req_idx];
                let prior_owner = prior.iter().rposition(|m| {
                    m.role == ChatRole::User
                        && !crate::permission_resume::is_resume_control_message(m)
                });
                let agent_start = prior_owner.unwrap_or(0);
                let prior_agent = prior[agent_start..]
                    .iter()
                    .rposition(|m| m.role == ChatRole::Assistant && !m.text.trim().is_empty())
                    .map(|off| agent_start + off);
                if let Some(idx) = prior_owner {
                    clamp_idx(&mut limit, idx);
                }
                if let Some(idx) = prior_agent {
                    clamp_idx(&mut limit, idx);
                }
            }
        }

        // Anchor 12: ContextUsageBasis observed tail message anchor.
        if let Some(basis) = &self.context_usage_basis
            && let Some(tail_id) = basis.observed_tail_id()
            && let Some(tail_idx) = self
                .conversation
                .iter()
                .rposition(|m| m.message_id == tail_id)
        {
            clamp_idx(&mut limit, tail_idx);
        }

        // Resolve all protected message ids & issuing messages for protected calls.
        for (idx, msg) in self.conversation.iter().enumerate() {
            if protected_message_ids.contains(msg.message_id.as_str())
                || msg
                    .tool_call_id
                    .as_deref()
                    .is_some_and(|cid| protected_call_ids.contains(cid))
                || msg
                    .tool_calls
                    .iter()
                    .any(|call| protected_call_ids.contains(call.id.as_str()))
            {
                clamp_idx(&mut limit, idx);
            }
        }

        align_down_to_group_start(&bounds, limit)
    }

    /// Dedicated cold-archive terminalization for `conversation[0..archive_len]`.
    ///
    /// - Strips inline `image_data_urls`.
    /// - Tombstones `Present` replay payloads EXCEPT `ReplayCodec::OpenAiReasoningContent`.
    /// - Clears ALL archived message IDs (including `OpenAiReasoningContent`) from
    ///   `thinking_prefix.{bindings, invalidated}` so hot rows keep zero orphan keys.
    /// - Never modifies security fields participating in `output_label_sha256`.
    pub fn finalize_cold_prefix_for_archive(&mut self, archive_len: usize) {
        let end = archive_len.min(self.conversation.len());
        for msg in &mut self.conversation[..end] {
            if msg.has_images() {
                crate::image_input::remove_image(msg);
            }
            let should_tombstone = matches!(
                &msg.replay_disposition,
                Some(ReplayDisposition::Present { envelope })
                    if envelope.codec != ReplayCodec::OpenAiReasoningContent
            );
            if should_tombstone {
                let source_context_key = msg
                    .replay_disposition
                    .as_ref()
                    .and_then(ReplayDisposition::source_context_key)
                    .cloned();
                msg.replay_disposition = Some(ReplayDisposition::Unavailable {
                    source_context_key,
                    reason: ReplayUnavailableReason::EvictedByStorageLimit,
                });
            }
            self.thinking_prefix.bindings.remove(&msg.message_id);
            self.thinking_prefix.invalidated.remove(&msg.message_id);
        }
    }

    /// Cut one immutable ~32-message cold chunk when the safe watermark allows it.
    ///
    /// The caller must insert the returned [`ColdArchiveChunk`] in the SAME DB
    /// transaction that persists this trimmed session.
    pub fn take_cold_archive_chunk(
        &mut self,
        now_unix_ms: i64,
    ) -> Result<Option<ColdArchiveChunk>, serde_json::Error> {
        self.refresh_first_question_summary();
        self.prune_stale_context_policies();
        let watermark = self.safe_cold_archive_watermark();
        if watermark < COLD_CHUNK_TARGET_MESSAGES {
            return Ok(None);
        }
        let bounds = group_bounds(&self.conversation);
        // Pick the smallest group boundary >= target (falling back to watermark if
        // a single oversized group spans the whole target window).
        let mut archive_len = 0usize;
        for &(_, end) in &bounds {
            if end > watermark {
                break;
            }
            archive_len = end;
            if archive_len >= COLD_CHUNK_TARGET_MESSAGES {
                break;
            }
        }
        if archive_len == 0 {
            return Ok(None);
        }
        self.finalize_cold_prefix_for_archive(archive_len);
        let chunk_json = wire::encode_history_chunk(&self.conversation[..archive_len])?;
        let chunk_seq = u32::try_from(self.archived_chunks.len()).unwrap_or(u32::MAX);
        let start_index = self.archived_message_count;
        let first_message_id = self.conversation[0].message_id.clone();
        let last_message_id = self.conversation[archive_len - 1].message_id.clone();

        // Collect retired IDs before draining.
        let archived_message_ids: BTreeSet<String> = self.conversation[..archive_len]
            .iter()
            .map(|m| m.message_id.clone())
            .collect();
        let retired_call_ids: BTreeSet<String> = self.conversation[..archive_len]
            .iter()
            .flat_map(|m| m.tool_calls.iter().map(|call| call.id.clone()))
            .collect();
        let retired_evidence_nodes = self.conversation[..archive_len]
            .iter()
            .filter(|m| m.data_envelope.is_some())
            .count() as u32;
        self.archived_evidence_summary.nodes = self
            .archived_evidence_summary
            .nodes
            .saturating_add(retired_evidence_nodes);

        let skill_refs = crate::skills::history::archived_refs(&self.conversation[..archive_len]);
        self.conversation.drain(..archive_len);
        self.archived_message_count = self
            .archived_message_count
            .saturating_add(u32::try_from(archive_len).unwrap_or(u32::MAX));
        let meta = ArchivedChunkRef {
            chunk_seq,
            start_index,
            message_count: u32::try_from(archive_len).unwrap_or(u32::MAX),
            first_message_id,
            last_message_id,
            skill_refs,
        };
        self.archived_chunks.push(meta.clone());

        // Retire `ui_references`, `desktop.positions`/`facts`, and `file_handles`
        // strictly for messages that actually left the hot row.
        let protected = self.protected_references();
        let hot_ids: BTreeSet<String> = self
            .conversation
            .iter()
            .map(|m| m.message_id.clone())
            .collect();
        let hot_calls: BTreeSet<String> = self
            .conversation
            .iter()
            .flat_map(|m| m.tool_calls.iter().map(|call| call.id.clone()))
            .collect();
        self.ui_references.retire_archived_messages(
            &archived_message_ids,
            &retired_call_ids,
            &hot_ids,
            &hot_calls,
            &protected,
        );

        Ok(Some(ColdArchiveChunk {
            meta,
            chunk_json,
            created_at_ms: now_unix_ms,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::ToolCallRef;
    use crate::model_context::{
        CompressorProvenanceV1, ContextCheckpointV1, ContextPolicyKey, ContextSummaryV1,
        ModelContextEntry, PinnedContextPolicy, tool_history::ToolHistory,
    };
    use crate::model_profile::WireProtocol;
    use crate::replay::{ProviderReplayEnvelope, SourceContextKey};
    use crate::session::{AgentSessionSurface, CONVERSATION_SCHEMA_VERSION};
    use desk_agent_protocol::AgentScope;
    use desk_agent_protocol::data_lineage::{
        ContentRef, DATA_ENVELOPE_SCHEMA_VERSION, DataEnvelope, DataProvenance,
        DestinationIdentity, RetentionBoundary, Sensitivity,
    };

    fn test_policy(model: &str) -> (PinnedContextPolicy, ContextPolicyKey) {
        let source =
            SourceContextKey::derive(WireProtocol::AnthropicMessages, "gateway", model, model);
        let mut policy = PinnedContextPolicy::new(source, 1, 64 * 1024).unwrap();
        policy.preserve_history = true;
        let key = policy.key();
        (policy, key)
    }

    fn test_envelope(id: &str, sources: Vec<String>) -> DataEnvelope {
        DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: id.into(),
            content: ContentRef::ImmutableBlob {
                blob_id: format!("blob-{id}"),
                sha256: "a".repeat(64),
                size_bytes: 64,
                media_type: "text/plain".into(),
            },
            provenance: DataProvenance {
                source_provider_id: "external-model".into(),
                source_tool_name: "model-response".into(),
                source_object_id: None,
                source_envelope_ids: sources,
            },
            sensitivity: Sensitivity::UserContent,
            allowed_destinations: vec![DestinationIdentity::Model {
                connection_id: "gateway".into(),
                connection_revision: 1,
                model_id: "model".into(),
                profile_revision: 1,
            }],
            retention: RetentionBoundary {
                expires_at_unix_ms: None,
                delete_with_run: false,
            },
        }
    }

    fn empty_scope() -> AgentScope {
        AgentScope {
            granted: Vec::new(),
            expires_at: None,
            policy_name: None,
        }
    }

    fn seeded_session(total_messages: usize, with_checkpoint: bool) -> PersistedAgentSession {
        let mut session = PersistedAgentSession::new(
            "conv-cold",
            "actor",
            "device",
            1,
            empty_scope(),
            "2026-12-23T00:00:00Z",
        );
        session.surface = AgentSessionSurface::AiAgent;
        for i in 0..total_messages {
            let role = if i % 2 == 0 {
                ChatRole::User
            } else {
                ChatRole::Assistant
            };
            let mut msg = ChatMessage::text(
                format!("m{i}"),
                role,
                format!("message-{i}-{}", "x".repeat(120)),
            );
            msg.data_envelope = Some(test_envelope(
                &format!("env-{i}"),
                if i > 0 {
                    vec![format!("env-{}", i - 1)]
                } else {
                    Vec::new()
                },
            ));
            if role == ChatRole::Assistant {
                let codec = if i % 4 == 1 {
                    ReplayCodec::AnthropicContentBlocks
                } else {
                    ReplayCodec::OpenAiReasoningContent
                };
                let (policy, _) = test_policy("claude");
                msg.replay_disposition = Some(ReplayDisposition::Present {
                    envelope: ProviderReplayEnvelope::new(
                        codec,
                        policy.source_context_key,
                        serde_json::json!({ "reasoning": "r".repeat(64) }),
                    ),
                });
                session
                    .thinking_prefix
                    .bindings
                    .insert(msg.message_id.clone(), format!("bind-{i}"));
                session
                    .thinking_prefix
                    .invalidated
                    .insert(msg.message_id.clone());
            }
            session.conversation.push(msg);
        }
        if with_checkpoint && total_messages >= 4 {
            let (policy, key) = test_policy("claude");
            let through_idx = total_messages - 2;
            session.model_context_state.entries.push(ModelContextEntry {
                tools: ToolHistory::default(),
                policy_key: key.clone(),
                floor_group_head_message_id: Some(format!("m{}", through_idx + 1)),
                floor_after_group_head_message_id: None,
                checkpoint: Some(ContextCheckpoint::V1(ContextCheckpointV1 {
                    generation: 1,
                    policy_key: key,
                    creation_policy: policy.clone(),
                    covered_from_message_id: "m0".into(),
                    covered_through_message_id: format!("m{through_idx}"),
                    summary_omitted_through_message_id: None,
                    covered_start_index: 0,
                    summary_omitted_through_index: None,
                    covered_message_count: u32::try_from(through_idx + 1).unwrap(),
                    summary: ContextSummaryV1::default(),
                    summary_model_context_cost: 128,
                    compressor: CompressorProvenanceV1::for_call(
                        &policy,
                        1,
                        "b".repeat(64),
                        "2026-12-23T00:00:00Z",
                        "turn-1",
                    ),
                    lineage: None,
                    unconsumed_tool_result_ids: Vec::new(),
                })),
                last_used_session_version: 1,
            });
        }
        session
    }

    #[test]
    fn consumed_externalized_raw_result_does_not_freeze_watermark() {
        let mut session = seeded_session(80, true);
        session.conversation[0].raw_result = Some(Box::new(
            crate::conversation_attachment::delivery::RawResult {
                restorable: true,
                original_sha256: "a".repeat(64),
                template: None,
                slots: Vec::new(),
                original_envelope: None,
                envelope: None,
            },
        ));
        let wm = session.safe_cold_archive_watermark();
        assert!(
            wm >= COLD_CHUNK_TARGET_MESSAGES,
            "expected wm >= 32, got {wm}"
        );
    }

    #[test]
    fn finalize_and_chunk_wire_preserve_openai_reasoning_and_clear_thinking_prefix() {
        let mut session = seeded_session(80, true);
        session.conversation[0].set_image(Some("data:image/png;base64,iVBORw0KGgo=".into()));
        let orig_sensitivity = session.conversation[2]
            .data_envelope
            .as_ref()
            .unwrap()
            .sensitivity;
        let orig_retention = session.conversation[2]
            .data_envelope
            .as_ref()
            .unwrap()
            .retention;

        let chunk = session
            .take_cold_archive_chunk(1_700_000_000_000)
            .unwrap()
            .expect("should cut one cold chunk");
        assert!(chunk.meta.message_count as usize >= COLD_CHUNK_TARGET_MESSAGES);
        assert_eq!(chunk.meta.chunk_seq, 0);
        assert_eq!(chunk.meta.start_index, 0);
        assert_eq!(chunk.meta.first_message_id, "m0");
        assert_eq!(session.archived_message_count, chunk.meta.message_count);

        let decoded = wire::decode_history_chunk(&chunk.chunk_json).unwrap();
        assert_eq!(decoded.len(), chunk.meta.message_count as usize);
        assert!(decoded[0].image_data_urls.is_empty());
        // Security envelope fields participating in output_label_sha256 stay untouched.
        assert_eq!(
            decoded[2].data_envelope.as_ref().unwrap().sensitivity,
            orig_sensitivity
        );
        assert_eq!(
            decoded[2].data_envelope.as_ref().unwrap().retention,
            orig_retention
        );
        // Lineage source_envelope_ids round-trip intact via local run-length table.
        assert_eq!(
            decoded[1]
                .data_envelope
                .as_ref()
                .unwrap()
                .provenance
                .source_envelope_ids,
            vec!["env-0".to_string()]
        );
        // AnthropicThinking tombstoned; OpenAiReasoningContent preserved; thinking_prefix cleared for ALL archived IDs.
        for msg in &decoded {
            assert!(
                !session
                    .thinking_prefix
                    .bindings
                    .contains_key(&msg.message_id)
            );
            assert!(
                !session
                    .thinking_prefix
                    .invalidated
                    .contains(&msg.message_id)
            );
            if let Some(ReplayDisposition::Present { envelope }) = &msg.replay_disposition {
                assert_eq!(envelope.codec, ReplayCodec::OpenAiReasoningContent);
            }
        }
        assert!(decoded.iter().any(|msg| matches!(
            &msg.replay_disposition,
            Some(ReplayDisposition::Present { envelope })
                if envelope.codec == ReplayCodec::OpenAiReasoningContent
        )));
        assert!(decoded.iter().any(|msg| matches!(
            &msg.replay_disposition,
            Some(ReplayDisposition::Unavailable {
                reason: ReplayUnavailableReason::EvictedByStorageLimit,
                ..
            })
        )));

        // After `m0` leaves hot row, `is_checkpoint_covered` still works for hot covered messages.
        let hot_covered = session.conversation[0].message_id.clone();
        assert!(session.is_checkpoint_covered(&hot_covered));
        let hot_uncovered = session.conversation.last().unwrap().message_id.clone();
        assert!(!session.is_checkpoint_covered(&hot_uncovered));

        // Reject tampered chunk with inline source_envelope_ids or wrong version.
        let mut val: serde_json::Value = serde_json::from_str(&chunk.chunk_json).unwrap();
        val["schema_version"] = serde_json::json!(CONVERSATION_SCHEMA_VERSION + 1);
        assert!(wire::decode_history_chunk(&val.to_string()).is_err());

        let mut val2: serde_json::Value = serde_json::from_str(&chunk.chunk_json).unwrap();
        val2["messages"][0]["data_envelope"]["provenance"]["source_envelope_ids"] =
            serde_json::json!(["inline-bad"]);
        assert!(wire::decode_history_chunk(&val2.to_string()).is_err());
    }

    #[test]
    fn context_usage_basis_stays_exact_after_cold_archive() {
        let mut session = seeded_session(80, true);
        let (policy, _) = test_policy("claude");
        let basis = crate::context_usage::ContextUsageBasis::observe_with_archive_offset(
            &session.conversation,
            &session.conversation,
            &policy,
            session.archived_message_count as usize,
        );
        let before = basis
            .usage_with_archive_offset(&session.conversation, 0)
            .expect("usage before archive");
        let chunk = session
            .take_cold_archive_chunk(1_700_000_000_000)
            .unwrap()
            .expect("archive chunk");
        assert!(chunk.meta.message_count >= 32);
        let after = basis
            .usage_with_archive_offset(
                &session.conversation,
                session.archived_message_count as usize,
            )
            .expect("usage after archive");
        assert_eq!(after.used_tokens, before.used_tokens);
        assert_eq!(after.breakdown, before.breakdown);
    }

    #[test]
    fn anchor_9_and_anchor_5_pin_watermark_safely() {
        let mut session = seeded_session(80, true);
        // Anchor 9: pending_visual_verification referencing m2 prevents archiving m2+.
        session.pending_visual_verification =
            Some(crate::visual_evidence::VisualVerificationFence {
                focus_input_revision: 1,
                source_tool_call_id: "call-v".into(),
                source_agent_message_id: "m2".into(),
            });
        assert!(session.safe_cold_archive_watermark() <= 2);
        session.pending_visual_verification = None;

        // Anchor 5: unclosed tool call issued at m1 pins m1+.
        session.conversation[1].tool_calls.push(ToolCallRef {
            id: "open-call-1".into(),
            name: "read_file".into(),
            arguments_json: "{}".into(),
        });
        assert!(session.safe_cold_archive_watermark() <= 1);
        session.conversation[1].tool_calls.clear();

        // Anchor 1: deferred safety review pins m3+.
        session.conversation[3].safety_review_status =
            Some(crate::chat::MessageSafetyReviewStatus::Pending);
        assert!(session.safe_cold_archive_watermark() <= 3);
    }

    #[test]
    fn steady_state_350_and_2000_turns_keep_hot_row_under_250kb() {
        for total_turns in [350usize, 2_000usize] {
            let mut session = PersistedAgentSession::new(
                format!("conv-{total_turns}"),
                "actor",
                "device",
                1,
                empty_scope(),
                "2026-12-23T00:00:00Z",
            );
            session.surface = AgentSessionSurface::AiAgent;
            let (policy, key) = test_policy("claude");

            for turn in 0..total_turns {
                let u_idx = session.total_message_count();
                let mut u = ChatMessage::text(
                    format!("m{u_idx}"),
                    ChatRole::User,
                    format!("question {turn}: {}", "q".repeat(120)),
                );
                u.data_envelope = Some(test_envelope(&format!("env-{u_idx}"), Vec::new()));
                session.conversation.push(u);

                let a_idx = session.total_message_count();
                let mut a = ChatMessage::text(
                    format!("m{a_idx}"),
                    ChatRole::Assistant,
                    format!("answer {turn}: {}", "a".repeat(200)),
                );
                a.data_envelope = Some(test_envelope(
                    &format!("env-{a_idx}"),
                    vec![format!("env-{u_idx}")],
                ));
                session.conversation.push(a);

                let covered_through = format!("m{a_idx}");
                let covered_count = u32::try_from(session.total_message_count()).unwrap();
                let entry = ModelContextEntry {
                    tools: ToolHistory::default(),
                    policy_key: key.clone(),
                    floor_group_head_message_id: None,
                    floor_after_group_head_message_id: Some(covered_through.clone()),
                    checkpoint: Some(ContextCheckpoint::V1(ContextCheckpointV1 {
                        generation: u32::try_from(turn + 1).unwrap(),
                        policy_key: key.clone(),
                        creation_policy: policy.clone(),
                        covered_from_message_id: "m0".into(),
                        covered_through_message_id: covered_through,
                        summary_omitted_through_message_id: None,
                        covered_start_index: 0,
                        summary_omitted_through_index: None,
                        covered_message_count: covered_count,
                        summary: ContextSummaryV1::default(),
                        summary_model_context_cost: 256,
                        compressor: CompressorProvenanceV1::for_call(
                            &policy,
                            1,
                            "d".repeat(64),
                            "2026-12-23T00:00:00Z",
                            &format!("turn-{turn}"),
                        ),
                        lineage: None,
                        unconsumed_tool_result_ids: Vec::new(),
                    })),
                    last_used_session_version: i64::try_from(turn + 1).unwrap(),
                };
                if let Some(existing) = session
                    .model_context_state
                    .entries
                    .iter_mut()
                    .find(|e| e.policy_key == key)
                {
                    *existing = entry;
                } else {
                    session.model_context_state.entries.push(entry);
                }
                while session
                    .take_cold_archive_chunk(1_700_000_000_000)
                    .unwrap()
                    .is_some()
                {}
            }

            let encoded = session.encode_json_for_storage().unwrap();
            eprintln!(
                "steady_state turns={total_turns} hot_bytes={} hot_msgs={} archived_msgs={} chunks={}",
                encoded.len(),
                session.conversation.len(),
                session.archived_message_count,
                session.archived_chunks.len()
            );
            assert!(
                encoded.len() <= 250 * 1024,
                "turns={total_turns} hot state_json too large: {} bytes",
                encoded.len()
            );
            assert!(
                session.conversation.len() <= 64,
                "turns={total_turns} hot window did not stay bounded: {} msgs",
                session.conversation.len()
            );
            assert!(session.first_question_summary.is_some());
            assert_eq!(session.total_message_count(), total_turns * 2);
            // Hot row must round-trip cleanly under v71 wire format.
            let decoded = PersistedAgentSession::decode_boxed_json(&encoded).unwrap();
            assert_eq!(
                decoded.archived_message_count,
                session.archived_message_count
            );
            assert_eq!(decoded.archived_chunks.len(), session.archived_chunks.len());
            assert_eq!(decoded.total_message_count(), total_turns * 2);
        }
    }

    #[test]
    fn validate_checkpoint_with_archive_allows_cold_sources_and_blocks_uncovered_hot_suffix() {
        let mut session = seeded_session(80, true);
        let (policy, key) = test_policy("claude");
        let chunk = session
            .take_cold_archive_chunk(1_700_000_000_000)
            .unwrap()
            .expect("should cut cold chunk");
        let archived = session.archived_message_count as usize;
        assert!(archived >= 32);

        let hot_tail_id = session.conversation.last().unwrap().message_id.clone();
        let entry = session
            .model_context_state
            .entries
            .iter_mut()
            .find(|e| e.policy_key == key)
            .unwrap();
        let ContextCheckpoint::V1(cp) = entry.checkpoint.as_mut().unwrap();
        cp.summary_omitted_through_message_id = Some("m0".into());
        cp.summary_omitted_through_index = Some(0);
        cp.summary.goals.push(crate::model_context::SummaryFactV1 {
            text: "Archived fact stays valid".into(),
            source_message_ids: vec!["m0".into()],
        });
        let cost = crate::trim::model_context_cost(&ChatMessage::context_summary(
            "checkpoint",
            serde_json::to_string(&cp.summary).unwrap(),
        ));
        cp.summary_model_context_cost = u64::try_from(cost).unwrap();

        let groups =
            crate::model_context::group_messages_for_policy(&session.conversation, &policy)
                .unwrap();
        let through_pos = groups
            .iter()
            .position(|g| {
                session.conversation[g.end - 1].message_id == cp.covered_through_message_id
            })
            .unwrap();
        // Positive case: cold `m0` + cold `summary_omitted_through_index=0` passes.
        crate::model_context::validate_checkpoint_with_archive(
            cp,
            &session.conversation,
            &groups,
            &policy,
            through_pos + 1,
            archived,
        )
        .expect("cold-covered checkpoint should validate");

        // Negative case: citing an uncovered hot suffix message MUST fail.
        cp.summary.goals.push(crate::model_context::SummaryFactV1 {
            text: "Uncovered suffix leak".into(),
            source_message_ids: vec![hot_tail_id],
        });
        let bad_cost = crate::trim::model_context_cost(&ChatMessage::context_summary(
            "checkpoint",
            serde_json::to_string(&cp.summary).unwrap(),
        ));
        cp.summary_model_context_cost = u64::try_from(bad_cost).unwrap();
        assert!(
            crate::model_context::validate_checkpoint_with_archive(
                cp,
                &session.conversation,
                &groups,
                &policy,
                through_pos + 1,
                archived,
            )
            .is_err(),
            "checkpoint citing uncovered hot suffix must be rejected"
        );
        assert!(chunk.meta.message_count as usize == archived);
    }

    #[test]
    fn desktop_rotation_and_file_handles_retire_without_stale_revival() {
        let mut session = seeded_session(80, true);
        let obj = desk_agent_protocol::computer_use::ObjectRef {
            snapshot_id: "snap-1".into(),
            object_kind: desk_agent_protocol::computer_use::ObjectKind::UiElement,
            token: "elem-1".into(),
        };
        let obs = serde_json::json!({
            "ReadContext": {
                "DesktopUiInspect": {
                    "application_token": "owner",
                    "adapter": { "kind": "macos_accessibility" },
                    "nodes": [{
                        "object_ref": serde_json::to_value(&obj).unwrap(),
                        "enabled": "enabled",
                        "is_protected": false,
                        "supported_actions": ["invoke"]
                    }]
                }
            }
        });
        let mut issuer = ChatMessage::text("m0", ChatRole::Assistant, "");
        issuer.tool_calls.push(ToolCallRef {
            id: "call-0".into(),
            name: crate::tool_names::DESKTOP_INSPECT_UI.into(),
            arguments_json: "{}".into(),
        });
        issuer.replay_disposition = Some(ReplayDisposition::Unavailable {
            source_context_key: None,
            reason: ReplayUnavailableReason::EvictedByStorageLimit,
        });
        let mut msg = ChatMessage::tool_result("m1", "call-0", obs.to_string());
        msg.data_envelope = Some(test_envelope("env-obs", Vec::new()));
        session.conversation[0] = issuer;
        session.conversation[1] = msg;
        assert!(
            session
                .ui_references
                .observe(&session.conversation)
                .unwrap()
        );
        assert!(session.ui_references.desktop_indexed(&obj));

        // Archiving m0/m1 advances retired watermark and drops its desktop fact.
        let _ = session.take_cold_archive_chunk(1_700_000_000_000).unwrap();
        assert!(!session.ui_references.desktop_indexed(&obj));

        // Regular hot-row save after archive must succeed and stay valid.
        let encoded = session.encode_json_for_storage().unwrap();
        assert!(!encoded.is_empty());
    }
}
