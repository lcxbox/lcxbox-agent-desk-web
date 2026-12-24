//! Metadata-only context occupancy based on the most recently prepared window.

use crate::{chat::ChatMessage, model_context::PinnedContextPolicy, trim::model_context_cost};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextUsageBasis {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wire_snapshot: Option<ContextWireSnapshot>,
    pub limit_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    request_budget: Option<ContextRequestBudget>,
    retained_ids: Vec<String>,
    retained_costs: Vec<(String, String, usize, usize)>,
    /// Per-entry `is_tool` classification aligned with `retained_costs` so
    /// archived retained messages keep exact breakdown accounting without cold reads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    retained_is_tool: Vec<bool>,
    synthetic_bytes: usize,
    observed_len: usize,
    observed_tail_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ContextWireSnapshot {
    request_bytes: usize,
    context_bytes: usize,
    history_adjustment: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextUsage {
    pub prepared_request_bytes: Option<usize>,
    pub prepared_context_bytes: Option<usize>,
    pub history_is_estimated: bool,
    pub latest_model_call: Option<crate::thinking_context::ProviderContextObservation>,
    pub used_bytes: usize,
    pub limit_bytes: usize,
    pub breakdown: ContextUsageBreakdown,
    pub request_budget: Option<ContextRequestBudget>,
}

/// Metadata for the overhead reserved before selecting the history window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextRequestBudget {
    pub total_bytes: usize,
    pub system_prompt_bytes: usize,
    pub tool_definitions_bytes: usize,
    pub other_overhead_bytes: usize,
    /// Skill catalogue, instructions and files, excluded from the other parts.
    #[serde(default)]
    pub skill_bytes: usize,
}

impl ContextRequestBudget {
    pub fn matches_history_limit(&self, limit_bytes: usize) -> bool {
        self.system_prompt_bytes
            .checked_add(self.tool_definitions_bytes)
            .and_then(|overhead| overhead.checked_add(self.other_overhead_bytes))
            .and_then(|overhead| overhead.checked_add(self.skill_bytes))
            .and_then(|overhead| self.total_bytes.checked_sub(overhead))
            .is_some_and(|remaining| remaining > 0 && remaining == limit_bytes)
    }
}

/// Costs of the prepared history only; contains no message or replay content.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContextUsageBreakdown {
    pub protocol_bytes: i64,
    pub messages_bytes: usize,
    pub tools_bytes: usize,
    pub replay_bytes: usize,
    pub projected_bytes: usize,
}

fn source_digest(message: &ChatMessage) -> String {
    use sha2::{Digest, Sha256};
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(message).expect("message is serializable"))
    )
}

impl ContextUsageBasis {
    /// The message ID anchoring the latest observation (kept hot by anchor 12).
    pub fn observed_tail_id(&self) -> Option<&str> {
        self.observed_tail_id.as_deref()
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
        let ids: std::collections::HashSet<_> =
            history.iter().map(|m| m.message_id.as_str()).collect();
        let mut retained_costs = Vec::new();
        let mut retained_is_tool = Vec::new();
        for m in projected
            .iter()
            .filter(|m| ids.contains(m.message_id.as_str()))
        {
            if let Some(source) = history
                .iter()
                .find(|source| source.message_id == m.message_id)
            {
                retained_costs.push((
                    m.message_id.clone(),
                    source_digest(source),
                    model_context_cost(m),
                    crate::trim::model_replay_cost(m),
                ));
                retained_is_tool.push(
                    source.role == crate::chat::ChatRole::Tool || !source.tool_calls.is_empty(),
                );
            }
        }
        Self {
            wire_snapshot: None,
            limit_bytes: policy.history_context_bytes(),
            request_budget: None,
            retained_ids: projected
                .iter()
                .filter(|m| ids.contains(m.message_id.as_str()))
                .map(|m| m.message_id.clone())
                .collect(),
            retained_costs,
            retained_is_tool,
            synthetic_bytes: projected
                .iter()
                .filter(|m| !ids.contains(m.message_id.as_str()))
                .map(model_context_cost)
                .sum(),
            observed_len: archived_message_count.saturating_add(history.len()),
            observed_tail_id: history.last().map(|m| m.message_id.clone()),
        }
    }

    /// Missing or inconsistent display metadata cannot invalidate history usage.
    pub fn with_request_budget(mut self, budget: Option<ContextRequestBudget>) -> Self {
        self.request_budget =
            budget.filter(|budget| budget.matches_history_limit(self.limit_bytes));
        self
    }

    pub fn with_wire_projection(
        mut self,
        preparation: &crate::model_preparation::ModelRequestPreparation,
        overhead: usize,
    ) -> Self {
        let projected = self
            .retained_costs
            .iter()
            .try_fold(self.synthetic_bytes, |total, (_, _, bytes, _)| {
                total.checked_add(*bytes)
            });
        self.wire_snapshot = projected.and_then(|projected| {
            Some(ContextWireSnapshot {
                request_bytes: preparation.total_bytes,
                context_bytes: preparation.context_bytes,
                history_adjustment: i64::try_from(preparation.context_bytes.checked_sub(overhead)?)
                    .ok()?
                    .checked_sub(i64::try_from(projected).ok()?)?,
            })
        });
        self
    }

    /// Include replies, tool results and newly accepted input since observation.
    /// The next step may choose different tools/overhead, so this is not a promise
    /// that the same number of user-entered bytes will fit on the next request.
    pub fn usage(&self, history: &[ChatMessage]) -> Option<ContextUsage> {
        self.usage_with_archive_offset(history, 0)
    }

    /// Cold-archive-aware variant of [`Self::usage`]. `observed_len` is a logical
    /// total length (`archived_message_count + hot_len`). Retained messages that
    /// have already moved to cold chunks are accounted from their cached snapshot
    /// costs with zero cold reads.
    pub fn usage_with_archive_offset(
        &self,
        history: &[ChatMessage],
        archived_message_count: usize,
    ) -> Option<ContextUsage> {
        let logical_len = archived_message_count.saturating_add(history.len());
        if self.limit_bytes == 0 || logical_len < self.observed_len {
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
        let ids: std::collections::HashSet<&str> =
            self.retained_ids.iter().map(String::as_str).collect();
        let mut seen_hot: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut breakdown = ContextUsageBreakdown {
            projected_bytes: self.synthetic_bytes,
            ..Default::default()
        };
        let mut used_bytes = self.synthetic_bytes;
        let mut source_changed = false;
        let display = crate::goal_projection::display_summary_ids(history);
        for (_, message) in history.iter().enumerate().filter(|(i, m)| {
            ids.contains(m.message_id.as_str())
                || (archived_message_count.saturating_add(*i) >= self.observed_len
                    && !display.contains(&m.message_id))
        }) {
            if ids.contains(message.message_id.as_str()) {
                seen_hot.insert(message.message_id.as_str());
            }
            let prepared = self.retained_costs.iter().find(|(id, digest, _, _)| {
                id == &message.message_id && digest == &source_digest(message)
            });
            if ids.contains(message.message_id.as_str()) && prepared.is_none() {
                source_changed = true;
            }
            let cost =
                prepared.map_or_else(|| model_context_cost(message), |(_, _, cost, _)| *cost);
            let replay = prepared.map_or_else(
                || crate::trim::model_replay_cost(message),
                |(_, _, _, replay)| *replay,
            );
            breakdown.replay_bytes = breakdown.replay_bytes.checked_add(replay)?;
            let category =
                if message.role == crate::chat::ChatRole::Tool || !message.tool_calls.is_empty() {
                    &mut breakdown.tools_bytes
                } else {
                    &mut breakdown.messages_bytes
                };
            *category = category.checked_add(cost.checked_sub(replay)?)?;
            used_bytes = used_bytes.checked_add(cost)?;
        }
        // Account retained messages that have already been archived to cold chunks
        // directly from their observed snapshot costs (zero cold reads, no drop/underflow).
        for (idx, (id, _, cost, replay)) in self.retained_costs.iter().enumerate() {
            if seen_hot.contains(id.as_str()) {
                continue;
            }
            let is_tool = self.retained_is_tool.get(idx).copied().unwrap_or(false);
            breakdown.replay_bytes = breakdown.replay_bytes.checked_add(*replay)?;
            let category = if is_tool {
                &mut breakdown.tools_bytes
            } else {
                &mut breakdown.messages_bytes
            };
            *category = category.checked_add(cost.checked_sub(*replay)?)?;
            used_bytes = used_bytes.checked_add(*cost)?;
        }
        if let Some(snapshot) = &self.wire_snapshot {
            used_bytes = usize::try_from(
                i128::try_from(used_bytes).ok()? + i128::from(snapshot.history_adjustment),
            )
            .ok()?;
            breakdown.protocol_bytes = snapshot.history_adjustment;
        }
        Some(ContextUsage {
            prepared_request_bytes: self
                .wire_snapshot
                .as_ref()
                .map(|snapshot| snapshot.request_bytes),
            prepared_context_bytes: self
                .wire_snapshot
                .as_ref()
                .map(|snapshot| snapshot.context_bytes),
            history_is_estimated: self.wire_snapshot.is_none()
                || source_changed
                || logical_len != self.observed_len,
            latest_model_call: None,
            used_bytes,
            limit_bytes: self.limit_bytes,
            breakdown,
            request_budget: self
                .request_budget
                .as_ref()
                .filter(|budget| budget.matches_history_limit(self.limit_bytes))
                .cloned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{chat::ChatRole, model_profile::WireProtocol, replay::SourceContextKey};

    fn policy() -> PinnedContextPolicy {
        PinnedContextPolicy::new(
            SourceContextKey::derive(
                WireProtocol::OpenAiChatCompletions,
                "provider",
                "model",
                "test",
            ),
            1,
            crate::MIN_MODEL_CONTEXT_BYTES * 2,
        )
        .unwrap()
        .with_request_overhead_bytes(1024)
        .unwrap()
    }

    #[test]
    fn actual_preparation_tracks_signed_protocol_adjustments_and_later_estimates() {
        let history = vec![ChatMessage::text("user", ChatRole::User, "hello")];
        let mut request = crate::seam::ModelRequest::text_only(
            history.clone(),
            crate::prompt::ResponseFormatSpec::None,
        );
        let body = serde_json::json!({"messages":[{"role":"user","content":"hello"}]});
        let measured = crate::model_preparation::ModelRequestPreparation::measure(
            &body,
            &request,
            policy().max_context_bytes,
        )
        .unwrap();
        let basis = ContextUsageBasis::observe(&history, &history, &policy())
            .with_wire_projection(&measured, 12);
        let actual = basis.usage(&history).unwrap();
        assert_eq!(actual.used_bytes, measured.context_bytes - 12);
        assert_eq!(actual.prepared_request_bytes, Some(measured.context_bytes));
        assert!(!actual.history_is_estimated);
        request
            .messages
            .push(ChatMessage::text("answer", ChatRole::Assistant, "new text"));
        let later = basis.usage(&request.messages).unwrap();
        assert!(later.history_is_estimated);
        assert!(later.used_bytes > actual.used_bytes);
        assert_eq!(later.prepared_request_bytes, actual.prepared_request_bytes);
    }

    #[test]
    fn request_budget_survives_persistence_without_recounting_history() {
        let policy = policy();
        let budget = ContextRequestBudget {
            total_bytes: policy.max_context_bytes,
            system_prompt_bytes: 192,
            tool_definitions_bytes: 512,
            other_overhead_bytes: 256,
            skill_bytes: 64,
        };
        let message = ChatMessage::text("u", ChatRole::User, "private conversation body");
        let mut history = vec![message.clone()];
        let basis = ContextUsageBasis::observe(&history, &history, &policy)
            .with_request_budget(Some(budget.clone()));
        let encoded = serde_json::to_string(&basis).unwrap();
        assert!(!encoded.contains(&message.text));
        let restored: ContextUsageBasis = serde_json::from_str(&encoded).unwrap();
        assert_eq!(restored, basis);
        let reply = ChatMessage::text("a", ChatRole::Assistant, "new response");
        history.push(reply.clone());
        let usage = restored.usage(&history).unwrap();
        assert_eq!(usage.request_budget, Some(budget));
        assert_eq!(usage.limit_bytes, policy.history_context_bytes());
        assert_eq!(
            usage.used_bytes,
            model_context_cost(&message) + model_context_cost(&reply)
        );
        assert_eq!(usage.breakdown.messages_bytes, usage.used_bytes);
        assert!(restored.usage(&[]).is_none());
    }

    #[test]
    fn unknown_or_invalid_request_metadata_does_not_invalidate_history_usage() {
        let policy = policy();
        let basis = ContextUsageBasis::observe(&[], &[], &policy);
        assert!(basis.usage(&[]).unwrap().request_budget.is_none());
        let valid = ContextRequestBudget {
            total_bytes: policy.max_context_bytes,
            system_prompt_bytes: 256,
            tool_definitions_bytes: 512,
            other_overhead_bytes: 256,
            skill_bytes: 0,
        };
        let invalid_budgets = [
            ContextRequestBudget {
                skill_bytes: 1,
                ..valid.clone()
            },
            ContextRequestBudget {
                other_overhead_bytes: 255,
                ..valid.clone()
            },
            ContextRequestBudget {
                total_bytes: 512,
                ..valid.clone()
            },
            ContextRequestBudget {
                system_prompt_bytes: usize::MAX,
                ..valid.clone()
            },
            ContextRequestBudget {
                total_bytes: 1024,
                ..valid
            },
        ];
        for invalid in invalid_budgets {
            let mut restored = basis.clone();
            restored.request_budget = Some(invalid.clone());
            assert!(restored.usage(&[]).unwrap().request_budget.is_none());
            assert_eq!(
                basis.clone().with_request_budget(Some(invalid)).usage(&[]),
                basis.usage(&[])
            );
        }
    }

    #[test]
    fn counts_retained_history_summary_and_new_results_without_omitted_history() {
        let old = ChatMessage::text("old", ChatRole::User, "old content".repeat(100));
        let current = ChatMessage::text("current", ChatRole::User, "你好");
        let summary = ChatMessage::text("summary", ChatRole::ContextSummary, "summary");
        let mut history = vec![old, current.clone()];
        let policy = policy();
        let basis =
            ContextUsageBasis::observe(&history, &[summary.clone(), current.clone()], &policy);
        let result = ChatMessage::text("result", ChatRole::Assistant, "result");
        history.push(result.clone());
        let usage = basis.usage(&history).unwrap();
        assert_eq!(usage.limit_bytes, policy.max_context_bytes - 1024);
        assert_eq!(
            usage.used_bytes,
            model_context_cost(&summary)
                + model_context_cost(&current)
                + model_context_cost(&result)
        );
        let restored: ContextUsageBasis =
            serde_json::from_str(&serde_json::to_string(&basis).unwrap()).unwrap();
        assert_eq!(restored.usage(&history), Some(usage));
        let refreshed =
            ContextUsageBasis::observe(&history, std::slice::from_ref(&result), &policy);
        assert_eq!(
            refreshed.usage(&history).unwrap().used_bytes,
            model_context_cost(&result)
        );
        history.clear();
        assert!(basis.usage(&history).is_none());
    }

    #[test]
    fn reports_overflow_without_clamping_actual_usage() {
        let policy = policy();
        let basis = ContextUsageBasis::observe(&[], &[], &policy);
        let message = ChatMessage::text(
            "large",
            ChatRole::User,
            "x".repeat(policy.max_context_bytes),
        );
        let usage = basis.usage(&[message]).unwrap();
        assert!(usage.used_bytes > usage.limit_bytes);
    }

    #[test]
    fn breakdown_counts_retained_replay_once_and_excludes_display_reasoning_and_omitted_history() {
        use crate::{
            chat::ToolCallRef,
            replay::{ProviderReplayEnvelope, ReplayCodec, ReplayDisposition},
        };
        let policy = policy();
        let old = ChatMessage::text("old", ChatRole::User, "omitted".repeat(1000));
        let user = ChatMessage::text("u", ChatRole::User, "requirement");
        let mut call = ChatMessage::agent_tool_calls(
            "call",
            "",
            vec![ToolCallRef {
                id: "tool".into(),
                name: "read_subagent_reports".into(),
                arguments_json: "{}".into(),
            }],
        );
        call.reasoning = Some("display-only".repeat(1000));
        let replay = ReplayDisposition::Present {
            envelope: ProviderReplayEnvelope::new(
                ReplayCodec::OpenAiReasoningContent,
                policy.source_context_key.clone(),
                serde_json::json!("required provider replay"),
            ),
        };
        call.replay_disposition = Some(replay.clone());
        let summary = ChatMessage::text("summary", ChatRole::ContextSummary, "compact history");
        let mut history = vec![old, user.clone(), call.clone()];
        let basis = ContextUsageBasis::observe(
            &history,
            &[summary.clone(), user.clone(), call.clone()],
            &policy,
        );
        let result = ChatMessage::tool_result("result", "tool", "original receipt");
        history.push(result.clone());
        let usage = basis.usage(&history).unwrap();
        assert_eq!(usage.breakdown.messages_bytes, model_context_cost(&user));
        assert_eq!(usage.breakdown.replay_bytes, replay.model_context_cost());
        assert_eq!(
            usage.breakdown.tools_bytes,
            model_context_cost(&call) - replay.model_context_cost() + model_context_cost(&result)
        );
        assert_eq!(
            usage.breakdown.projected_bytes,
            model_context_cost(&summary)
        );
        assert_eq!(
            usage.used_bytes,
            usage.breakdown.messages_bytes
                + usage.breakdown.tools_bytes
                + usage.breakdown.replay_bytes
                + usage.breakdown.projected_bytes
        );
        call.reasoning = None;
        assert_eq!(model_context_cost(&call), model_context_cost(&history[2]));
    }

    #[test]
    fn persisted_projected_cost_survives_restart_and_invalidates_on_content_change() {
        let source = crate::replay::SourceContextKey::derive(
            crate::model_profile::WireProtocol::OpenAiChatCompletions,
            "connection",
            "model",
            "test",
        );
        let policy = PinnedContextPolicy::new(source, 1, 8192).unwrap();
        let history = vec![ChatMessage::text(
            "id",
            crate::chat::ChatRole::Tool,
            "long native reference",
        )];
        let mut prepared = history.clone();
        prepared[0].text = "a1".into();
        let basis = ContextUsageBasis::observe(&history, &prepared, &policy);
        let restored: ContextUsageBasis =
            serde_json::from_str(&serde_json::to_string(&basis).unwrap()).unwrap();
        assert_eq!(
            restored.usage(&history).unwrap().used_bytes,
            model_context_cost(&prepared[0])
        );
        let mut changed = history.clone();
        changed[0].text = "different native reference".into();
        assert_eq!(
            restored.usage(&changed).unwrap().used_bytes,
            model_context_cost(&changed[0])
        );
    }
}
