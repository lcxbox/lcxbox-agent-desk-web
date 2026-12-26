//! Metadata-only context occupancy based on the most recently prepared window.

use std::collections::{HashMap, HashSet};
use std::io::Write;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::chat::ChatMessage;
use crate::model_context::{DEFAULT_COMPRESSION_TRIGGER_PERCENT, PinnedContextPolicy};
use crate::token_estimate::{ContextUsageSource, TokenCalibration, apply_calibration};
use crate::trim::model_context_cost;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextUsageBasis {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wire_snapshot: Option<ContextWireSnapshot>,
    pub max_context_tokens: usize,
    pub trigger_limit_tokens: usize,
    #[serde(default = "default_trigger_percent")]
    pub trigger_percent: u8,
    pub limit_tokens: usize,
    #[serde(default)]
    pub calibration: TokenCalibration,
    /// Uncalibrated raw request-overhead token estimates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    request_budget: Option<ContextRequestBudget>,
    retained_ids: Vec<String>,
    /// Uncalibrated `(message_id, source_digest, raw_tokens, raw_replay_tokens)`.
    retained_costs: Vec<(String, String, usize, usize)>,
    /// Per-entry `is_tool` classification aligned with `retained_costs` so
    /// archived retained messages keep exact breakdown accounting without cold reads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    retained_is_tool: Vec<bool>,
    synthetic_tokens: usize,
    observed_len: usize,
    observed_tail_id: Option<String>,
}

const fn default_trigger_percent() -> u8 {
    DEFAULT_COMPRESSION_TRIGGER_PERCENT
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ContextWireSnapshot {
    request_bytes: usize,
    wire_context_bytes: usize,
    /// Uncalibrated wire-estimated input tokens for the prepared body.
    estimated_input_tokens: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextUsage {
    pub used_tokens: usize,
    pub max_context_tokens: usize,
    pub trigger_limit_tokens: usize,
    pub trigger_percent: u8,
    pub history_used_tokens: usize,
    pub history_limit_tokens: usize,
    pub calibration_permille: u32,
    pub usage_source: ContextUsageSource,
    pub history_is_estimated: bool,
    pub prepared_request_bytes: Option<usize>,
    pub latest_model_call: Option<crate::thinking_context::ProviderContextObservation>,
    pub breakdown: ContextUsageBreakdown,
    pub request_budget: Option<ContextRequestBudget>,
}

/// Token breakdown of the overhead reserved before selecting the history window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextRequestBudget {
    pub system_prompt_tokens: usize,
    pub tool_definitions_tokens: usize,
    pub other_overhead_tokens: usize,
    /// Skill catalogue, instructions and files, excluded from the other parts.
    #[serde(default)]
    pub skill_tokens: usize,
}

impl ContextRequestBudget {
    pub fn overhead_tokens(&self) -> Option<usize> {
        self.system_prompt_tokens
            .checked_add(self.tool_definitions_tokens)?
            .checked_add(self.other_overhead_tokens)?
            .checked_add(self.skill_tokens)
    }

    pub fn matches_history_limit(
        &self,
        history_limit_tokens: usize,
        trigger_limit_tokens: usize,
        max_context_tokens: usize,
    ) -> bool {
        if history_limit_tokens == 0
            || history_limit_tokens > trigger_limit_tokens
            || trigger_limit_tokens > max_context_tokens
        {
            return false;
        }
        self.overhead_tokens()
            .and_then(|overhead| overhead.checked_add(history_limit_tokens))
            .is_some_and(|total| total == trigger_limit_tokens)
    }

    fn calibrated(&self, permille: u32) -> Self {
        Self {
            system_prompt_tokens: apply_calibration(self.system_prompt_tokens, permille),
            tool_definitions_tokens: apply_calibration(self.tool_definitions_tokens, permille),
            other_overhead_tokens: apply_calibration(self.other_overhead_tokens, permille),
            skill_tokens: apply_calibration(self.skill_tokens, permille),
        }
    }
}

/// Calibrated token costs of the prepared history; contains no message or replay content.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContextUsageBreakdown {
    pub messages_tokens: usize,
    pub tools_tokens: usize,
    pub replay_tokens: usize,
    pub projected_tokens: usize,
    pub calibration_delta_tokens: i64,
}

struct Sha256Writer(Sha256);

impl Write for Sha256Writer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn source_digest(message: &ChatMessage) -> String {
    let mut writer = Sha256Writer(Sha256::new());
    serde_json::to_writer(&mut writer, message).expect("message is serializable");
    format!("{:x}", writer.0.finalize())
}

impl ContextUsageBasis {
    /// The message ID anchoring the latest observation (kept hot by anchor 12).
    pub fn observed_tail_id(&self) -> Option<&str> {
        self.observed_tail_id.as_deref()
    }

    pub fn calibration_permille(&self) -> u32 {
        self.calibration.clamped_permille()
    }

    pub fn observe(
        history: &[ChatMessage],
        projected: &[ChatMessage],
        policy: &PinnedContextPolicy,
    ) -> Self {
        Self::observe_with_archive_offset(history, projected, policy, 0)
    }

    pub fn observe_with_archive_offset(
        history: &[ChatMessage],
        projected: &[ChatMessage],
        policy: &PinnedContextPolicy,
        archived_message_count: usize,
    ) -> Self {
        let mut history_by_id: HashMap<&str, &ChatMessage> = HashMap::with_capacity(history.len());
        for source in history {
            history_by_id
                .entry(source.message_id.as_str())
                .or_insert(source);
        }
        let mut retained_ids = Vec::new();
        let mut retained_costs = Vec::new();
        let mut retained_is_tool = Vec::new();
        let mut synthetic_tokens = 0usize;
        for m in projected {
            if let Some(&source) = history_by_id.get(m.message_id.as_str()) {
                retained_ids.push(m.message_id.clone());
                retained_costs.push((
                    m.message_id.clone(),
                    source_digest(source),
                    model_context_cost(m),
                    crate::trim::model_replay_cost(m),
                ));
                retained_is_tool.push(
                    source.role == crate::chat::ChatRole::Tool || !source.tool_calls.is_empty(),
                );
            } else {
                synthetic_tokens = synthetic_tokens.saturating_add(model_context_cost(m));
            }
        }
        Self {
            wire_snapshot: None,
            max_context_tokens: policy.max_context_tokens,
            trigger_limit_tokens: policy.effective_input_limit_tokens(),
            trigger_percent: policy.compression_trigger_percent,
            limit_tokens: policy.history_context_tokens(),
            calibration: TokenCalibration::default(),
            request_budget: None,
            retained_ids,
            retained_costs,
            retained_is_tool,
            synthetic_tokens,
            observed_len: archived_message_count.saturating_add(history.len()),
            observed_tail_id: history.last().map(|m| m.message_id.clone()),
        }
    }

    pub fn with_calibration(mut self, calibration: TokenCalibration) -> Self {
        self.calibration = calibration;
        self
    }

    /// Store raw uncalibrated request overhead parts.
    pub fn with_request_budget(mut self, budget: Option<ContextRequestBudget>) -> Self {
        self.request_budget = budget;
        self
    }

    pub fn with_wire_projection(
        mut self,
        preparation: &crate::model_preparation::ModelRequestPreparation,
    ) -> Self {
        self.wire_snapshot = Some(ContextWireSnapshot {
            request_bytes: preparation.total_bytes,
            wire_context_bytes: preparation.wire_context_bytes,
            estimated_input_tokens: preparation.estimated_input_tokens,
        });
        self
    }

    /// Anchor calibration to a completed provider observation for this prepared request.
    pub fn apply_provider_observation(
        &mut self,
        observation: &crate::thinking_context::ProviderContextObservation,
    ) {
        if observation.stale {
            return;
        }
        let Some(actual) = observation.input_tokens else {
            return;
        };
        let raw_history = self
            .retained_costs
            .iter()
            .fold(self.synthetic_tokens, |acc, (_, _, t, _)| {
                acc.saturating_add(*t)
            });
        let overhead = self
            .request_budget
            .as_ref()
            .and_then(ContextRequestBudget::overhead_tokens)
            .unwrap_or(0);
        let raw_basis_total = raw_history.saturating_add(overhead) as u64;
        let wire_estimated = self
            .wire_snapshot
            .as_ref()
            .map(|s| s.estimated_input_tokens as u64)
            .unwrap_or(raw_basis_total);
        if let Some(permille) = crate::token_estimate::compute_calibration_permille(
            actual,
            observation.cleared_input_tokens,
            wire_estimated,
        ) {
            self.calibration.calibration_permille = permille;
        }
        self.calibration.anchored_input_tokens = Some(actual);
        self.calibration.anchored_estimated_tokens = Some(raw_basis_total);
        self.calibration.usage_source = ContextUsageSource::ProviderAnchored;
    }

    /// Clear anchor after same-model compaction while preserving learned `calibration_permille`.
    pub fn clear_anchor(&mut self) {
        self.calibration.clear_anchor();
    }

    /// Reset anchor and calibration ratio after model, protocol or profile changes.
    pub fn reset_calibration(&mut self) {
        self.calibration.reset();
    }

    /// Include replies, tool results and newly accepted input since observation.
    pub fn usage(&self, history: &[ChatMessage]) -> Option<ContextUsage> {
        self.usage_with_archive_offset(history, 0)
    }

    /// Cold-archive-aware O(N) variant of [`Self::usage`]. Retained messages
    /// moved to cold chunks are accounted from cached snapshot costs with zero cold reads.
    pub fn usage_with_archive_offset(
        &self,
        history: &[ChatMessage],
        archived_message_count: usize,
    ) -> Option<ContextUsage> {
        let logical_len = archived_message_count.saturating_add(history.len());
        if self.max_context_tokens == 0
            || self.trigger_limit_tokens == 0
            || logical_len < self.observed_len
        {
            return None;
        }
        let observed_tail = self
            .observed_len
            .checked_sub(1)
            .and_then(|idx| idx.checked_sub(archived_message_count))
            .and_then(|hot_idx| history.get(hot_idx))
            .map(|m| &m.message_id);
        if self.observed_len > 0 && observed_tail != self.observed_tail_id.as_ref() {
            return None;
        }
        if self.observed_len == 0 && self.observed_tail_id.is_some() {
            return None;
        }

        let ids: HashSet<&str> = self.retained_ids.iter().map(String::as_str).collect();
        let mut retained_index: HashMap<&str, (&str, usize, usize)> =
            HashMap::with_capacity(self.retained_costs.len());
        for (id, digest, cost, replay) in &self.retained_costs {
            retained_index
                .entry(id.as_str())
                .or_insert((digest.as_str(), *cost, *replay));
        }

        let mut seen_hot: HashSet<&str> = HashSet::new();
        let mut raw_messages = 0usize;
        let mut raw_tools = 0usize;
        let mut raw_replay = 0usize;
        let raw_projected = self.synthetic_tokens;
        let mut raw_history_total = self.synthetic_tokens;
        let mut source_changed = false;
        let display = crate::goal_projection::display_summary_ids(history);

        for (i, message) in history.iter().enumerate() {
            let in_retained = ids.contains(message.message_id.as_str());
            let after_observed = archived_message_count.saturating_add(i) >= self.observed_len
                && !display.contains(&message.message_id);
            if !in_retained && !after_observed {
                continue;
            }
            if in_retained {
                seen_hot.insert(message.message_id.as_str());
            }
            let prepared = retained_index
                .get(message.message_id.as_str())
                .copied()
                .filter(|(digest, _, _)| *digest == source_digest(message));
            if in_retained && prepared.is_none() {
                source_changed = true;
            }
            let cost = prepared.map_or_else(|| model_context_cost(message), |(_, cost, _)| cost);
            let replay =
                prepared.map_or_else(|| crate::trim::model_replay_cost(message), |(_, _, r)| r);
            raw_replay = raw_replay.checked_add(replay)?;
            let category =
                if message.role == crate::chat::ChatRole::Tool || !message.tool_calls.is_empty() {
                    &mut raw_tools
                } else {
                    &mut raw_messages
                };
            *category = category.checked_add(cost.saturating_sub(replay))?;
            raw_history_total = raw_history_total.checked_add(cost)?;
        }

        // Account retained messages archived to cold chunks directly from cached costs.
        for (idx, (id, _, cost, replay)) in self.retained_costs.iter().enumerate() {
            if seen_hot.contains(id.as_str()) {
                continue;
            }
            let is_tool = self.retained_is_tool.get(idx).copied().unwrap_or(false);
            raw_replay = raw_replay.checked_add(*replay)?;
            let category = if is_tool {
                &mut raw_tools
            } else {
                &mut raw_messages
            };
            *category = category.checked_add(cost.saturating_sub(*replay))?;
            raw_history_total = raw_history_total.checked_add(*cost)?;
        }

        let permille = self.calibration.clamped_permille();
        let calibrated_budget = self.request_budget.as_ref().map(|b| b.calibrated(permille));
        let candidate_overhead = calibrated_budget
            .as_ref()
            .and_then(ContextRequestBudget::overhead_tokens)
            .unwrap_or(0);
        let candidate_history_limit = self.trigger_limit_tokens.saturating_sub(candidate_overhead);
        let validated_budget = calibrated_budget.filter(|b| {
            b.matches_history_limit(
                candidate_history_limit,
                self.trigger_limit_tokens,
                self.max_context_tokens,
            )
        });
        let request_overhead_display = validated_budget
            .as_ref()
            .and_then(ContextRequestBudget::overhead_tokens)
            .unwrap_or(0);
        let history_limit_tokens = if validated_budget.is_some() {
            candidate_history_limit
        } else {
            self.limit_tokens.min(self.trigger_limit_tokens)
        };
        let raw_overhead = self
            .request_budget
            .as_ref()
            .and_then(ContextRequestBudget::overhead_tokens)
            .unwrap_or(0);
        let raw_total_now = raw_history_total.saturating_add(raw_overhead);

        let messages_tokens = apply_calibration(raw_messages, permille);
        let tools_tokens = apply_calibration(raw_tools, permille);
        let replay_tokens = apply_calibration(raw_replay, permille);
        let projected_tokens = apply_calibration(raw_projected, permille);
        let history_parts_display = messages_tokens
            .saturating_add(tools_tokens)
            .saturating_add(replay_tokens)
            .saturating_add(projected_tokens);

        let (used_tokens, usage_source) = match (
            self.calibration.usage_source,
            self.calibration.anchored_input_tokens,
            self.calibration.anchored_estimated_tokens,
        ) {
            (ContextUsageSource::ProviderAnchored, Some(anchored), Some(anchored_est))
                if !source_changed && (raw_total_now as u64) >= anchored_est =>
            {
                let delta_raw = (raw_total_now as u64).saturating_sub(anchored_est);
                let total = anchored.saturating_add(crate::token_estimate::apply_calibration_u64(
                    delta_raw, permille,
                ));
                (
                    usize::try_from(total).unwrap_or(usize::MAX),
                    ContextUsageSource::ProviderAnchored,
                )
            }
            _ => (
                apply_calibration(raw_total_now, permille),
                ContextUsageSource::Estimated,
            ),
        };

        let displayed_sum = request_overhead_display.saturating_add(history_parts_display);
        let calibration_delta_tokens = (used_tokens as i64).saturating_sub(displayed_sum as i64);
        let history_used_tokens = used_tokens.saturating_sub(request_overhead_display);

        Some(ContextUsage {
            used_tokens,
            max_context_tokens: self.max_context_tokens,
            trigger_limit_tokens: self.trigger_limit_tokens,
            trigger_percent: self.trigger_percent,
            history_used_tokens,
            history_limit_tokens,
            calibration_permille: permille,
            usage_source,
            history_is_estimated: usage_source == ContextUsageSource::Estimated
                || self.wire_snapshot.is_none()
                || source_changed
                || logical_len != self.observed_len,
            prepared_request_bytes: self.wire_snapshot.as_ref().map(|s| s.request_bytes),
            latest_model_call: None,
            breakdown: ContextUsageBreakdown {
                messages_tokens,
                tools_tokens,
                replay_tokens,
                projected_tokens,
                calibration_delta_tokens,
            },
            request_budget: validated_budget,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chat::ChatRole, model_profile::WireProtocol, replay::SourceContextKey,
        thinking_context::ProviderContextObservation,
    };

    fn policy() -> PinnedContextPolicy {
        PinnedContextPolicy::new(
            SourceContextKey::derive(
                WireProtocol::OpenAiChatCompletions,
                "provider",
                "model",
                "test",
            ),
            1,
            crate::MIN_MODEL_CONTEXT_TOKENS * 4,
        )
        .unwrap()
        .with_request_overhead_tokens(512)
        .unwrap()
    }

    #[test]
    fn identity_holds_across_cold_start_anchor_clearing_and_delta() {
        let p = policy();
        let mut history = vec![ChatMessage::text("u1", ChatRole::User, "hello world 你好")];
        let request = crate::seam::ModelRequest::text_only(
            history.clone(),
            crate::prompt::ResponseFormatSpec::None,
        );
        let body = serde_json::json!({"messages":[{"role":"user","content":"hello world 你好"}]});
        let measured = crate::model_preparation::ModelRequestPreparation::measure(
            &body,
            &request,
            p.effective_input_limit_tokens(),
        )
        .unwrap();
        let mut basis = ContextUsageBasis::observe(&history, &history, &p)
            .with_wire_projection(&measured)
            .with_request_budget(Some(ContextRequestBudget {
                system_prompt_tokens: 101,
                tool_definitions_tokens: 203,
                other_overhead_tokens: 55,
                skill_tokens: 19,
            }));

        // Cold start
        let cold = basis.usage(&history).unwrap();
        assert_eq!(cold.usage_source, ContextUsageSource::Estimated);
        assert_eq!(cold.calibration_permille, 1_000);
        assert_eq!(cold.prepared_request_bytes, Some(measured.total_bytes));
        let budget = cold.request_budget.as_ref().unwrap();
        assert_eq!(
            budget.overhead_tokens().unwrap()
                + cold.breakdown.messages_tokens
                + cold.breakdown.tools_tokens
                + cold.breakdown.replay_tokens
                + cold.breakdown.projected_tokens
                + cold.breakdown.calibration_delta_tokens as usize,
            cold.used_tokens
        );
        assert!(budget.matches_history_limit(
            cold.history_limit_tokens,
            cold.trigger_limit_tokens,
            cold.max_context_tokens
        ));

        // Provider observation anchors calibration (even with Anthropic cleared thinking)
        let obs = ProviderContextObservation {
            input_tokens: Some(400),
            cleared_input_tokens: Some(100),
            stale: false,
            ..Default::default()
        };
        basis.apply_provider_observation(&obs);
        let anchored = basis.usage(&history).unwrap();
        assert_eq!(anchored.usage_source, ContextUsageSource::ProviderAnchored);
        assert_eq!(anchored.used_tokens, 400);
        assert_eq!(
            anchored.calibration_permille,
            crate::token_estimate::compute_calibration_permille(
                400,
                Some(100),
                measured.estimated_input_tokens as u64
            )
            .unwrap_or(1_000)
        );
        let ab = anchored.request_budget.as_ref().unwrap();
        let sum = ab.overhead_tokens().unwrap() as i64
            + anchored.breakdown.messages_tokens as i64
            + anchored.breakdown.tools_tokens as i64
            + anchored.breakdown.replay_tokens as i64
            + anchored.breakdown.projected_tokens as i64
            + anchored.breakdown.calibration_delta_tokens;
        assert_eq!(sum, anchored.used_tokens as i64);

        // Append new message -> delta calibrated
        history.push(ChatMessage::text("a1", ChatRole::Assistant, "reply text"));
        let later = basis.usage(&history).unwrap();
        assert!(later.used_tokens > anchored.used_tokens);
        assert!(later.history_is_estimated);

        // Same-model compression clears anchor while preserving permille
        let permille = later.calibration_permille;
        basis.clear_anchor();
        let after_compress = basis.usage(&history).unwrap();
        assert_eq!(after_compress.usage_source, ContextUsageSource::Estimated);
        assert_eq!(after_compress.calibration_permille, permille);

        // Model switch resets everything
        basis.reset_calibration();
        let after_reset = basis.usage(&history).unwrap();
        assert_eq!(after_reset.calibration_permille, 1_000);
        assert_eq!(after_reset.usage_source, ContextUsageSource::Estimated);
    }

    #[test]
    fn archived_retained_costs_keep_accounting_without_cold_reads() {
        let p = policy();
        let full = vec![
            ChatMessage::text("m1", ChatRole::User, "archived question"),
            ChatMessage::text("m2", ChatRole::Assistant, "hot reply"),
        ];
        let basis = ContextUsageBasis::observe_with_archive_offset(&full, &full, &p, 0);
        let hot_only = vec![full[1].clone()];
        let usage = basis.usage_with_archive_offset(&hot_only, 1).unwrap();
        assert!(usage.breakdown.messages_tokens > 0);
    }

    #[test]
    fn filtered_budget_keeps_history_and_delta_self_consistent() {
        let p = policy();
        let history = vec![ChatMessage::text("m1", ChatRole::User, "hello world")];
        let mut basis = ContextUsageBasis::observe_with_archive_offset(&history, &history, &p, 0)
            .with_request_budget(Some(ContextRequestBudget {
                system_prompt_tokens: p.effective_input_limit_tokens(),
                tool_definitions_tokens: 0,
                other_overhead_tokens: 0,
                skill_tokens: 0,
            }))
            .with_calibration(TokenCalibration {
                calibration_permille: 2_000,
                anchored_input_tokens: None,
                anchored_estimated_tokens: None,
                usage_source: ContextUsageSource::Estimated,
            });
        let usage = basis.usage(&history).unwrap();
        assert!(usage.request_budget.is_none());
        assert_eq!(usage.history_used_tokens, usage.used_tokens);
        let parts = usage.breakdown.messages_tokens
            + usage.breakdown.tools_tokens
            + usage.breakdown.replay_tokens
            + usage.breakdown.projected_tokens;
        assert_eq!(
            parts as i64 + usage.breakdown.calibration_delta_tokens,
            usage.used_tokens as i64
        );
        basis.reset_calibration();
    }
}
