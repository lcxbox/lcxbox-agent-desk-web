//! Bounded progressive disclosure for first-party Provider capabilities.
//!
//! The durable state stores stable tool names only. Descriptors are projected
//! from the current registry and readiness immediately before a model request;
//! loading a name never grants authority or makes an unavailable tool callable.

use std::collections::{BTreeMap, BTreeSet};

#[cfg(test)]
use desk_agent_protocol::Capability;
use desk_agent_protocol::{AgentError, AgentErrorKind};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    capability_availability::CapabilityAvailability,
    chat::{ToolCall, ToolSpec},
    provider_registry::ProviderRegistry,
    registry::{RegisteredTool, ToolEffect},
};

pub const CAPABILITY_DISCLOSURE_SCHEMA_VERSION: u16 = 1;
pub const LOAD_CAPABILITY_DETAILS_TOOL_NAME: &str = "describe_tools";
/// The current 47-name inventory serializes below 2 KiB. Leave bounded growth
/// room while making registry growth fail loudly rather than silently hiding a
/// capability.
pub const MAX_CAPABILITY_INDEX_BYTES: usize = 8 * 1024;
pub const MAX_LOADED_CAPABILITY_DETAIL_TOKENS: usize = 8 * 1024;
pub const MAX_ADVERTISED_PROVIDER_TOOL_TOKENS: usize = 32 * 1024;
pub const DETAIL_CONTEXT_RATIO_DENOMINATOR: usize = 4;
pub const PROACTIVE_ADVERTISED_CONTEXT_RATIO_DENOMINATOR: usize = 8;

/// Lightweight read-only Provider tools kept proactively advertised in tier 5
/// so heavy or diagnostic tools stay in the index and load via `describe_tools`.
const CORE_PROACTIVE_READ_TOOLS: &[&str] =
    &["inspect_files", "search_text_files", "read_text_file"];

pub fn is_core_proactive_tool(name: &str) -> bool {
    CORE_PROACTIVE_READ_TOOLS.contains(&name)
}

/// Built-in conversation tools deferred behind `describe_tools` on cold turns
/// when capability discovery is available, while remaining directly offered on
/// active workflows (planning, active delegation, self-managed schedule).
pub fn is_deferrable_builtin_tool(name: &str) -> bool {
    matches!(
        name,
        crate::schedule::proposal::REQUEST_SCHEDULE
            | crate::schedule::management_tools::LIST
            | crate::schedule::management_tools::CANCEL
            | crate::skills::authoring::PROPOSE_TOOL
            | crate::skills::authoring::REMOVE_TOOL
            | crate::subagent::tools::CREATE
            | crate::subagent::tools::UPDATE
            | crate::subagent::tools::LIST
            | crate::subagent::tools::ASSIGN
            | crate::subagent::tools::LIST_TASKS
            | crate::subagent::tools::CANCEL_TASK
            | crate::subagent::tools::MESSAGE_SUBAGENT
            | crate::subagent::tools::WAIT_UPDATES
            | crate::goal_tools::REQUEST_GOAL_TOOL_NAME
    ) || crate::ai_agent::data_tools::is_data_tool(name)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityDisclosureState {
    pub schema_version: u16,
    pub focus_input_revision: u64,
    pub loaded_tool_names: Vec<String>,
    pub updated_input_revision: u64,
    #[serde(default)]
    pub advertised_tool_names: Vec<String>,
    #[serde(default)]
    pub definition_revision: u64,
    #[serde(default)]
    pub definition_fingerprint: String,
    #[serde(default)]
    pub event_sequence: u64,
    #[serde(default)]
    pub recent_events: BTreeMap<String, u64>,
    /// Successful model ingress in this checkpoint interval, independent of ranking.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub used_tool_names: BTreeSet<String>,
    /// Frozen subset of the issuing batch's unadvertised calls.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub recovered_call_ids: BTreeSet<String>,
}

impl Default for CapabilityDisclosureState {
    fn default() -> Self {
        Self {
            schema_version: CAPABILITY_DISCLOSURE_SCHEMA_VERSION,
            focus_input_revision: 0,
            loaded_tool_names: Vec::new(),
            updated_input_revision: 0,
            advertised_tool_names: Vec::new(),
            definition_revision: 0,
            definition_fingerprint: String::new(),
            event_sequence: 0,
            recent_events: BTreeMap::new(),
            used_tool_names: BTreeSet::new(),
            recovered_call_ids: BTreeSet::new(),
        }
    }
}

#[derive(Debug)]
pub struct DefinitionSelection {
    pub advertised: Vec<String>,
    pub budget_omitted: BTreeSet<String>,
}

impl CapabilityDisclosureState {
    pub(crate) fn record_model_use(&mut self, name: &str, provider: bool) {
        if provider || is_deferrable_builtin_tool(name) {
            self.used_tool_names.insert(name.to_owned());
        }
    }

    pub fn record_use(&mut self, names: &[String]) {
        self.event_sequence = self.event_sequence.saturating_add(1);
        for name in names {
            self.recent_events.insert(name.clone(), self.event_sequence);
        }
    }

    /// Preserve prior definitions without preserving their former authority.
    ///
    /// Only `required` (and loaded tools when `pin_loaded`) must fit; every
    /// other offered tool is ranked and defined while the byte budget lasts:
    /// loaded tools on a step that does not pin them, then `authorized` tools,
    /// recently used ones, previously advertised ones and the rest of
    /// `callable`. A tool left out stays in the capability index and can be
    /// loaded by name.
    #[allow(clippy::too_many_arguments)]
    pub fn select_definitions(
        &mut self,
        available: &[RegisteredTool],
        required: &[String],
        callable: &[String],
        authorized: &[String],
        extra_recent_names: &[&str],
        pin_loaded: bool,
        max_context_tokens: usize,
    ) -> Result<DefinitionSelection, CapabilityDisclosureError> {
        use sha2::{Digest, Sha256};
        let mut schemas = available.iter().map(|tool| &tool.spec).collect::<Vec<_>>();
        schemas.sort_by_key(|spec| &spec.name);
        let fingerprint = format!(
            "{:x}",
            Sha256::digest(
                serde_json::to_vec(&(schemas, max_context_tokens))
                    .expect("tool definitions serialize")
            )
        );
        let mut pins = required.to_vec();
        if pin_loaded {
            pins.extend(self.loaded_tool_names.iter().cloned());
        }
        pins.sort();
        pins.dedup();
        let named =
            |names: &[String], tool: &RegisteredTool| names.iter().any(|name| name == tool.name());
        let tier = |tool: &RegisteredTool| {
            if named(&pins, tool) {
                0
            } else if named(&self.loaded_tool_names, tool) {
                1
            } else if named(authorized, tool) {
                2
            } else if self.recent_events.contains_key(tool.name()) {
                3
            } else if named(&self.advertised_tool_names, tool) {
                4
            } else {
                5
            }
        };
        let mut candidates = available
            .iter()
            .filter(|tool| {
                named(&pins, tool)
                    || named(&self.loaded_tool_names, tool)
                    || named(&self.advertised_tool_names, tool)
                    || named(authorized, tool)
                    || self.recent_events.contains_key(tool.name())
                    || (named(callable, tool) && is_core_proactive_tool(tool.name()))
            })
            .collect::<Vec<_>>();
        candidates.sort_by_key(|tool| {
            (
                tier(tool),
                std::cmp::Reverse(self.recent_events.get(tool.name()).copied().unwrap_or(0)),
                tool.name(),
            )
        });
        let pin_maximum = MAX_ADVERTISED_PROVIDER_TOOL_TOKENS
            .min(max_context_tokens / DETAIL_CONTEXT_RATIO_DENOMINATOR);
        let proactive_maximum = MAX_ADVERTISED_PROVIDER_TOOL_TOKENS
            .min(max_context_tokens / PROACTIVE_ADVERTISED_CONTEXT_RATIO_DENOMINATOR);
        let mut selected = candidates
            .iter()
            .filter(|tool| pins.iter().any(|name| name == tool.name()))
            .copied()
            .collect::<Vec<_>>();
        let mut budget = AdvertisedTokens::measure(selected.iter().copied(), pin_maximum)?;
        let mut budget_omitted = BTreeSet::new();
        for tool in candidates {
            if named(&pins, tool) {
                continue;
            }
            if budget.tokens() <= proactive_maximum && budget.add(tool, proactive_maximum).is_ok() {
                selected.push(tool);
            } else {
                budget_omitted.insert(tool.name().to_owned());
            }
        }
        let mut names = selected
            .iter()
            .map(|tool| tool.name().to_string())
            .collect::<Vec<_>>();
        names.sort();
        names.dedup();
        if fingerprint != self.definition_fingerprint {
            self.definition_fingerprint = fingerprint;
            self.definition_revision = self.definition_revision.saturating_add(1);
        }
        if names != self.advertised_tool_names {
            self.definition_revision = self.definition_revision.saturating_add(1);
            self.advertised_tool_names = names.clone();
        }
        self.recent_events.retain(|name, _| {
            available.iter().any(|tool| tool.name() == name)
                || extra_recent_names.contains(&name.as_str())
        });
        Ok(DefinitionSelection {
            advertised: names,
            budget_omitted,
        })
    }

    pub fn reset_for_input(&mut self, input_revision: u64) {
        self.loaded_tool_names.clear();
        self.schema_version = CAPABILITY_DISCLOSURE_SCHEMA_VERSION;
        self.focus_input_revision = input_revision;
        self.updated_input_revision = input_revision;
    }

    /// Retains current-focus loaded tools and the most recent `keep_recent`
    /// usage history entries while clearing stale cross-turn advertised names
    /// when a context checkpoint is committed.
    pub fn compact_working_set(&mut self, keep_recent: usize) {
        self.used_tool_names.clear();
        self.recovered_call_ids.clear();
        if !self.advertised_tool_names.is_empty() {
            self.advertised_tool_names.clear();
            self.definition_revision = self.definition_revision.saturating_add(1);
        }
        if self.recent_events.len() > keep_recent {
            let mut entries = self
                .recent_events
                .iter()
                .map(|(name, seq)| (*seq, name.clone()))
                .collect::<Vec<_>>();
            entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            entries.truncate(keep_recent);
            self.recent_events = entries.into_iter().map(|(seq, name)| (name, seq)).collect();
        }
    }

    pub fn validate(&self, session_input_revision: u64) -> Result<(), &'static str> {
        if self.schema_version != CAPABILITY_DISCLOSURE_SCHEMA_VERSION {
            return Err("unsupported capability disclosure schema version");
        }
        if self.focus_input_revision > session_input_revision
            || self.updated_input_revision > session_input_revision
        {
            return Err("capability disclosure is ahead of input revision");
        }
        let mut names = self.loaded_tool_names.clone();
        names.sort();
        names.dedup();
        if names != self.loaded_tool_names || names.iter().any(|name| name.trim().is_empty()) {
            return Err("capability disclosure names are not canonical");
        }
        let mut advertised = self.advertised_tool_names.clone();
        advertised.sort();
        advertised.dedup();
        if self
            .used_tool_names
            .iter()
            .chain(&self.recovered_call_ids)
            .any(|name| name.trim().is_empty())
            || advertised != self.advertised_tool_names
            || advertised.iter().any(|name| name.is_empty())
            || self
                .recent_events
                .values()
                .any(|sequence| *sequence > self.event_sequence)
        {
            return Err("invalid advertised definition state");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityDisclosureProjection {
    pub index_prompt: String,
    pub detail_prompt: String,
    pub active_working_set: Vec<String>,
    pub index_utf8_bytes: usize,
    pub detail_utf8_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapabilityDisclosureError {
    IndexTooLarge { actual: usize, maximum: usize },
    DetailTooLarge { actual: usize, maximum: usize },
    AdvertisedToolsTooLarge { actual: usize, maximum: usize },
    InvalidLoad(String),
    UnknownOrOutOfSurface(String),
}

fn invalid(error: CapabilityDisclosureError) -> AgentError {
    let message = match error {
        CapabilityDisclosureError::IndexTooLarge { actual, maximum } => {
            format!("capability name index is too large ({actual} > {maximum} bytes)")
        }
        CapabilityDisclosureError::DetailTooLarge { actual, maximum } => {
            format!("capability detail selection is too large ({actual} > {maximum} bytes)")
        }
        CapabilityDisclosureError::AdvertisedToolsTooLarge { actual, maximum } => {
            format!("advertised Provider tools are too large ({actual} > {maximum} bytes)")
        }
        CapabilityDisclosureError::InvalidLoad(reason) => format!(
            "Invalid discovery input: {reason}. Required: tool_names, a non-empty array of exact tool names from the capability index. No permission or focus was changed."
        ),
        CapabilityDisclosureError::UnknownOrOutOfSurface(name) => {
            if name == crate::command_confirmation::COMMAND_TOOL {
                format!(
                    "`{name}` is offered directly for the selected devices whenever a command can be requested in this turn. It does not need capability loading: call it directly with the parameters in its definition when present in the current tool list. Absence means no selected device can run a command in this phase. No working set or permission was changed; no approval card was created."
                )
            } else if is_deferrable_builtin_tool(&name) {
                format!(
                    "`{name}` is a built-in conversation tool that is not available in this session or phase. Remove it from tool_names and retry only with names listed in the capability index. No working set or permission was changed; no approval card was created."
                )
            } else if crate::model_input::is_built_in_tool(&name) {
                format!(
                    "`{name}` is a built-in conversation tool, not a lazily-loaded capability. It does not need capability loading. Use its definition directly when present in the current tool list. Absence means it is not exposed in this phase, not that the product lacks this feature. Remove ALL directly offered built-in tools from tool_names and retry only with names listed in the capability index. No working set or permission was changed; no approval card was created."
                )
            } else {
                format!(
                    "unknown or unavailable capability name `{name}`; use only exact names listed in the capability index. No working set was changed."
                )
            }
        }
    };
    AgentError {
        kind: AgentErrorKind::InvalidInput,
        message,
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

fn current_names(inventory: &[CapabilityAvailability]) -> BTreeSet<&str> {
    inventory
        .iter()
        .map(|item| item.tool_name.as_str())
        .collect()
}

fn canonical_names(
    names: impl IntoIterator<Item = impl AsRef<str>>,
    registry: &ProviderRegistry,
    inventory: &[CapabilityAvailability],
    deferred_builtin_tools: &[RegisteredTool],
) -> Result<Vec<String>, CapabilityDisclosureError> {
    let current = current_names(inventory);
    let deferred = names_of(deferred_builtin_tools);
    let mut canonical = names
        .into_iter()
        .map(|name| name.as_ref().to_string())
        .collect::<Vec<_>>();
    canonical.sort();
    canonical.dedup();
    if let Some(name) = canonical.iter().find(|name| {
        !deferred.contains(name.as_str())
            && (!current.contains(name.as_str()) || registry.capability_for_tool(name).is_none())
    }) {
        return Err(CapabilityDisclosureError::UnknownOrOutOfSurface(
            name.clone(),
        ));
    }
    Ok(canonical)
}

fn names_of(tools: &[RegisteredTool]) -> BTreeSet<&str> {
    tools.iter().map(|tool| tool.name()).collect()
}

/// Build a stable current-surface index of names and operational prerequisites. Free-form Provider/edge
/// diagnostic text is never included; unavailable reasons are closed enums.
pub fn capability_name_index_prompt(
    registry: &ProviderRegistry,
    inventory: &[CapabilityAvailability],
    callable_tools: &[RegisteredTool],
    permission_candidates: &[RegisteredTool],
    deferred_builtin_tools: &[RegisteredTool],
    advertised_tool_names: &BTreeSet<&str>,
) -> Result<String, CapabilityDisclosureError> {
    render_index(
        registry,
        inventory,
        callable_tools,
        permission_candidates,
        deferred_builtin_tools,
        advertised_tool_names,
        false,
    )
}

fn render_index(
    registry: &ProviderRegistry,
    inventory: &[CapabilityAvailability],
    callable_tools: &[RegisteredTool],
    permission_candidates: &[RegisteredTool],
    deferred_builtin_tools: &[RegisteredTool],
    advertised_tool_names: &BTreeSet<&str>,
    search: bool,
) -> Result<String, CapabilityDisclosureError> {
    let callable = names_of(callable_tools);
    let requestable = names_of(permission_candidates);
    let mut callable_when_loaded_now = Vec::new();
    let mut missing_prerequisites = Vec::new();
    let mut unavailable_now = Vec::new();
    let mut advertised_state = BTreeMap::new();
    let mut blocked = BTreeMap::<&str, Vec<&str>>::new();

    for provider in registry.providers() {
        for capability in &provider.capabilities {
            let name = capability.tool_spec.name.as_str();
            let Some(availability) = inventory.iter().find(|item| item.tool_name == name) else {
                continue;
            };
            use desk_agent_protocol::capability_provider::CapabilityBlockedReason as Reason;
            let prerequisite = match availability.reason {
                Some(Reason::Disabled | Reason::LocalCeiling) => Some("policy_disabled"),
                Some(Reason::AdapterUnavailable) => Some("adapter_unavailable"),
                Some(Reason::SupportedInstallationMissing) => {
                    Some("supported_installation_missing")
                }
                Some(Reason::ApplicationNotRunning) => Some("application_not_running"),
                Some(Reason::AdapterMismatch) => Some("adapter_mismatch"),
                Some(Reason::PermissionMissing) => Some("system_permission_missing"),
                Some(Reason::NoActiveDocument) => Some("no_active_document"),
                Some(Reason::BrowserDisconnected) => Some("browser_disconnected"),
                Some(Reason::EdgeDisconnected) => Some("no_current_report"),
                _ => None,
            };
            if advertised_tool_names.contains(name) {
                advertised_state.insert(
                    name,
                    if !availability.callable() {
                        prerequisite.unwrap_or("capability_not_ready")
                    } else if callable.contains(name) || requestable.contains(name) {
                        "ready"
                    } else {
                        "not_eligible_in_current_state"
                    },
                );
                continue;
            }
            if !availability.callable() {
                if let Some(reason) = prerequisite {
                    blocked.entry(reason).or_default().push(name);
                }
                unavailable_now.push(name);
            } else if callable.contains(name) || requestable.contains(name) {
                callable_when_loaded_now.push(name);
            } else {
                missing_prerequisites.push(name);
            }
        }
    }
    callable_when_loaded_now.sort_unstable();
    missing_prerequisites.sort_unstable();
    unavailable_now.sort_unstable();
    let mut session_tools_when_loaded_now = deferred_builtin_tools
        .iter()
        .map(|tool| tool.name())
        .filter(|name| !advertised_tool_names.contains(name))
        .collect::<Vec<_>>();
    session_tools_when_loaded_now.sort_unstable();
    session_tools_when_loaded_now.dedup();
    let example = callable_when_loaded_now
        .first()
        .or_else(|| session_tools_when_loaded_now.first())
        .copied();
    let mut index = json!({
        "advertised_state": advertised_state,
        "callable_when_loaded_now": callable_when_loaded_now,
        "missing_prerequisites": missing_prerequisites,
        "unavailable_now": unavailable_now,
    });
    if !blocked.is_empty() {
        if blocked.len() == 1 && blocked.values().next().unwrap().len() == unavailable_now.len() {
            index["unavailable_reason"] = json!(blocked.keys().next().unwrap());
        } else {
            for names in blocked.values_mut() {
                names.sort_unstable();
            }
            index["prerequisites"] = json!(blocked);
        }
    }
    if !session_tools_when_loaded_now.is_empty() {
        index["session_tools_when_loaded_now"] = json!(session_tools_when_loaded_now);
    }
    if advertised_tool_names.contains(LOAD_CAPABILITY_DETAILS_TOOL_NAME)
        && let Some(name) = example
    {
        index[if search {
            "tool_search_example"
        } else {
            "describe_tools_example"
        }] = json!({"tool_names": [name]});
    }
    let loading = if advertised_tool_names.contains(LOAD_CAPABILITY_DETAILS_TOOL_NAME) {
        if search {
            " For missing definitions, batch exact names in tool_search once; use them next request."
        } else {
            " For missing definitions, batch exact names in describe_tools once; use them next request."
        }
    } else {
        ""
    };
    let prompt = format!(
        "Use current definitions directly.{loading} Check device prerequisites. Loading grants nothing. Follow the actual result; never repeat refusals or uncertain writes.\n<capability_index>{}</capability_index>",
        serde_json::to_string(&index).expect("name index is serializable")
    );
    if prompt.len() > MAX_CAPABILITY_INDEX_BYTES {
        return Err(CapabilityDisclosureError::IndexTooLarge {
            actual: prompt.len(),
            maximum: MAX_CAPABILITY_INDEX_BYTES,
        });
    }
    Ok(prompt)
}

fn detail_entries(
    registry: &ProviderRegistry,
    inventory: &[CapabilityAvailability],
    callable_tools: &[RegisteredTool],
    permission_candidates: &[RegisteredTool],
    advertised_tool_names: &BTreeSet<&str>,
    loaded_names: &[String],
) -> Vec<serde_json::Value> {
    let callable = names_of(callable_tools);
    let requestable = names_of(permission_candidates);
    loaded_names
        .iter()
        .filter_map(|name| {
            let capability = registry.capability_for_tool(name)?;
            let availability = inventory.iter().find(|item| item.tool_name == *name)?;
            if advertised_tool_names.contains(name.as_str()) {
                return None;
            }
            if availability.callable()
                && (callable.contains(name.as_str()) || requestable.contains(name.as_str()))
            {
                let candidate = callable_tools
                    .iter()
                    .chain(permission_candidates)
                    .find(|tool| tool.name() == name)?;
                let mut model_spec = candidate.spec.clone();
                crate::ui_model_ids::project_advertised_tool(&mut model_spec);
                return Some(json!({
                    "tool_name": name,
                    "state": "definition_requested",
                    "effect": capability.wire.effect,
                    "description": model_spec.description,
                    "input_schema": model_spec.parameters_schema,
                    "limits": capability.wire.limits,
                    "supports_progress": capability.wire.supports_progress,
                    "supports_cancel": capability.wire.supports_cancel,
                }));
            }
            if availability.callable() {
                Some(json!({"tool_name": name, "state": "missing_prerequisites"}))
            } else {
                Some(json!({
                    "tool_name": name,
                    "state": "unavailable",
                    "blocked_reason_code": availability.reason,
                }))
            }
        })
        .collect()
}

fn detail_budget(max_context_tokens: usize) -> usize {
    MAX_LOADED_CAPABILITY_DETAIL_TOKENS.min(max_context_tokens / DETAIL_CONTEXT_RATIO_DENOMINATOR)
}

/// Exact token estimate of the projected JSON array. Trial admission never
/// clones or allocates a serialized buffer for the accepted prefix, and a
/// rejected candidate leaves the byte counts intact.
struct AdvertisedTokens(crate::token_estimate::TokenCountWriter);

impl AdvertisedTokens {
    fn tokens(&self) -> usize {
        self.0.finish()
    }

    fn measure<'a>(
        tools: impl IntoIterator<Item = &'a RegisteredTool>,
        maximum: usize,
    ) -> Result<Self, CapabilityDisclosureError> {
        let counts = crate::token_estimate::TokenCountWriter {
            ascii_bytes: 2, // `[]`
            ..Default::default()
        };
        let mut total = Self(counts);
        for tool in tools {
            total.add(tool, maximum)?;
        }
        let actual = total.tokens();
        if actual > maximum {
            return Err(CapabilityDisclosureError::AdvertisedToolsTooLarge { actual, maximum });
        }
        Ok(total)
    }

    fn add(
        &mut self,
        tool: &RegisteredTool,
        maximum: usize,
    ) -> Result<(), CapabilityDisclosureError> {
        let mut spec = tool.spec.clone();
        crate::ui_model_ids::project_advertised_tool(&mut spec);
        let mut next = self.0;
        if next.ascii_bytes > 2 || next.non_ascii_bytes > 0 {
            next.ascii_bytes = next.ascii_bytes.saturating_add(1);
        }
        serde_json::to_writer(&mut next, &spec).map_err(|_| {
            CapabilityDisclosureError::AdvertisedToolsTooLarge {
                actual: usize::MAX,
                maximum,
            }
        })?;
        let actual = next.finish();
        if actual > maximum {
            return Err(CapabilityDisclosureError::AdvertisedToolsTooLarge { actual, maximum });
        }
        self.0 = next;
        Ok(())
    }
}

/// Required continuation tools cannot be evicted. Explicit focus precedes
/// optional grants; remaining names are deterministic across runtime nodes.
pub fn select_advertised_tools(
    tools: &[RegisteredTool],
    focus: &[String],
    required: &[String],
    max_context_tokens: usize,
) -> Result<Vec<String>, CapabilityDisclosureError> {
    select_advertised_tools_with_extra(tools, focus, required, &[], max_context_tokens)
}

fn select_advertised_tools_with_extra(
    tools: &[RegisteredTool],
    focus: &[String],
    required: &[String],
    extra_pinned: &[&RegisteredTool],
    max_context_tokens: usize,
) -> Result<Vec<String>, CapabilityDisclosureError> {
    let maximum = MAX_ADVERTISED_PROVIDER_TOOL_TOKENS
        .min(max_context_tokens / DETAIL_CONTEXT_RATIO_DENOMINATOR);
    let mut selected = tools
        .iter()
        .filter(|t| required.iter().any(|n| n == t.name()))
        .collect::<Vec<_>>();
    let mut budget = AdvertisedTokens::measure(
        selected.iter().copied().chain(extra_pinned.iter().copied()),
        maximum,
    )?;
    let mut optional = tools
        .iter()
        .filter(|t| !required.iter().any(|n| n == t.name()))
        .collect::<Vec<_>>();
    optional.sort_by_key(|t| (!focus.iter().any(|n| n == t.name()), t.name()));
    for tool in optional {
        match budget.add(tool, maximum) {
            Ok(()) => selected.push(tool),
            Err(error) if focus.iter().any(|n| n == tool.name()) => return Err(error),
            Err(_) => {}
        }
    }
    let mut names = selected
        .iter()
        .map(|t| t.name().to_string())
        .collect::<Vec<_>>();
    names.sort();
    names.dedup();
    Ok(names)
}

/// Project one model step from authorized candidates and current detail focus.
#[allow(clippy::too_many_arguments)]
pub fn project_capability_disclosure(
    registry: &ProviderRegistry,
    inventory: &[CapabilityAvailability],
    callable_tools: &[RegisteredTool],
    permission_candidates: &[RegisteredTool],
    deferred_builtin_tools: &[RegisteredTool],
    required_pins: &[String],
    state: &CapabilityDisclosureState,
    max_context_tokens: usize,
) -> Result<CapabilityDisclosureProjection, CapabilityDisclosureError> {
    project_loaded_candidate(
        registry,
        inventory,
        callable_tools,
        permission_candidates,
        deferred_builtin_tools,
        required_pins,
        state,
        max_context_tokens,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn project_loaded_candidate(
    registry: &ProviderRegistry,
    inventory: &[CapabilityAvailability],
    callable_tools: &[RegisteredTool],
    permission_candidates: &[RegisteredTool],
    deferred_builtin_tools: &[RegisteredTool],
    required_pins: &[String],
    state: &CapabilityDisclosureState,
    max_context_tokens: usize,
    entry: Option<bool>,
) -> Result<CapabilityDisclosureProjection, CapabilityDisclosureError> {
    let loaded = canonical_names(
        state.loaded_tool_names.iter(),
        registry,
        inventory,
        deferred_builtin_tools,
    )?;
    let pins = canonical_names(
        required_pins.iter(),
        registry,
        inventory,
        deferred_builtin_tools,
    )?;
    let loaded_or_pinned_builtins = deferred_builtin_tools
        .iter()
        .filter(|tool| {
            loaded.iter().any(|name| name == tool.name())
                || pins.iter().any(|name| name == tool.name())
        })
        .collect::<Vec<_>>();
    let active_working_set = select_advertised_tools_with_extra(
        callable_tools,
        &loaded,
        &pins,
        &loaded_or_pinned_builtins,
        max_context_tokens,
    )?;
    let mut advertised: BTreeSet<_> = active_working_set.iter().map(String::as_str).collect();
    if entry.is_some() {
        advertised.insert(LOAD_CAPABILITY_DETAILS_TOOL_NAME);
        advertised.extend(loaded_or_pinned_builtins.iter().map(|tool| tool.name()));
    }
    project_advertised(
        registry,
        inventory,
        callable_tools,
        permission_candidates,
        deferred_builtin_tools,
        state,
        &advertised,
        max_context_tokens,
        entry.unwrap_or(false),
    )
}

/// Use the actual request set after required pins and builtins were selected.
#[allow(clippy::too_many_arguments)]
pub(crate) fn project_advertised(
    registry: &ProviderRegistry,
    inventory: &[CapabilityAvailability],
    callable_tools: &[RegisteredTool],
    permission_candidates: &[RegisteredTool],
    deferred_builtin_tools: &[RegisteredTool],
    state: &CapabilityDisclosureState,
    advertised: &BTreeSet<&str>,
    max_context_tokens: usize,
    search: bool,
) -> Result<CapabilityDisclosureProjection, CapabilityDisclosureError> {
    let loaded = canonical_names(
        state.loaded_tool_names.iter(),
        registry,
        inventory,
        deferred_builtin_tools,
    )?;
    let active_working_set = advertised.iter().map(|name| (*name).to_owned()).collect();
    let index_prompt = render_index(
        registry,
        inventory,
        callable_tools,
        permission_candidates,
        deferred_builtin_tools,
        advertised,
        search,
    )?;
    let details = detail_entries(
        registry,
        inventory,
        callable_tools,
        permission_candidates,
        advertised,
        &loaded,
    );
    let detail_prompt = if details.is_empty() {
        String::new()
    } else {
        format!(
            "<loaded_capability_details>{}</loaded_capability_details>",
            serde_json::to_string(&details).expect("capability details are serializable")
        )
    };
    let maximum = detail_budget(max_context_tokens);
    let detail_tokens = crate::token_estimate::estimate_text_tokens(&detail_prompt);
    if detail_tokens > maximum {
        return Err(CapabilityDisclosureError::DetailTooLarge {
            actual: detail_tokens,
            maximum,
        });
    }
    Ok(CapabilityDisclosureProjection {
        index_utf8_bytes: index_prompt.len(),
        detail_utf8_bytes: detail_prompt.len(),
        index_prompt,
        detail_prompt,
        active_working_set,
    })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LoadCapabilityDetailsInput {
    tool_names: Vec<String>,
    #[serde(default)]
    replace: bool,
}

pub fn capability_discovery_tool_registry() -> Vec<RegisteredTool> {
    vec![RegisteredTool {
        spec: ToolSpec {
            name: LOAD_CAPABILITY_DETAILS_TOOL_NAME.into(),
            description: "Get missing parameter details for exact tool_names from the capability index (Provider capabilities and on-demand session tools), or focus a callable tool whose definition was omitted. Core read-only, granted, and recently used tools are provided automatically while the byte budget lasts. Specify the tools needed now; definitions are added to the current bounded working set. When its byte budget is exhausted, use replace=true to replace the set with only the names needed next; a failed load leaves it unchanged. This reveals details on the next model step, grants no permission, creates no approval card and executes nothing.".into(),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "tool_names": {
                        "type": "array",
                        "minItems": 1,
                        "items": {"type": "string", "maxLength": 128}
                    },
                    "replace": {"type": "boolean", "default": false,
                        "description": "Replace the loaded working set with tool_names; otherwise keep earlier loaded details. Does not change permissions."}
                },
                "required": ["tool_names"],
                "additionalProperties": false
            }),
        },
        required_device_capability: None,
        effect: ToolEffect::CapabilityDiscovery,
    }]
}

pub struct CapabilityLoadContext<'a> {
    pub registry: &'a ProviderRegistry,
    pub inventory: &'a [CapabilityAvailability],
    pub max_context_tokens: usize,
    pub callable_tools: &'a [RegisteredTool],
    pub permission_candidates: &'a [RegisteredTool],
    pub deferred_builtin_tools: &'a [RegisteredTool],
}

fn load_error(
    error: CapabilityDisclosureError,
    state: &CapabilityDisclosureState,
    input_revision: u64,
) -> AgentError {
    let capacity_error = matches!(
        error,
        CapabilityDisclosureError::DetailTooLarge { .. }
            | CapabilityDisclosureError::AdvertisedToolsTooLarge { .. }
    );
    let mut result = invalid(error);
    if capacity_error {
        let current = if state.focus_input_revision == input_revision {
            state.loaded_tool_names.as_slice()
        } else {
            &[]
        };
        let recovery = json!({
            "current_loaded_tools": current,
            "current_count": current.len(),
            "working_set_changed": false,
            "recovery": "The requested details exceed the byte budget. Request only the tools needed for the next step; earlier details are retained. Use replace=true with only the tools needed next to explicitly replace the working set. Existing permissions remain valid. Do not repeat the unchanged request."
        });
        result.message.push_str("; ");
        result.message.push_str(&recovery.to_string());
    }
    result
}

pub fn apply_load_call(
    call: &ToolCall,
    state: &mut CapabilityDisclosureState,
    input_revision: u64,
    context: &CapabilityLoadContext<'_>,
) -> Result<String, AgentError> {
    apply_offered_load(call, state, input_revision, context, None)
}

/// Check the actual discovery entry and native framing before committing focus.
pub(crate) fn apply_offered_load(
    call: &ToolCall,
    state: &mut CapabilityDisclosureState,
    input_revision: u64,
    context: &CapabilityLoadContext<'_>,
    budget: Option<crate::native_tools::LoadBudget<'_>>,
) -> Result<String, AgentError> {
    if call.name != LOAD_CAPABILITY_DETAILS_TOOL_NAME {
        return Err(invalid(CapabilityDisclosureError::UnknownOrOutOfSurface(
            call.name.clone(),
        )));
    }
    let invalid_input = |reason: String| {
        let mut error = invalid(CapabilityDisclosureError::InvalidLoad(reason));
        let example = context
            .callable_tools
            .iter()
            .chain(context.permission_candidates)
            .find(|tool| {
                context
                    .inventory
                    .iter()
                    .any(|item| item.callable() && item.tool_name == tool.name())
            })
            .or_else(|| context.deferred_builtin_tools.first());
        if let Some(tool) = example {
            error.message.push_str(&format!(
                " Complete example: {}",
                json!({"tool_names":[tool.name()]})
            ));
        }
        error
    };
    let input: LoadCapabilityDetailsInput = serde_json::from_str(&call.arguments_json)
        .map_err(|error| invalid_input(error.to_string()))?;
    if input.tool_names.is_empty() {
        return Err(invalid_input("tool_names cannot be empty".into()));
    }
    let requested = input.tool_names;
    let mut names = if !input.replace && state.focus_input_revision == input_revision {
        state.loaded_tool_names.clone()
    } else {
        Vec::new()
    };
    names.extend(requested);
    let names = canonical_names(
        names,
        context.registry,
        context.inventory,
        context.deferred_builtin_tools,
    )
    .map_err(|error| load_error(error, state, input_revision))?;
    let mut candidate = CapabilityDisclosureState {
        schema_version: CAPABILITY_DISCLOSURE_SCHEMA_VERSION,
        focus_input_revision: input_revision,
        loaded_tool_names: names.clone(),
        updated_input_revision: input_revision,
        ..state.clone()
    };
    let projection = project_loaded_candidate(
        context.registry,
        context.inventory,
        context.callable_tools,
        context.permission_candidates,
        context.deferred_builtin_tools,
        &[],
        &candidate,
        context.max_context_tokens,
        Some(budget.as_ref().is_some_and(|b| b.search)),
    )
    .map_err(|error| load_error(error, state, input_revision))?;
    let receipt =
        serde_json::to_string(&json!({"loaded": names})).expect("load receipt is serializable");
    if let Some(budget) = budget {
        budget
            .check(context, &projection, &names, &call.id, &receipt)
            .map_err(|error| load_error(error, state, input_revision))?;
    }
    candidate.record_use(&names);
    *state = candidate;
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ai_agent::ai_agent_provider_registry, capability_availability::CentralCapabilityReadiness,
    };
    use desk_agent_protocol::capability_provider::ProductSurface;

    fn all_ready() -> (
        ProviderRegistry,
        Vec<CapabilityAvailability>,
        Vec<RegisteredTool>,
    ) {
        let registry = ai_agent_provider_registry();
        let central = registry
            .providers()
            .flat_map(|provider| provider.capabilities.iter())
            .filter(|capability| {
                capability.wire.execution_locality
                    == desk_agent_protocol::capability_provider::ExecutionLocality::Central
            })
            .map(|capability| CentralCapabilityReadiness::ready(&capability.wire.capability_id))
            .collect::<Vec<_>>();
        let inventory = crate::capability_availability::project_capability_availability(
            &registry,
            ProductSurface::OssPersonalOwner,
            1,
            central,
            Vec::new(),
        )
        .unwrap();
        let callable =
            crate::capability_availability::callable_tools(&registry, &inventory).unwrap();
        (registry, inventory, callable)
    }

    fn every_capability_ready() -> (
        ProviderRegistry,
        Vec<CapabilityAvailability>,
        Vec<RegisteredTool>,
    ) {
        let registry = ai_agent_provider_registry();
        let inventory = registry
            .providers()
            .flat_map(|provider| {
                provider
                    .capabilities
                    .iter()
                    .map(|capability| CapabilityAvailability {
                        provider_id: provider.wire.provider_id.clone(),
                        capability_id: capability.wire.capability_id.clone(),
                        tool_name: capability.tool_spec.name.clone(),
                        compiled: true,
                        enabled: true,
                        connected: true,
                        ready: true,
                        reason: None,
                    })
            })
            .collect::<Vec<_>>();
        let callable = registry.registered_tools();
        (registry, inventory, callable)
    }

    #[test]
    fn definitions_survive_input_and_grant_changes_but_required_overflow_is_atomic() {
        let (_, _, tools) = every_capability_ready();
        let names = tools
            .iter()
            .take(2)
            .map(|tool| tool.name().to_string())
            .collect::<Vec<_>>();
        let mut state = CapabilityDisclosureState::default();
        let selected = state
            .select_definitions(&tools, &names, &[], &[], &[], true, 512 * 1024)
            .unwrap()
            .advertised;
        state.reset_for_input(2);
        assert_eq!(
            state
                .select_definitions(&tools, &[], &[], &[], &[], true, 512 * 1024)
                .unwrap()
                .advertised,
            selected
        );
        let restored: CapabilityDisclosureState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(restored, state);
        let before = state.clone();
        assert!(
            state
                .select_definitions(&tools, &names, &[], &[], &[], true, 4)
                .is_err()
        );
        assert_eq!(before, state);
    }

    fn advertised_tokens(tools: &[&RegisteredTool]) -> usize {
        let specs = tools
            .iter()
            .map(|tool| {
                let mut spec = tool.spec.clone();
                crate::ui_model_ids::project_advertised_tool(&mut spec);
                spec
            })
            .collect::<Vec<_>>();
        crate::token_estimate::estimate_serialized_tokens(&specs).unwrap()
    }

    #[test]
    fn rolling_definition_budget_matches_json_after_a_rejected_candidate() {
        let tools = crate::ai_agent::ai_agent_provider_registry_ref();
        let file = tools
            .capability_for_tool(crate::tool_names::READ_TEXT_FILE)
            .unwrap()
            .registered_tool();
        let mut larger = file.clone();
        larger.spec.description = "中文😀".repeat(512);
        let limit = advertised_tokens(&[&file, &file]);
        let mut budget = AdvertisedTokens::measure([&file], limit).unwrap();
        assert!(budget.add(&larger, limit).is_err());
        budget.add(&file, limit).unwrap();
        assert_eq!(budget.tokens(), limit);
        assert!(budget.add(&file, limit).is_err());
        assert_eq!(budget.tokens(), limit);
    }

    #[test]
    fn device_details_match_the_advertised_schema_and_byte_budget() {
        let (registry, inventory, _) = every_capability_ready();
        for name in [
            "read_system_info",
            "inspect_desktop_ui",
            "execute_ui_actions",
            "browser_take_snapshot",
            "convert_document",
        ] {
            let mut tool = registry
                .capability_for_tool(name)
                .unwrap()
                .registered_tool();
            crate::request_devices::add_target_selector(&mut tool, true);
            let details = detail_entries(
                &registry,
                &inventory,
                std::slice::from_ref(&tool),
                &[],
                &BTreeSet::new(),
                &[name.into()],
            );
            let mut req = crate::seam::ModelRequest::text_only(
                vec![],
                crate::prompt::ResponseFormatSpec::None,
            );
            req.tools.push(tool.spec.clone());
            let wire = crate::ui_model_ids::project_request(&req);
            assert_eq!(
                details[0]["input_schema"], wire.tools[0].parameters_schema,
                "{name}"
            );
            let size = crate::token_estimate::estimate_serialized_tokens(&wire.tools).unwrap();
            assert!(AdvertisedTokens::measure([&tool], size).is_ok());
            assert!(
                matches!(AdvertisedTokens::measure([&tool],size-1), Err(CapabilityDisclosureError::AdvertisedToolsTooLarge{actual,..}) if actual==size)
            );
        }
    }

    #[test]
    fn text_read_admission_charges_only_the_advertised_schema() {
        let mut tool = crate::ai_agent::ai_agent_provider_registry_ref()
            .capability_for_tool(crate::tool_names::READ_TEXT_FILE)
            .unwrap()
            .registered_tool();
        crate::request_devices::add_target_selector(&mut tool, true);
        let mut request =
            crate::seam::ModelRequest::text_only(vec![], crate::prompt::ResponseFormatSpec::None);
        request.tools.push(tool.spec.clone());
        let wire = crate::ui_model_ids::project_request(&request);
        let size = crate::token_estimate::estimate_serialized_tokens(&wire.tools).unwrap();
        assert!(!crate::request_devices::has_target_selector(&wire.tools[0]));
        assert!(crate::request_devices::has_target_selector(&tool.spec));
        assert!(AdvertisedTokens::measure([&tool], size).is_ok());
        assert!(matches!(
            AdvertisedTokens::measure([&tool], size - 1),
            Err(CapabilityDisclosureError::AdvertisedToolsTooLarge { actual, .. }) if actual == size
        ));
    }

    #[test]
    fn callable_tools_beyond_the_budget_are_left_out_authorized_first() {
        let (_, _, tools) = every_capability_ready();
        let offered = &tools[..5];
        let callable = offered
            .iter()
            .map(|tool| tool.name().to_string())
            .collect::<Vec<_>>();
        let authorized = callable[3..].to_vec();
        let budget = advertised_tokens(&[&offered[3], &offered[4]]);
        let mut state = CapabilityDisclosureState::default();
        let selected = state
            .select_definitions(
                offered,
                &[],
                &callable,
                &authorized,
                &[],
                true,
                budget * PROACTIVE_ADVERTISED_CONTEXT_RATIO_DENOMINATOR,
            )
            .unwrap()
            .advertised;
        assert_eq!(selected, authorized);
        // The same offer selects the same definitions on every node and replay.
        let mut again = CapabilityDisclosureState::default();
        assert_eq!(
            again
                .select_definitions(
                    offered,
                    &[],
                    &callable,
                    &authorized,
                    &[],
                    true,
                    budget * PROACTIVE_ADVERTISED_CONTEXT_RATIO_DENOMINATOR,
                )
                .unwrap()
                .advertised,
            selected
        );
    }

    #[test]
    fn usage_is_independent_of_loading_ranking_and_input_changes() {
        let name = crate::skills::authoring::PROPOSE_TOOL;
        let mut state = CapabilityDisclosureState::default();
        state.record_use(&[name.into()]);
        assert!(state.used_tool_names.is_empty());
        state.record_model_use(name, false);
        state.recovered_call_ids.insert("call".into());
        state.reset_for_input(2);
        state
            .select_definitions(&[], &[], &[], &[], &[], false, 1024)
            .unwrap();
        assert!(state.recent_events.is_empty());
        let mut restored: CapabilityDisclosureState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert!(restored.used_tool_names.contains(name));
        assert!(restored.recovered_call_ids.contains("call"));
        restored.compact_working_set(6);
        assert!(restored.used_tool_names.is_empty() && restored.recovered_call_ids.is_empty());
    }

    #[test]
    fn loaded_tools_never_displace_a_released_call() {
        let (_, _, tools) = every_capability_ready();
        let released = vec![tools[0].name().to_string()];
        let budget = advertised_tokens(&[&tools[0]]) * DETAIL_CONTEXT_RATIO_DENOMINATOR;
        let mut state = CapabilityDisclosureState {
            loaded_tool_names: vec![tools[1].name().into(), tools[2].name().into()],
            ..Default::default()
        };
        let selection = state
            .select_definitions(&tools, &released, &[], &[], &[], false, budget)
            .unwrap();
        assert_eq!(selection.advertised, released);
        assert_eq!(
            selection.budget_omitted,
            state.loaded_tool_names.iter().cloned().collect()
        );
        // Outside the released step a loaded tool is pinned and must fit.
        assert!(
            state
                .select_definitions(&tools, &released, &[], &[], &[], true, budget)
                .is_err()
        );
    }

    #[test]
    fn index_limits_count_the_actual_entry_and_utf8_bytes() {
        let (registry, inventory, callable) = all_ready();
        let mut builtin = capability_discovery_tool_registry();
        let offered = BTreeSet::from([LOAD_CAPABILITY_DETAILS_TOOL_NAME]);
        for search in [false, true] {
            let build = |builtin: &[RegisteredTool]| {
                render_index(
                    &registry,
                    &inventory,
                    &callable,
                    &[],
                    builtin,
                    &offered,
                    search,
                )
            };
            builtin[0].spec.name = "工具".into();
            let prompt = build(&builtin).unwrap();
            assert_eq!(prompt.contains("tool_search_example"), search);
            assert_eq!(prompt.contains("describe_tools_example"), !search);
            builtin[0]
                .spec
                .name
                .push_str(&"x".repeat(MAX_CAPABILITY_INDEX_BYTES - prompt.len()));
            assert_eq!(build(&builtin).unwrap().len(), MAX_CAPABILITY_INDEX_BYTES);
            builtin[0].spec.name.push('x');
            assert_eq!(
                build(&builtin),
                Err(CapabilityDisclosureError::IndexTooLarge {
                    actual: MAX_CAPABILITY_INDEX_BYTES + 1,
                    maximum: MAX_CAPABILITY_INDEX_BYTES
                })
            );
        }
    }

    #[test]
    fn index_is_stable_names_only_and_bounded() {
        let (registry, inventory, callable) = all_ready();
        let one = capability_name_index_prompt(
            &registry,
            &inventory,
            &callable,
            &[],
            &[],
            &BTreeSet::new(),
        )
        .unwrap();
        let two = capability_name_index_prompt(
            &registry,
            &inventory,
            &callable,
            &[],
            &[],
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(one, two);
        assert!(one.len() <= MAX_CAPABILITY_INDEX_BYTES);
        assert!(!one.contains("input_schema"));
        assert!(!one.contains("description"));
        assert_eq!(
            one,
            include_str!("../tests/fixtures/capability_name_index.txt")
                .replace("\r\n", "\n")
                .trim_end()
        );
    }

    #[test]
    fn catalog_needs_no_permission_input_modes_for_call_time_approval() {
        let (registry, inventory, tools) = every_capability_ready();
        let complete_index =
            capability_name_index_prompt(&registry, &inventory, &[], &tools, &[], &BTreeSet::new())
                .unwrap();
        assert!(complete_index.len() <= MAX_CAPABILITY_INDEX_BYTES);
        let candidates = ["execute_ui_actions", "browser_upload_file", "inspect_files"]
            .into_iter()
            .map(|name| {
                tools
                    .iter()
                    .find(|tool| tool.name() == name)
                    .unwrap()
                    .clone()
            })
            .collect::<Vec<_>>();
        let index = capability_name_index_prompt(
            &registry,
            &inventory,
            &[],
            &candidates,
            &[],
            &BTreeSet::new(),
        )
        .unwrap();
        assert!(!index.contains("permission_input_mode"));
        assert!(!index.contains("approval"));
        assert!(!index.contains("permission_"));
        assert!(index.contains("Follow the actual result"));
        assert_eq!(
            index,
            capability_name_index_prompt(
                &registry,
                &inventory,
                &candidates,
                &[],
                &[],
                &BTreeSet::new()
            )
            .unwrap()
        );
        let details = detail_entries(
            &registry,
            &inventory,
            &[],
            &candidates,
            &BTreeSet::new(),
            &["execute_ui_actions".into()],
        );
        for field in [
            "permission_input_mode",
            "execution_policy",
            "authorization_hint",
            "capability_id",
            "provider_id",
        ] {
            assert!(details[0].get(field).is_none());
        }

        let process = tools
            .iter()
            .find(|tool| tool.name() == "read_process_list")
            .unwrap();
        assert!(
            process
                .spec
                .parameters_schema
                .to_string()
                .contains("x-canonical-omit-default")
        );
        let details = detail_entries(
            &registry,
            &inventory,
            &[],
            std::slice::from_ref(process),
            &BTreeSet::new(),
            &["read_process_list".into()],
        );
        let schema = details[0]["input_schema"].to_string();
        assert!(schema.contains("\"default\":\"cpu_desc\""));
        assert!(!schema.contains("x-canonical-omit-default"));
    }

    #[test]
    fn load_deduplicates_and_rejects_unknown_names() {
        let (registry, inventory, callable) = all_ready();
        let name = callable[0].name().to_string();
        let mut state = CapabilityDisclosureState::default();
        let receipt = apply_load_call(
            &ToolCall {
                id: "load-1".into(),
                name: LOAD_CAPABILITY_DETAILS_TOOL_NAME.into(),
                arguments_json: serde_json::to_string(&json!({"tool_names": [name, name]}))
                    .unwrap(),
            },
            &mut state,
            7,
            &CapabilityLoadContext {
                registry: &registry,
                inventory: &inventory,
                max_context_tokens: 131_072,
                callable_tools: &callable,
                permission_candidates: &[],
                deferred_builtin_tools: &[],
            },
        )
        .unwrap();
        assert!(receipt.contains("loaded"));
        assert_eq!(state.loaded_tool_names.len(), 1);
        assert_eq!(state.focus_input_revision, 7);

        let before = state.clone();
        assert!(
            apply_load_call(
                &ToolCall {
                    id: "load-2".into(),
                    name: LOAD_CAPABILITY_DETAILS_TOOL_NAME.into(),
                    arguments_json: r#"{"tool_names":["invented_tool"]}"#.into(),
                },
                &mut state,
                7,
                &CapabilityLoadContext {
                    registry: &registry,
                    inventory: &inventory,
                    max_context_tokens: 131_072,
                    callable_tools: &callable,
                    permission_candidates: &[],
                    deferred_builtin_tools: &[],
                },
            )
            .is_err()
        );
        assert_eq!(state, before);
    }

    #[test]
    fn advertised_provider_tool_byte_limit_fails_closed() {
        let oversized = RegisteredTool {
            spec: ToolSpec {
                name: "oversized".into(),
                description: "x".repeat(MAX_ADVERTISED_PROVIDER_TOOL_TOKENS * 4 + 16),
                parameters_schema: json!({"type": "object"}),
            },
            required_device_capability: Some(Capability::SystemInfo),
            effect: ToolEffect::ReadOnly,
        };

        assert!(matches!(
            AdvertisedTokens::measure([&oversized], MAX_ADVERTISED_PROVIDER_TOOL_TOKENS),
            Err(CapabilityDisclosureError::AdvertisedToolsTooLarge { .. })
        ));
    }

    #[test]
    fn granted_tools_are_automatic_and_not_limited_to_eight() {
        let (registry, inventory, callable) = every_capability_ready();
        let tools = &callable[..12];
        let projection = project_capability_disclosure(
            &registry,
            &inventory,
            tools,
            &[],
            &[],
            &[],
            &CapabilityDisclosureState::default(),
            262_144,
        )
        .unwrap();
        assert_eq!(projection.active_working_set.len(), 12);
        assert!(projection.detail_prompt.is_empty());
        let mut state = CapabilityDisclosureState::default();
        apply_load_call(
            &ToolCall {
                id: "load".into(),
                name: LOAD_CAPABILITY_DETAILS_TOOL_NAME.into(),
                arguments_json:
                    json!({"tool_names": tools.iter().map(|t| t.name()).collect::<Vec<_>>()})
                        .to_string(),
            },
            &mut state,
            1,
            &CapabilityLoadContext {
                registry: &registry,
                inventory: &inventory,
                max_context_tokens: 262_144,
                callable_tools: tools,
                permission_candidates: &[],
                deferred_builtin_tools: &[],
            },
        )
        .unwrap();
        state.validate(1).unwrap();
        assert_eq!(state.loaded_tool_names.len(), 12);
    }

    #[test]
    fn loads_accumulate_until_explicit_replacement_or_new_input() {
        let (registry, inventory, callable) = every_capability_ready();
        let context = CapabilityLoadContext {
            registry: &registry,
            inventory: &inventory,
            max_context_tokens: 262_144,
            callable_tools: &callable,
            permission_candidates: &[],
            deferred_builtin_tools: &[],
        };
        let mut state = CapabilityDisclosureState::default();
        for name in ["inspect_desktop_session", "inspect_desktop_ui"] {
            apply_load_call(
                &ToolCall {
                    id: "load".into(),
                    name: LOAD_CAPABILITY_DETAILS_TOOL_NAME.into(),
                    arguments_json: json!({"tool_names": [name]}).to_string(),
                },
                &mut state,
                1,
                &context,
            )
            .unwrap();
        }
        assert_eq!(
            state.loaded_tool_names,
            ["inspect_desktop_session", "inspect_desktop_ui"]
        );
        apply_load_call(
            &ToolCall {
                id: "replace".into(),
                name: LOAD_CAPABILITY_DETAILS_TOOL_NAME.into(),
                arguments_json: json!({"tool_names":["inspect_desktop_ui"],"replace":true})
                    .to_string(),
            },
            &mut state,
            1,
            &context,
        )
        .unwrap();
        assert_eq!(state.loaded_tool_names, ["inspect_desktop_ui"]);
        state.reset_for_input(2);
        assert!(state.loaded_tool_names.is_empty());
        let projection = project_capability_disclosure(
            &registry,
            &inventory,
            &callable[..12],
            &[],
            &[],
            &[],
            &state,
            262_144,
        )
        .unwrap();
        assert_eq!(projection.active_working_set.len(), 12);
    }

    #[test]
    fn byte_budget_prioritizes_focus_and_never_drops_required_silently() {
        let tool = |name: &str| RegisteredTool {
            spec: ToolSpec {
                name: name.into(),
                description: "x".repeat(70 * 1024),
                parameters_schema: json!({"type":"object"}),
            },
            required_device_capability: Some(Capability::SystemInfo),
            effect: ToolEffect::ReadOnly,
        };
        let tools = [tool("a"), tool("b")];
        assert_eq!(
            select_advertised_tools(&tools, &["b".into()], &[], 1_048_576).unwrap(),
            ["b"]
        );
        assert_eq!(
            select_advertised_tools(&tools, &[], &["b".into()], 1_048_576).unwrap(),
            ["b"]
        );
        assert!(matches!(
            select_advertised_tools(&tools, &[], &["a".into(), "b".into()], 1_048_576),
            Err(CapabilityDisclosureError::AdvertisedToolsTooLarge { .. })
        ));
    }

    #[test]
    fn merged_load_capacity_failure_keeps_the_set_until_explicit_replacement() {
        let (registry, inventory, tools) = every_capability_ready();
        let names = ["read_system_info", "read_process_list"];
        let mut single_tokens = Vec::new();
        for name in names {
            let state = CapabilityDisclosureState {
                loaded_tool_names: vec![name.into()],
                ..Default::default()
            };
            let proj = project_capability_disclosure(
                &registry,
                &inventory,
                &[],
                &tools,
                &[],
                &[],
                &state,
                1_048_576,
            )
            .unwrap();
            single_tokens.push(crate::token_estimate::estimate_text_tokens(
                &proj.detail_prompt,
            ));
        }
        let context = CapabilityLoadContext {
            registry: &registry,
            inventory: &inventory,
            callable_tools: &[],
            permission_candidates: &tools,
            deferred_builtin_tools: &[],
            max_context_tokens: (single_tokens.into_iter().max().unwrap() + 16)
                * DETAIL_CONTEXT_RATIO_DENOMINATOR,
        };
        let mut state = CapabilityDisclosureState::default();
        let call = |id: &str, name: &str, replace: bool| ToolCall {
            id: id.into(),
            name: LOAD_CAPABILITY_DETAILS_TOOL_NAME.into(),
            arguments_json: json!({"tool_names":[name],"replace":replace}).to_string(),
        };
        apply_load_call(&call("first", names[0], false), &mut state, 1, &context).unwrap();
        let saved = state.clone();
        let error =
            apply_load_call(&call("more", names[1], false), &mut state, 1, &context).unwrap_err();
        assert!(error.message.contains("replace=true"));
        assert_eq!(state, saved);
        apply_load_call(&call("replace", names[1], true), &mut state, 1, &context).unwrap();
        assert_eq!(state.loaded_tool_names, [names[1]]);
    }

    #[test]
    fn loading_examples_respect_both_visibility_and_current_readiness() {
        let (registry, inventory, callable) = all_ready();
        let mut offered = BTreeSet::new();
        let index = |offered: &BTreeSet<_>| {
            capability_name_index_prompt(&registry, &inventory, &callable, &[], &[], offered)
                .unwrap()
        };
        assert!(!index(&offered).contains("describe_tools_example"));
        offered.insert(LOAD_CAPABILITY_DETAILS_TOOL_NAME);
        let prompt = index(&offered);
        let body: serde_json::Value = serde_json::from_str(
            prompt
                .split_once("<capability_index>")
                .unwrap()
                .1
                .split_once("</capability_index>")
                .unwrap()
                .0,
        )
        .unwrap();
        let mut input = body["describe_tools_example"].clone();
        let mut state = CapabilityDisclosureState::default();
        let context = CapabilityLoadContext {
            registry: &registry,
            inventory: &inventory,
            max_context_tokens: 262_144,
            callable_tools: &callable,
            permission_candidates: &[],
            deferred_builtin_tools: &[],
        };
        let load = |input: &serde_json::Value, state: &mut CapabilityDisclosureState| {
            apply_load_call(
                &ToolCall {
                    id: "load".into(),
                    name: LOAD_CAPABILITY_DETAILS_TOOL_NAME.into(),
                    arguments_json: input.to_string(),
                },
                state,
                1,
                &context,
            )
        };
        load(&input, &mut state).unwrap();
        let old = state.clone();
        input["tool_names"]
            .as_array_mut()
            .unwrap()
            .push("not_available".into());
        assert!(load(&input, &mut state).is_err());
        assert_eq!(old, state);
    }

    #[test]
    fn invalid_load_has_complete_example_and_preserves_focus() {
        let (registry, inventory, callable) = every_capability_ready();
        let mut state = CapabilityDisclosureState::default();
        for args in [
            r#"{"tool_names":[]}"#,
            r#"{"tool_names":["inspect_desktop_ui"],"unexpected":true}"#,
        ] {
            let error = apply_load_call(
                &ToolCall {
                    id: "load".into(),
                    name: LOAD_CAPABILITY_DETAILS_TOOL_NAME.into(),
                    arguments_json: args.into(),
                },
                &mut state,
                1,
                &CapabilityLoadContext {
                    registry: &registry,
                    inventory: &inventory,
                    max_context_tokens: 262_144,
                    callable_tools: &callable,
                    permission_candidates: &[],
                    deferred_builtin_tools: &[],
                },
            )
            .unwrap_err();
            assert!(error.message.contains("Complete example"));
            assert!(state.loaded_tool_names.is_empty());
        }
    }

    #[test]
    fn loading_a_directly_offered_tool_points_the_model_back_to_calling_it() {
        let (registry, mut inventory, callable) = every_capability_ready();
        // Selected-device sessions offer the command tool directly, outside the inventory.
        inventory.retain(|item| item.tool_name != crate::command_confirmation::COMMAND_TOOL);
        let mut state = CapabilityDisclosureState::default();
        let mut load = |name: &str| {
            apply_load_call(
                &ToolCall {
                    id: "load".into(),
                    name: LOAD_CAPABILITY_DETAILS_TOOL_NAME.into(),
                    arguments_json: json!({ "tool_names": [name] }).to_string(),
                },
                &mut state,
                1,
                &CapabilityLoadContext {
                    registry: &registry,
                    inventory: &inventory,
                    max_context_tokens: 262_144,
                    callable_tools: &callable,
                    permission_candidates: &[],
                    deferred_builtin_tools: &[],
                },
            )
            .unwrap_err()
            .message
        };
        let command = load(crate::command_confirmation::COMMAND_TOOL);
        assert!(command.contains("offered directly"), "{command}");
        assert!(!command.contains("unknown or unavailable"), "{command}");
        for name in [
            crate::wait_tools::WAIT_TOOL_NAME,
            crate::skills::LOAD_TOOL,
            crate::goal_tools::REQUEST_GOAL_TOOL_NAME,
            "update_task_status",
            "control_goal",
            "load_conversation_history",
            "read_conversation_attachment",
            "request_directory",
            "create_subagent",
        ] {
            let message = load(name);
            assert!(
                message.contains("is a built-in conversation tool"),
                "{name}: {message}"
            );
        }
        for spec in crate::schedule::management_tools::specs() {
            assert!(load(&spec.name).contains("is a built-in conversation tool"));
        }
        assert!(load("run_command").contains("unknown or unavailable"));
        assert!(state.loaded_tool_names.is_empty());
    }

    #[test]
    fn loaded_capability_downgrades_when_current_readiness_changes() {
        use desk_agent_protocol::capability_provider::CapabilityBlockedReason;

        let (registry, mut inventory, callable) = every_capability_ready();
        let loaded_name = callable[0].name().to_string();
        let mut state = CapabilityDisclosureState::default();
        state.reset_for_input(1);
        state.loaded_tool_names = vec![loaded_name.clone()];

        let availability = inventory
            .iter_mut()
            .find(|item| item.tool_name == loaded_name)
            .unwrap();
        availability.ready = false;
        availability.reason = Some(CapabilityBlockedReason::AdapterUnavailable);
        let current_callable = callable
            .iter()
            .filter(|tool| tool.name() != loaded_name)
            .cloned()
            .collect::<Vec<_>>();

        let projection = project_capability_disclosure(
            &registry,
            &inventory,
            &current_callable,
            &[],
            &[],
            &[],
            &state,
            131_072,
        )
        .unwrap();

        assert!(!projection.active_working_set.contains(&loaded_name));
        assert!(
            projection
                .detail_prompt
                .contains("\"state\":\"unavailable\"")
        );
        assert!(projection.detail_prompt.contains("adapter_unavailable"));
        assert!(!projection.detail_prompt.contains("input_schema"));
        assert!(!projection.detail_prompt.contains("description"));
    }

    #[test]
    fn c1_proactive_definition_budget_respects_one_eighth_and_pins_up_to_one_quarter() {
        fn sized_tool(name: &str, extra_bytes: usize) -> RegisteredTool {
            RegisteredTool {
                spec: ToolSpec {
                    name: name.into(),
                    description: "x".repeat(extra_bytes),
                    parameters_schema: json!({"type": "object", "properties": {}}),
                },
                required_device_capability: None,
                effect: ToolEffect::ReadOnly,
            }
        }
        fn projected_tokens(tools: &[&RegisteredTool]) -> usize {
            let specs = tools
                .iter()
                .map(|tool| {
                    let mut spec = tool.spec.clone();
                    crate::ui_model_ids::project_advertised_tool(&mut spec);
                    spec
                })
                .collect::<Vec<_>>();
            crate::token_estimate::estimate_serialized_tokens(&specs).unwrap()
        }

        let max_context = 64_000usize; // 1/8 = 8,000 tokens; 1/4 = 16,000 tokens
        let restore = crate::ai_agent::ai_agent_provider_registry_ref()
            .capability_for_tool("restore_changes")
            .expect("restore_changes tool")
            .registered_tool();
        let mut restore_projected = restore.spec.clone();
        crate::ui_model_ids::project_tool(&mut restore_projected);
        assert!(
            restore_projected.parameters_schema["properties"]
                .get("record")
                .is_none(),
            "host-frozen record field must not appear in model-visible schema"
        );

        let pin = restore.clone();
        let base_overhead = projected_tokens(&[&pin, &sized_tool("cand", 0)]);
        assert!(base_overhead < 8_000);
        let mut exact_extra = (8_000 - base_overhead) * 4;
        while projected_tokens(&[&pin, &sized_tool("cand", exact_extra)]) > 8_000 {
            exact_extra -= 1;
        }
        while projected_tokens(&[&pin, &sized_tool("cand", exact_extra + 1)]) == 8_000 {
            exact_extra += 1;
        }
        let exact_fit = sized_tool("cand", exact_extra);
        assert_eq!(projected_tokens(&[&pin, &exact_fit]), 8_000);
        let one_over = sized_tool("cand", exact_extra + 4);
        assert_eq!(projected_tokens(&[&pin, &one_over]), 8_001);

        // Exactly 8,000 tokens: proactive candidate is appended.
        let mut state = CapabilityDisclosureState::default();
        let selected = state
            .select_definitions(
                &[pin.clone(), exact_fit.clone()],
                &[pin.name().into()],
                &[pin.name().into(), "cand".into()],
                &["cand".into()],
                &[],
                true,
                max_context,
            )
            .unwrap()
            .advertised;
        assert_eq!(selected, vec!["cand", pin.name()]);

        // 8,001 tokens: proactive candidate is NOT appended.
        let mut state = CapabilityDisclosureState::default();
        let selected = state
            .select_definitions(
                &[pin.clone(), one_over.clone()],
                &[pin.name().into()],
                &[pin.name().into(), "cand".into()],
                &["cand".into()],
                &[],
                true,
                max_context,
            )
            .unwrap()
            .advertised;
        assert_eq!(selected, vec![pin.name()]);

        // Pins between 8,000 and 16,000 tokens succeed without proactively appending anything.
        let big_pin = sized_tool("big_pin", 10_000 * 4);
        let tiny_cand = sized_tool("tiny", 10);
        let mut state = CapabilityDisclosureState::default();
        let selected = state
            .select_definitions(
                &[big_pin.clone(), tiny_cand.clone()],
                &["big_pin".into()],
                &["big_pin".into(), "tiny".into()],
                &["tiny".into()],
                &[],
                true,
                max_context,
            )
            .unwrap()
            .advertised;
        assert_eq!(selected, vec!["big_pin"]);

        // Pins exceeding 16,000 tokens fail loudly.
        let over_pin = sized_tool("over_pin", 16_001 * 4);
        let mut state = CapabilityDisclosureState::default();
        assert!(
            state
                .select_definitions(
                    &[over_pin],
                    &["over_pin".into()],
                    &["over_pin".into()],
                    &[],
                    &[],
                    true,
                    max_context,
                )
                .is_err()
        );

        // Approval resume (pin_loaded = false): loaded tools are subject to the 1/8 proactive cap.
        let mut state = CapabilityDisclosureState {
            loaded_tool_names: vec!["cand".into()],
            ..Default::default()
        };
        let selected_fit = state
            .select_definitions(
                &[pin.clone(), exact_fit],
                &[pin.name().into()],
                &[pin.name().into(), "cand".into()],
                &[],
                &[],
                false,
                max_context,
            )
            .unwrap()
            .advertised;
        assert_eq!(selected_fit, vec!["cand", pin.name()]);

        let mut state = CapabilityDisclosureState {
            loaded_tool_names: vec!["cand".into()],
            ..Default::default()
        };
        let selected_over = state
            .select_definitions(
                &[pin.clone(), one_over],
                &[pin.name().into()],
                &[pin.name().into(), "cand".into()],
                &[],
                &[],
                false,
                max_context,
            )
            .unwrap()
            .advertised;
        assert_eq!(selected_over, vec![pin.name()]);
    }

    #[test]
    #[ignore = "measurement harness; run explicitly with --nocapture"]
    fn print_progressive_disclosure_baseline() {
        let (registry, inventory, callable) = every_capability_ready();
        let permission_candidates = callable
            .iter()
            .filter(|tool| tool.effect != ToolEffect::ReadOnly)
            .cloned()
            .collect::<Vec<_>>();
        let index = capability_name_index_prompt(
            &registry,
            &inventory,
            &callable,
            &permission_candidates,
            &[],
            &BTreeSet::new(),
        )
        .unwrap();
        let entries = crate::permission_tools::capability_catalog_entries(
            &registry,
            &inventory,
            &callable,
            &permission_candidates,
        );
        let mut detail_sizes = entries
            .iter()
            .map(|entry| serde_json::to_vec(entry).unwrap().len())
            .collect::<Vec<_>>();
        detail_sizes.sort_unstable();
        let percentile = |percent: usize| detail_sizes[(detail_sizes.len() - 1) * percent / 100];
        let candidate_p95_bytes = [4, 8, 12, 16].map(|count| count * percentile(95));
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "registry_count": entries.len(),
                "runtime_ready_count": inventory.iter().filter(|item| item.callable()).count(),
                "name_index_utf8_bytes": index.len(),
                "detail_min_utf8_bytes": detail_sizes.first().copied().unwrap_or(0),
                "detail_p50_utf8_bytes": percentile(50),
                "detail_p95_utf8_bytes": percentile(95),
                "detail_max_utf8_bytes": detail_sizes.last().copied().unwrap_or(0),
                "candidate_counts": [4, 8, 12, 16],
                "candidate_p95_bytes": candidate_p95_bytes,
            }))
            .unwrap()
        );
    }

    #[test]
    fn tier5_exposes_only_core_proactive_read_tools_and_shrinks_initial_definitions() {
        let (_, _, callable) = every_capability_ready();
        let callable_names: Vec<String> = callable.iter().map(|t| t.name().to_string()).collect();

        // Large budget forces tier 5: only strictly read-only core tools (excluding pinned) should be exposed.
        let mut state = CapabilityDisclosureState::default();
        let selected = state
            .select_definitions(&callable, &[], &callable_names, &[], &[], false, 256 * 1024)
            .unwrap()
            .advertised;
        assert!(!selected.is_empty());
        for name in &selected {
            assert!(
                CORE_PROACTIVE_READ_TOOLS.contains(&name.as_str()),
                "non-core tool proactively offered in tier 5: {name}"
            );
            let tool = callable.iter().find(|t| t.name() == name).unwrap();
            assert_eq!(tool.effect, ToolEffect::ReadOnly);
        }
        assert_eq!(
            selected,
            vec![
                "inspect_files".to_string(),
                "read_text_file".to_string(),
                "search_text_files".to_string(),
            ]
        );
        assert!(!selected.iter().any(|n| n == "read_system_info"));
        assert!(
            !selected
                .iter()
                .any(|n| n == "update_text_file" || n == "exec_command" || n == "send_raw_input")
        );

        let selected_bytes: usize = selected
            .iter()
            .map(|name| {
                let tool = callable.iter().find(|t| t.name() == name).unwrap();
                serde_json::to_vec(&tool.spec).unwrap().len()
            })
            .sum();
        let full_proactive_bytes: usize = callable
            .iter()
            .filter(|t| t.effect == ToolEffect::ReadOnly)
            .map(|tool| serde_json::to_vec(&tool.spec).unwrap().len())
            .sum();
        assert!(
            selected_bytes < full_proactive_bytes,
            "tier-5 core definitions ({selected_bytes} B) should be smaller than all read-only defs ({full_proactive_bytes} B)"
        );
    }

    #[test]
    fn compact_working_set_preserves_loaded_tools_and_clears_advertised() {
        let mut state = CapabilityDisclosureState {
            focus_input_revision: 2,
            definition_revision: 5,
            advertised_tool_names: vec!["browser_open_page".into(), "read_terminal_output".into()],
            loaded_tool_names: vec!["exec_command".into()],
            event_sequence: 10,
            recent_events: (1..=10u64).map(|i| (format!("tool_{i}"), i)).collect(),
            ..Default::default()
        };
        state.compact_working_set(6);
        assert_eq!(state.loaded_tool_names, vec!["exec_command"]);
        assert!(state.advertised_tool_names.is_empty());
        assert_eq!(state.definition_revision, 6);
        assert_eq!(state.recent_events.len(), 6);
        for i in 5..=10 {
            assert!(state.recent_events.contains_key(&format!("tool_{i}")));
        }
        for i in 1..=4 {
            assert!(!state.recent_events.contains_key(&format!("tool_{i}")));
        }

        // No revision bump when advertised_tool_names is already empty.
        state.compact_working_set(6);
        assert_eq!(state.definition_revision, 6);
    }

    #[test]
    fn deferred_builtin_tools_index_load_and_preserve_recent_events() {
        let (registry, inventory, callable) = all_ready();
        let mut deferred = crate::schedule::proposal::registry();
        deferred.extend(crate::ai_agent::data_tools::memory_registry(
            &Default::default(),
        ));
        let deferred_names: Vec<&str> = deferred.iter().map(|t| t.name()).collect();
        assert!(
            deferred_names
                .iter()
                .all(|name| is_deferrable_builtin_tool(name))
        );

        let index = capability_name_index_prompt(
            &registry,
            &inventory,
            &callable,
            &[],
            &deferred,
            &BTreeSet::from(["list_scheduled_tasks"]),
        )
        .unwrap();
        assert!(
            index.contains("\"session_tools_when_loaded_now\""),
            "{index}"
        );
        assert!(index.contains("request_scheduled_task"), "{index}");
        assert!(index.contains("manage_memories"), "{index}");
        // Already advertised session tools are omitted from session_tools_when_loaded_now.
        assert!(
            !index
                .split("\"session_tools_when_loaded_now\"")
                .nth(1)
                .unwrap()
                .contains("list_scheduled_tasks"),
            "{index}"
        );

        let mut state = CapabilityDisclosureState::default();
        let context = CapabilityLoadContext {
            registry: &registry,
            inventory: &inventory,
            max_context_tokens: 262_144,
            callable_tools: &callable,
            permission_candidates: &[],
            deferred_builtin_tools: &deferred,
        };
        apply_load_call(
            &ToolCall {
                id: "load-mem".into(),
                name: LOAD_CAPABILITY_DETAILS_TOOL_NAME.into(),
                arguments_json: json!({"tool_names": ["manage_memories"]}).to_string(),
            },
            &mut state,
            1,
            &context,
        )
        .unwrap();
        assert_eq!(state.loaded_tool_names, vec!["manage_memories"]);
        assert!(state.recent_events.contains_key("manage_memories"));

        // Selecting Provider definitions must keep recent_events for extra_recent_names.
        let callable_names = callable
            .iter()
            .map(|t| t.name().to_string())
            .collect::<Vec<_>>();
        state
            .select_definitions(
                &callable,
                &[],
                &callable_names,
                &[],
                &deferred_names,
                true,
                256 * 1024,
            )
            .unwrap();
        assert!(state.recent_events.contains_key("manage_memories"));

        // Ineligible deferrable built-ins remain rejected as built-in conversation tools.
        let err = apply_load_call(
            &ToolCall {
                id: "load-sub".into(),
                name: LOAD_CAPABILITY_DETAILS_TOOL_NAME.into(),
                arguments_json: json!({"tool_names": ["create_subagent"]}).to_string(),
            },
            &mut state,
            1,
            &context,
        )
        .unwrap_err();
        assert!(
            err.message.contains("built-in conversation tool"),
            "{}",
            err.message
        );
    }
}
