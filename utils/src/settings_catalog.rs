//! Authorized settings metadata. Catalog entries never carry actual configuration values.
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SettingAccess {
    Editable,
    ReadOnly,
    Inapplicable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SettingOrigin {
    Default,
    Overridden,
    Required,
    Invalid,
    Deferred,
}

impl SettingOrigin {
    /// Fixed fields have no inherited state. Only a different value is customized.
    pub fn from_difference(changed: bool) -> Self {
        if changed {
            Self::Overridden
        } else {
            Self::Required
        }
    }

    pub fn from_override(present: bool) -> Self {
        if present {
            Self::Overridden
        } else {
            Self::Default
        }
    }
}

/// Compare one catalog path in two serialized instances of the same config type.
/// Sibling fields and document revisions do not affect the result.
pub fn field_origin(
    current: &serde_json::Value,
    defaults: &serde_json::Value,
    path: &str,
) -> SettingOrigin {
    let (mut value, mut default) = (current, defaults);
    for segment in path.split('.') {
        value = &value[segment];
        default = &default[segment];
    }
    SettingOrigin::from_difference(value != default)
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CatalogEntry {
    pub key: String,
    pub group: String,
    pub scope: String,
    pub access: SettingAccess,
    pub applicable_roles: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<SettingOrigin>,
}

#[derive(Debug, Default, Serialize, ToSchema)]
pub struct SettingsCatalog {
    pub entries: Vec<CatalogEntry>,
}

#[derive(Clone, Copy, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CatalogView {
    Customized,
}

#[derive(Deserialize, IntoParams, Default)]
#[into_params(parameter_in = Query)]
pub struct CatalogQuery {
    #[param(inline)]
    pub view: Option<CatalogView>,
}

impl SettingsCatalog {
    pub fn add(
        &mut self,
        scope: &str,
        group: &str,
        key: &str,
        origin: SettingOrigin,
    ) -> &mut CatalogEntry {
        self.entries.push(CatalogEntry {
            key: key.to_owned(),
            group: group.to_owned(),
            scope: scope.to_owned(),
            access: SettingAccess::Editable,
            applicable_roles: Vec::new(),
            origin: Some(origin),
        });
        self.entries.last_mut().expect("entry was just inserted")
    }

    pub fn filtered(mut self, query: &CatalogQuery) -> Self {
        if matches!(query.view, Some(CatalogView::Customized)) {
            self.entries.retain(|entry| {
                entry.access == SettingAccess::Editable
                    && entry.origin == Some(SettingOrigin::Overridden)
            });
        }
        self
    }
}

/// Policy fields shared by OSS and platform administrators. Their editors
/// preserve one revision and one validation transaction per policy.
pub const POLICY_FIELDS: &[(&str, &[&str])] = &[
    (
        "agent-data",
        &[
            "agent_data_policy.memory_idle_ttl_days",
            "agent_data_policy.old_memory_revision_days",
            "agent_data_policy.max_memory_records",
            "agent_data_policy.max_memory_body_bytes",
            "agent_data_policy.max_memory_revisions_per_fact",
            "agent_data_policy.limits.memory.summary_bytes",
            "agent_data_policy.limits.memory.current_summaries",
            "agent_data_policy.limits.memory.current_summary_bytes",
            "agent_data_policy.limits.memory.read_batch",
            "agent_data_policy.history_retention_days",
            "agent_data_policy.max_history_records",
            "agent_data_policy.max_history_body_bytes",
            "agent_data_policy.conversation_title_max_chars",
            "agent_data_policy.max_term_records",
            "agent_data_policy.max_metadata_bytes",
            "agent_data_policy.max_retrieval_document_visits",
            "agent_data_policy.limits.memory.draft_bytes",
            "agent_data_policy.limits.memory.source_refs",
            "agent_data_policy.limits.memory.user_instructions_bytes",
            "agent_data_policy.limits.conversation.question_bytes",
            "agent_data_policy.limits.conversation.page_bytes",
            "agent_data_policy.limits.conversation.citations",
            "agent_data_policy.limits.conversation.citation_bytes",
            "agent_data_policy.limits.conversation.citation_page_answers",
            "agent_data_policy.limits.retrieval.snippet_bytes",
            "agent_data_policy.limits.retrieval.query_groups",
            "agent_data_policy.limits.retrieval.query_chars",
            "agent_data_policy.limits.retrieval.relevance_hits",
            "agent_data_policy.limits.retrieval.time_hits",
            "agent_data_policy.limits.retrieval.read_messages",
            "agent_data_policy.limits.retrieval.search_window_days",
            "agent_data_policy.limits.retrieval.max_search_conversations",
            "agent_data_policy.limits.retrieval.query_candidates",
            "agent_data_policy.limits.retrieval.relevance_roots",
            "agent_data_policy.limits.retrieval.fragments_per_root",
            "agent_data_policy.limits.retrieval.owner_scan_documents",
            "agent_data_policy.limits.retrieval.history_keyword_scan_ms",
            "agent_data_policy.limits.retrieval.memory_keyword_scan_ms",
            "agent_data_policy.limits.retrieval.history_time_scan_ms",
            "agent_data_policy.limits.retrieval.current_memory_selection_ms",
            "agent_data_policy.limits.retrieval.owner_scan_ms",
            "agent_data_policy.limits.retrieval.episode.relevance_calls",
            "agent_data_policy.limits.retrieval.episode.time_pages",
            "agent_data_policy.limits.retrieval.episode.read_calls",
            "agent_data_policy.limits.retrieval.episode.read_bytes",
            "agent_data_policy.limits.retrieval.episode.response_bytes",
            "agent_data_policy.limits.retrieval.episode.query_devices",
            "agent_data_policy.limits.retrieval.episode.query_cursors",
            "agent_data_policy.limits.retrieval.episode.query_state_bytes",
            "agent_data_policy.limits.retrieval.episode.query_seen_sources",
            "agent_data_policy.limits.retrieval.episode.query_delivered_calls",
            "agent_data_policy.limits.retrieval.episode.query_ttl_ms",
            "agent_data_policy.limits.retrieval.episode.unused_projection_ttl_ms",
            "agent_data_policy.limits.processing.status_coverage",
            "agent_data_policy.limits.processing.native_status_rows",
            "agent_data_policy.limits.processing.native_status_items",
            "agent_data_policy.limits.processing.native_status_model_items",
            "agent_data_policy.limits.processing.native_status_source_refs",
            "agent_data_policy.limits.processing.output_gc_interval_ms",
            "agent_data_policy.limits.processing.output_gc_actor_batch_size",
            "agent_data_policy.limits.processing.output_gc_batch_size",
            "agent_data_policy.limits.processing.native_retention_page_size",
            "agent_data_policy.limits.processing.history_capture_batch_size",
            "agent_data_policy.limits.processing.history_scan_page_size",
            "agent_data_policy.limits.processing.current_memory_page_size",
        ],
    ),
    (
        "model-metrics",
        &[
            "model_metrics.enabled",
            "model_metrics.detail_days",
            "model_metrics.five_minute_days",
            "model_metrics.hourly_days",
            "model_metrics.mutable_days",
            "model_metrics.detail_row_budget",
            "model_metrics.event_row_budget",
            "model_metrics.compact_row_budget",
            "model_metrics.rollup_row_budget",
            "model_metrics.series_per_bucket",
            "model_metrics.storage_budget_bytes",
        ],
    ),
    (
        "context",
        &[
            "context_management.summary_max_output_tokens",
            "context_management.compression_history_target_percent",
            "context_management.compression_trigger_percent",
        ],
    ),
    (
        "schedule",
        &[
            "schedule_budget_policy.maximum.max_runs_per_utc_day",
            "schedule_budget_policy.maximum.max_calls_per_run",
            "schedule_budget_policy.maximum.max_model_tokens_per_run",
            "schedule_budget_policy.maximum.max_runtime_seconds",
        ],
    ),
    (
        "subagent",
        &[
            "subagent_policy.limits.max_subagents_per_root",
            "subagent_policy.limits.activation_model_calls",
            "subagent_policy.limits.activation_tool_calls",
        ],
    ),
    (
        "goal",
        &[
            "goal_budget_policy.limits.active_time_ms",
            "goal_budget_policy.limits.deadline_ms",
            "goal_budget_policy.limits.model_tokens",
            "goal_budget_policy.limits.model_calls",
            "goal_budget_policy.limits.tool_calls",
            "goal_budget_policy.limits.slices",
            "goal_budget_policy.limits.stalled_slices",
            "goal_budget_policy.device_unavailable_max_ms",
            "goal_budget_policy.owner_question_timeout_ms",
        ],
    ),
    ("research", &["web_research_policy.max_fetch_bytes"]),
    ("search", &["web_search.provider"]),
    ("issues", &["issue_connections.connections"]),
    (
        "skills",
        &[
            "agent_bundled_skills.disabled",
            "agent_skill_settings.enable_remote_skill_fetch",
        ],
    ),
    (
        "automation",
        &[
            "automation_policy.auto_trigger_enabled",
            "automation_policy.max_auto_turns_per_chain",
        ],
    ),
    ("redaction", &["redaction.rules"]),
];

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn customized_compares_individual_fields_and_retains_explicit_choices() {
        let current = json!({"limits":{"days":0,"enabled":false},"revision":2});
        let defaults = json!({"limits":{"days":1,"enabled":false},"revision":1});
        let mut catalog = SettingsCatalog::default();
        for path in ["limits.days", "limits.enabled", "limits.optional"] {
            catalog.add(
                "local",
                "test",
                path,
                field_origin(&current, &defaults, path),
            );
        }
        catalog.add(
            "local",
            "test",
            "explicit",
            SettingOrigin::from_override(true),
        );
        catalog.add(
            "local",
            "test",
            "inherited",
            SettingOrigin::from_override(false),
        );
        for access in [SettingAccess::ReadOnly, SettingAccess::Inapplicable] {
            catalog
                .add("local", "test", "status", SettingOrigin::Overridden)
                .access = access;
        }
        let only = catalog.filtered(&CatalogQuery {
            view: Some(CatalogView::Customized),
        });
        assert_eq!(
            only.entries
                .iter()
                .map(|e| e.key.as_str())
                .collect::<Vec<_>>(),
            ["limits.days", "explicit"]
        );
    }
}
