//! Versioned, provider-neutral model history views and persisted checkpoint state.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::chat::{ChatMessage, ChatRole};
use crate::replay::{ReplayDisposition, SourceContextKey};
use crate::token_estimate::default_input_token_limit;
use crate::trim::model_context_cost;
use crate::{MAX_MODEL_CONTEXT_TOKENS, MIN_MODEL_CONTEXT_TOKENS};

mod checkpoint;

pub use checkpoint::*;

pub const MODEL_CONTEXT_STATE_SCHEMA_VERSION: u16 = 6;
pub(crate) mod exec_latest;
pub(crate) mod file_latest;
pub mod tool_history;
pub(crate) mod ui_latest;
pub const CONTEXT_STRATEGY_SCHEMA_VERSION: u16 = 1;
pub const PLATFORM_CONTEXT_POLICY_SCHEMA_VERSION: u32 = 2;
pub const DEFAULT_SUMMARY_MAX_OUTPUT_TOKENS: u32 = 16 * 1024;
pub const DEFAULT_COMPRESSION_HISTORY_TARGET_PERCENT: u8 = 50;
pub const DEFAULT_COMPRESSION_TRIGGER_PERCENT: u8 = 80;
pub const MIN_COMPRESSION_TRIGGER_PERCENT: u8 = 50;
pub const MAX_COMPRESSION_TRIGGER_PERCENT: u8 = 95;

pub const fn default_compression_history_target_percent() -> u8 {
    DEFAULT_COMPRESSION_HISTORY_TARGET_PERCENT
}

pub const fn default_compression_trigger_percent() -> u8 {
    DEFAULT_COMPRESSION_TRIGGER_PERCENT
}

/// Request-local planning options, deliberately absent from checkpoint provenance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextPlanningOptions {
    pub compression_history_target_percent: u8,
    pub compression_trigger_percent: u8,
}

impl Default for ContextPlanningOptions {
    fn default() -> Self {
        Self {
            compression_history_target_percent: DEFAULT_COMPRESSION_HISTORY_TARGET_PERCENT,
            compression_trigger_percent: DEFAULT_COMPRESSION_TRIGGER_PERCENT,
        }
    }
}

impl ContextPlanningOptions {
    pub fn validate(self) -> Result<Self, ModelContextError> {
        if !(1..=99).contains(&self.compression_history_target_percent) {
            return Err(ModelContextError::InvalidBudget(0));
        }
        if !(MIN_COMPRESSION_TRIGGER_PERCENT..=MAX_COMPRESSION_TRIGGER_PERCENT)
            .contains(&self.compression_trigger_percent)
        {
            return Err(ModelContextError::InvalidBudget(0));
        }
        Ok(self)
    }

    pub fn history_target_tokens(self, budget: usize) -> usize {
        budget / 100 * usize::from(self.compression_history_target_percent)
            + budget % 100 * usize::from(self.compression_history_target_percent) / 100
    }
}
pub const MAX_CONTEXT_POLICY_ENTRIES: usize = 8;
pub const MAX_CONTEXT_NOTICES: usize = 256;

/// Product policy persisted by the central service, independent of deployment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlatformContextPolicy {
    pub schema_version: u32,
    pub revision: u64,
    pub summary_max_output_tokens: u32,
    #[serde(default = "default_compression_history_target_percent")]
    pub compression_history_target_percent: u8,
    #[serde(default = "default_compression_trigger_percent")]
    pub compression_trigger_percent: u8,
}

impl Default for PlatformContextPolicy {
    fn default() -> Self {
        Self {
            schema_version: PLATFORM_CONTEXT_POLICY_SCHEMA_VERSION,
            revision: 0,
            summary_max_output_tokens: DEFAULT_SUMMARY_MAX_OUTPUT_TOKENS,
            compression_history_target_percent: DEFAULT_COMPRESSION_HISTORY_TARGET_PERCENT,
            compression_trigger_percent: DEFAULT_COMPRESSION_TRIGGER_PERCENT,
        }
    }
}

impl PlatformContextPolicy {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.schema_version != PLATFORM_CONTEXT_POLICY_SCHEMA_VERSION {
            return Err("unsupported context-management schema version");
        }
        if self.summary_max_output_tokens == 0 {
            return Err("summary output tokens must be positive");
        }
        if !(1..=99).contains(&self.compression_history_target_percent) {
            return Err("compression history target must be between 1 and 99 percent");
        }
        if !(MIN_COMPRESSION_TRIGGER_PERCENT..=MAX_COMPRESSION_TRIGGER_PERCENT)
            .contains(&self.compression_trigger_percent)
        {
            return Err("compression trigger percent must be between 50 and 95");
        }
        Ok(())
    }

    pub fn candidate(
        &self,
        summary_max_output_tokens: u32,
        compression_history_target_percent: u8,
        compression_trigger_percent: u8,
    ) -> Result<Self, &'static str> {
        self.validate()?;
        if summary_max_output_tokens == 0 {
            return Err("summary output tokens must be positive");
        }
        let candidate = Self {
            schema_version: PLATFORM_CONTEXT_POLICY_SCHEMA_VERSION,
            revision: self.revision.checked_add(1).ok_or("revision overflow")?,
            summary_max_output_tokens,
            compression_history_target_percent,
            compression_trigger_percent,
        };
        candidate.validate()?;
        Ok(candidate)
    }

    pub fn planning_options(&self) -> ContextPlanningOptions {
        ContextPlanningOptions {
            compression_history_target_percent: self.compression_history_target_percent,
            compression_trigger_percent: self.compression_trigger_percent,
        }
    }

    pub fn pin(
        &self,
        source: SourceContextKey,
        profile_revision: i64,
        max_context_tokens: usize,
    ) -> Result<PinnedContextPolicy, ModelContextError> {
        self.validate()
            .map_err(|_| ModelContextError::UnsupportedStrategy)?;
        let mut policy = PinnedContextPolicy::new(source, profile_revision, max_context_tokens)?;
        policy.summary_max_output_tokens = self.summary_max_output_tokens;
        policy.compression_trigger_percent = self.compression_trigger_percent;
        policy.platform_context_policy_revision = self.revision;
        Ok(policy)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ContextPolicyKey(String);

impl ContextPolicyKey {
    pub fn derive(policy: &PinnedContextPolicy) -> Self {
        let mut digest = Sha256::new();
        if policy.preserve_history {
            digest.update(b"durable-history-v1");
        }
        digest.update(b"ladm-context-policy-v1\0");
        for component in [
            policy.source_context_key.as_str().to_string(),
            policy.profile_revision.to_string(),
            policy.reasoning_contract.as_str().to_string(),
            policy.anthropic_prefix_binding.to_string(),
            policy.max_context_tokens.to_string(),
            policy.compression_trigger_percent.to_string(),
            policy.summary_max_output_tokens.to_string(),
            policy.platform_context_policy_revision.to_string(),
            policy.context_strategy_schema_version.to_string(),
        ] {
            digest.update((component.len() as u64).to_be_bytes());
            digest.update(component.as_bytes());
        }
        {
            for component in [
                CONTEXT_SUMMARY_PROMPT_VERSION.to_string(),
                CONTEXT_SUMMARY_SCHEMA_VERSION.to_string(),
            ] {
                digest.update((component.len() as u64).to_be_bytes());
                digest.update(component.as_bytes());
            }
        }
        Self(format!("v1:{:x}", digest.finalize()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedContextPolicy {
    pub preserve_history: bool,
    pub reasoning_contract: crate::model_profile::ReasoningContract,
    pub anthropic_prefix_binding: bool,
    /// Host routing choices, not checkpoint semantics.
    #[serde(skip)]
    pub native_tool_loading: bool,
    #[serde(skip)]
    pub wire_protocol: Option<crate::model_profile::WireProtocol>,
    pub source_context_key: SourceContextKey,
    pub profile_revision: i64,
    pub max_context_tokens: usize,
    #[serde(default = "default_compression_trigger_percent")]
    pub compression_trigger_percent: u8,
    #[serde(default = "default_runtime_max_output_tokens")]
    pub runtime_max_output_tokens: i64,
    /// Ephemeral cap applied during a single bounded HTTP 400 fallback retry.
    /// Deliberately excluded from `ContextPolicyKey::derive` and persistence.
    #[serde(skip)]
    pub ephemeral_input_limit_tokens: Option<usize>,
    /// Tokens reserved for the per-step system prompt, API tool specifications
    /// and request framing. Ephemeral and excluded from the persisted policy key.
    pub request_overhead_tokens: usize,
    pub summary_max_output_tokens: u32,
    pub platform_context_policy_revision: u64,
    pub context_strategy_schema_version: u16,
}

const fn default_runtime_max_output_tokens() -> i64 {
    crate::model_profile::DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS
}

impl PinnedContextPolicy {
    pub fn new(
        source_context_key: SourceContextKey,
        profile_revision: i64,
        max_context_tokens: usize,
    ) -> Result<Self, ModelContextError> {
        if profile_revision < 1 {
            return Err(ModelContextError::InvalidProfileRevision(profile_revision));
        }
        if !(MIN_MODEL_CONTEXT_TOKENS..=MAX_MODEL_CONTEXT_TOKENS).contains(&max_context_tokens) {
            return Err(ModelContextError::InvalidBudget(max_context_tokens));
        }
        Ok(Self {
            preserve_history: false,
            reasoning_contract: Default::default(),
            anthropic_prefix_binding: false,
            native_tool_loading: false,
            wire_protocol: None,
            source_context_key,
            profile_revision,
            max_context_tokens,
            compression_trigger_percent: DEFAULT_COMPRESSION_TRIGGER_PERCENT,
            runtime_max_output_tokens: crate::model_profile::DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS,
            ephemeral_input_limit_tokens: None,
            request_overhead_tokens: 0,
            summary_max_output_tokens: DEFAULT_SUMMARY_MAX_OUTPUT_TOKENS,
            platform_context_policy_revision: 1,
            context_strategy_schema_version: CONTEXT_STRATEGY_SCHEMA_VERSION,
        })
    }

    pub fn checkpoint_summary(
        source_context_key: SourceContextKey,
        profile_revision: i64,
        max_context_tokens: usize,
        platform_context_policy_revision: u64,
    ) -> Result<Self, ModelContextError> {
        let mut policy = Self::new(source_context_key, profile_revision, max_context_tokens)?;
        policy.platform_context_policy_revision = platform_context_policy_revision;
        Ok(policy)
    }

    pub fn with_reasoning_profile(
        mut self,
        profile: &crate::model_profile::ModelRequestProfile,
    ) -> Self {
        self.reasoning_contract = profile.reasoning_contract;
        self.anthropic_prefix_binding = profile.anthropic_prefix_binding;
        self.runtime_max_output_tokens = profile.runtime_max_output_tokens;
        self
    }

    pub fn with_compression_trigger_percent(
        mut self,
        percent: u8,
    ) -> Result<Self, ModelContextError> {
        if !(MIN_COMPRESSION_TRIGGER_PERCENT..=MAX_COMPRESSION_TRIGGER_PERCENT).contains(&percent) {
            return Err(ModelContextError::InvalidBudget(0));
        }
        self.compression_trigger_percent = percent;
        Ok(self)
    }

    pub fn with_ephemeral_input_limit_tokens(mut self, cap: Option<usize>) -> Self {
        self.ephemeral_input_limit_tokens = cap;
        self
    }

    pub fn key(&self) -> ContextPolicyKey {
        ContextPolicyKey::derive(self)
    }

    /// Input token trigger ceiling before applying any ephemeral 400 fallback cap.
    pub const fn base_input_limit_tokens(&self) -> usize {
        let trigger_cap = self.max_context_tokens / 100
            * (self.compression_trigger_percent as usize)
            + self.max_context_tokens % 100 * (self.compression_trigger_percent as usize) / 100;
        let output_cap =
            default_input_token_limit(self.max_context_tokens, self.runtime_max_output_tokens);
        let limit = if trigger_cap < output_cap {
            trigger_cap
        } else {
            output_cap
        };
        if limit == 0 { 1 } else { limit }
    }

    /// Effective input token ceiling including any ephemeral 400 fallback cap.
    pub const fn effective_input_limit_tokens(&self) -> usize {
        let base = self.base_input_limit_tokens();
        match self.ephemeral_input_limit_tokens {
            Some(cap) if cap < base => {
                if cap == 0 {
                    1
                } else {
                    cap
                }
            }
            _ => base,
        }
    }

    pub const fn low_watermark_tokens(&self) -> usize {
        let budget = self.history_context_tokens();
        budget - budget / 4
    }

    pub const fn history_context_tokens(&self) -> usize {
        self.effective_input_limit_tokens()
            .saturating_sub(self.request_overhead_tokens)
    }

    pub fn with_request_overhead_tokens(
        mut self,
        request_overhead_tokens: usize,
    ) -> Result<Self, ModelContextError> {
        self.request_overhead_tokens = request_overhead_tokens;
        if self.history_context_tokens() == 0 {
            return Err(ModelContextError::InvalidBudget(
                self.history_context_tokens(),
            ));
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelContextState {
    pub schema_version: u16,
    #[serde(default)]
    pub entries: Vec<ModelContextEntry>,
}

impl ModelContextState {
    /// Source message ids of every stored checkpoint fact.
    pub(crate) fn checkpoint_message_ids(&self) -> impl Iterator<Item = &str> {
        self.entries
            .iter()
            .filter_map(|entry| entry.checkpoint.as_ref())
            .flat_map(|checkpoint| checkpoint.v1().summary.all_source_message_ids())
    }

    /// Boundary message ids (`covered_from`, `covered_through`,
    /// `summary_omitted_through`, `unconsumed_tool_result_ids`) across all stored checkpoints.
    pub(crate) fn checkpoint_boundary_message_ids(&self) -> Vec<&str> {
        let mut ids = Vec::new();
        for entry in &self.entries {
            let Some(cp) = entry.checkpoint.as_ref().map(ContextCheckpoint::v1) else {
                continue;
            };
            ids.push(cp.covered_from_message_id.as_str());
            ids.push(cp.covered_through_message_id.as_str());
            if let Some(omitted) = cp.summary_omitted_through_message_id.as_deref() {
                ids.push(omitted);
            }
            for id in &cp.unconsumed_tool_result_ids {
                ids.push(id.as_str());
            }
        }
        ids
    }

    /// Active checkpoint for `policy_key`, if one is stored.
    pub(crate) fn checkpoint_for_key(
        &self,
        policy_key: &ContextPolicyKey,
    ) -> Option<&ContextCheckpointV1> {
        self.entries
            .iter()
            .find(|entry| &entry.policy_key == policy_key)
            .and_then(|entry| entry.checkpoint.as_ref())
            .map(ContextCheckpoint::v1)
    }

    /// Validate that the persisted context state matches the current schema.
    pub fn validate(&self) -> Result<(), ModelContextError> {
        validate_state(self)
    }
}

impl Default for ModelContextState {
    fn default() -> Self {
        Self {
            schema_version: MODEL_CONTEXT_STATE_SCHEMA_VERSION,
            entries: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelContextEntry {
    pub tools: tool_history::ToolHistory,
    pub policy_key: ContextPolicyKey,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub floor_group_head_message_id: Option<String>,
    /// When every current group is excluded, retain the same logical suffix
    /// boundary as "immediately after this immutable group head". Without this
    /// tail cursor, `None` would be indistinguishable from an untrimmed history
    /// and the next appended user turn would emit a duplicate trim notice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub floor_after_group_head_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<ContextCheckpoint>,
    pub last_used_session_version: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextNoticeKind {
    Refreshed,
    Restricted,
    Compacted,
    /// Automatic follow-ups stopped at the chain limit; the result is saved.
    AutomationLimit,
    /// The continuation after a permission decision was rejected and will not
    /// be retried; the owner may send a new message.
    ResumeStopped,
}

impl ContextNoticeKind {
    pub fn status(self) -> &'static str {
        match self {
            Self::Compacted => "context-compacted",
            Self::Refreshed => "context-refreshed",
            Self::Restricted => "context-restricted",
            Self::AutomationLimit => "automation-limit",
            Self::ResumeStopped => "resume-stopped",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextNotice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_message_id: Option<String>,
    pub id: String,
    pub turn_id: String,
    pub kind: ContextNoticeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_generation: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub covered_message_count: Option<u32>,
}

/// What a compaction notice can still show of its summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextSummaryLookup<'a> {
    Available(&'a ContextCheckpointV1),
    /// A later, larger generation was recorded after this notice.
    Superseded,
    /// The summary is no longer retained, for example after a model switch,
    /// retention cleanup or a context floor change.
    Unavailable,
}

/// Finds the summary created by one compaction. Generations count within one
/// model policy, so the compaction turn identifies the checkpoint.
pub fn context_summary_lookup<'a>(
    state: &'a ModelContextState,
    notices: &[ContextNotice],
    turn_id: &str,
    generation: u32,
) -> ContextSummaryLookup<'a> {
    if let Some(checkpoint) = state
        .entries
        .iter()
        .filter_map(|entry| entry.checkpoint.as_ref())
        .map(ContextCheckpoint::v1)
        .find(|checkpoint| {
            checkpoint.generation == generation && checkpoint.compressor.created_turn_id == turn_id
        })
    {
        return ContextSummaryLookup::Available(checkpoint);
    }
    let compacted = |notice: &&ContextNotice| notice.kind == ContextNoticeKind::Compacted;
    let Some(position) = notices.iter().position(|notice| {
        notice.kind == ContextNoticeKind::Compacted
            && notice.turn_id == turn_id
            && notice.checkpoint_generation == Some(generation)
    }) else {
        return ContextSummaryLookup::Unavailable;
    };
    if notices[position + 1..]
        .iter()
        .filter(compacted)
        .any(|notice| {
            notice
                .checkpoint_generation
                .is_some_and(|later| later > generation)
        })
    {
        ContextSummaryLookup::Superseded
    } else {
        ContextSummaryLookup::Unavailable
    }
}

impl ContextNotice {
    pub fn adjusted(turn_id: impl Into<String>, kind: ContextNoticeKind) -> Self {
        let turn_id = turn_id.into();
        Self {
            id: format!("{}:{turn_id}", kind.status()),
            created_at: None,
            after_message_id: None,
            turn_id,
            kind,
            checkpoint_generation: None,
            covered_message_count: None,
        }
    }

    pub fn compacted(
        turn_id: impl Into<String>,
        generation: u32,
        covered_message_count: u32,
    ) -> Self {
        let turn_id = turn_id.into();
        Self {
            id: format!("context-compacted:{turn_id}:{generation}"),
            created_at: None,
            after_message_id: None,
            turn_id,
            kind: ContextNoticeKind::Compacted,
            checkpoint_generation: Some(generation),
            covered_message_count: Some(covered_message_count),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelContextView {
    pub tools: tool_history::ToolHistory,
    pub notice_kind: Option<ContextNoticeKind>,
    pub messages: Vec<ChatMessage>,
    pub policy_key: ContextPolicyKey,
    pub floor_group_head_message_id: Option<String>,
    pub floor_advanced: bool,
}

#[derive(Debug)]
pub(crate) struct MessageGroup {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) cost: usize,
    pub(crate) replay_safe: bool,
    pub(crate) summary_eligible: bool,
    pub(crate) discard_only: bool,
}

pub(crate) fn validate_state(state: &ModelContextState) -> Result<(), ModelContextError> {
    if state.schema_version != MODEL_CONTEXT_STATE_SCHEMA_VERSION {
        return Err(ModelContextError::UnsupportedStateSchema(
            state.schema_version,
        ));
    }
    if state.entries.len() > MAX_CONTEXT_POLICY_ENTRIES {
        return Err(ModelContextError::TooManyPolicyEntries(state.entries.len()));
    }
    let mut keys = HashSet::new();
    for entry in &state.entries {
        if entry.floor_group_head_message_id.is_some()
            && entry.floor_after_group_head_message_id.is_some()
        {
            return Err(ModelContextError::AmbiguousPersistedFloor);
        }
        if !keys.insert(entry.policy_key.clone()) {
            return Err(ModelContextError::DuplicatePolicyEntry);
        }
    }
    Ok(())
}

pub(crate) fn upsert_entry(state: &mut ModelContextState, entry: ModelContextEntry) {
    if let Some(existing) = state
        .entries
        .iter_mut()
        .find(|existing| existing.policy_key == entry.policy_key)
    {
        *existing = entry;
        return;
    }
    if state.entries.len() == MAX_CONTEXT_POLICY_ENTRIES {
        let evict = state
            .entries
            .iter()
            .enumerate()
            .min_by(|(_, left), (_, right)| {
                (left.last_used_session_version, left.policy_key.as_str())
                    .cmp(&(right.last_used_session_version, right.policy_key.as_str()))
            })
            .map(|(index, _)| index)
            .expect("bounded list is non-empty");
        state.entries.remove(evict);
    }
    state.entries.push(entry);
}

/// End of the contiguous receipts owned by an assistant tool batch.
pub(crate) fn tool_group_end(conversation: &[ChatMessage], start: usize) -> usize {
    start
        + 1
        + conversation[start + 1..]
            .iter()
            .take_while(|m| m.role == ChatRole::Tool)
            .count()
}

pub(crate) fn group_messages(
    conversation: &[ChatMessage],
    source: &SourceContextKey,
) -> Result<Vec<MessageGroup>, ModelContextError> {
    let mut groups = Vec::new();
    let mut index = 0;
    while index < conversation.len() {
        let message = &conversation[index];
        if message.role == ChatRole::Tool {
            return Err(ModelContextError::OrphanToolResult(
                message.message_id.clone(),
            ));
        }
        if message.role == ChatRole::Assistant && !message.tool_calls.is_empty() {
            let start = index;
            index = tool_group_end(conversation, start);
            let expected: HashSet<&str> = conversation[start]
                .tool_calls
                .iter()
                .map(|call| call.id.as_str())
                .collect();
            let actual: HashSet<&str> = conversation[start + 1..index]
                .iter()
                .filter_map(|result| result.tool_call_id.as_deref())
                .collect();
            if expected != actual || actual.len() != index - start - 1 {
                return Err(ModelContextError::IncompleteToolGroup(
                    conversation[start].message_id.clone(),
                ));
            }
            let replay = classify_replay(&conversation[start], source);
            let cost = checked_cost_sum(conversation[start..index].iter().map(model_context_cost))?;
            groups.push(MessageGroup {
                start,
                end: index,
                cost,
                replay_safe: replay.replay_safe,
                summary_eligible: replay.summary_eligible,
                discard_only: replay.discard_only,
            });
            continue;
        }
        if message.replay_disposition.is_some() && message.role != ChatRole::Assistant {
            return Err(ModelContextError::UnexpectedReplayDisposition(
                message.message_id.clone(),
            ));
        }
        let replay = if message.replay_disposition.is_some() {
            classify_replay(message, source)
        } else {
            ReplayClassification {
                replay_safe: true,
                summary_eligible: true,
                discard_only: false,
            }
        };
        groups.push(MessageGroup {
            start: index,
            end: index + 1,
            cost: model_context_cost(message),
            replay_safe: replay.replay_safe,
            summary_eligible: replay.summary_eligible,
            discard_only: replay.discard_only,
        });
        index += 1;
    }
    debug_assert!(groups.iter().all(|group| group.start < group.end));
    Ok(groups)
}

pub(crate) fn checked_cost_sum(
    costs: impl IntoIterator<Item = usize>,
) -> Result<usize, ModelContextError> {
    costs.into_iter().try_fold(0usize, |sum, cost| {
        sum.checked_add(cost)
            .ok_or(ModelContextError::ContextCostOverflow)
    })
}

#[derive(Debug, Clone, Copy)]
struct ReplayClassification {
    replay_safe: bool,
    summary_eligible: bool,
    discard_only: bool,
}

fn classify_replay(message: &ChatMessage, source: &SourceContextKey) -> ReplayClassification {
    match message.replay_disposition.as_ref() {
        Some(ReplayDisposition::NotRequired { source_context_key }) => ReplayClassification {
            replay_safe: source_context_key == source,
            summary_eligible: true,
            discard_only: false,
        },
        Some(ReplayDisposition::Present { envelope }) if envelope.validate().is_err() => {
            ReplayClassification {
                replay_safe: false,
                summary_eligible: false,
                discard_only: true,
            }
        }
        Some(ReplayDisposition::Present { envelope }) => ReplayClassification {
            replay_safe: &envelope.source_context_key == source,
            summary_eligible: true,
            discard_only: false,
        },
        Some(ReplayDisposition::Unavailable { .. }) | None => ReplayClassification {
            replay_safe: false,
            summary_eligible: true,
            discard_only: false,
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelContextError {
    UnsupportedStateSchema(u16),
    TooManyPolicyEntries(usize),
    DuplicatePolicyEntry,
    AmbiguousPersistedFloor,
    UnsupportedStrategy,
    InvalidProfileRevision(i64),
    InvalidBudget(usize),
    MissingPersistedFloor(String),
    FloorRegression,
    OrphanToolResult(String),
    IncompleteToolGroup(String),
    UnexpectedReplayDisposition(String),
    InvalidProtectionReference(String),
    ProtectedStateTooLarge {
        cost: usize,
        high_watermark: usize,
    },
    ProtectedReplayUnsafe(String),
    NoCompressiblePrefix,
    CompressionInputTooLarge,
    ContextCostOverflow,
    SummaryTooLarge,
    InvalidCheckpoint(String),
    StaleCompressionPlan,
    ContextItemTooLarge {
        group_head_message_id: String,
        cost: usize,
        high_watermark: usize,
    },
}

impl std::fmt::Display for ModelContextError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedStateSchema(version) => {
                write!(f, "unsupported model context state version: {version}")
            }
            Self::TooManyPolicyEntries(count) => {
                write!(f, "model context state contains {count} policy entries")
            }
            Self::DuplicatePolicyEntry => f.write_str("duplicate model context policy entry"),
            Self::AmbiguousPersistedFloor => {
                f.write_str("model context entry contains two floor cursors")
            }
            Self::UnsupportedStrategy => f.write_str("unsupported model context strategy state"),
            Self::InvalidProfileRevision(revision) => {
                write!(f, "invalid context profile revision: {revision}")
            }
            Self::InvalidBudget(value) => write!(f, "invalid model context budget: {value}"),
            Self::MissingPersistedFloor(id) => {
                write!(f, "persisted model context floor no longer exists: {id}")
            }
            Self::FloorRegression => f.write_str("model context floor attempted to move backward"),
            Self::OrphanToolResult(id) => write!(f, "orphan tool result in conversation: {id}"),
            Self::IncompleteToolGroup(id) => {
                write!(f, "incomplete agent tool-call group: {id}")
            }
            Self::UnexpectedReplayDisposition(id) => {
                write!(f, "non-agent message carries replay disposition: {id}")
            }
            Self::InvalidProtectionReference(id) => {
                write!(
                    f,
                    "context protection references missing message/tool id: {id}"
                )
            }
            Self::ProtectedStateTooLarge {
                cost,
                high_watermark,
            } => write!(
                f,
                "protected model context costs {cost} bytes, above {high_watermark}"
            ),
            Self::ProtectedReplayUnsafe(id) => {
                write!(f, "protected model context group is not replay-safe: {id}")
            }
            Self::NoCompressiblePrefix => f.write_str("no safe model context prefix to compress"),
            Self::CompressionInputTooLarge => {
                f.write_str("model context compression input exceeds its hard limit")
            }
            Self::ContextCostOverflow => f.write_str("model context cost overflow"),
            Self::SummaryTooLarge => f.write_str("context summary exceeds its hard limit"),
            Self::InvalidCheckpoint(reason) => write!(f, "invalid context checkpoint: {reason}"),
            Self::StaleCompressionPlan => f.write_str("context compression plan is stale"),
            Self::ContextItemTooLarge {
                group_head_message_id,
                cost,
                high_watermark,
            } => write!(
                f,
                "latest model context group {group_head_message_id} costs {cost} bytes, above {high_watermark}"
            ),
        }
    }
}

impl std::error::Error for ModelContextError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::ToolCallRef;
    use crate::model_profile::WireProtocol;

    fn source(label: &str) -> SourceContextKey {
        SourceContextKey::derive(
            WireProtocol::OpenAiChatCompletions,
            label,
            "model:1",
            "test",
        )
    }

    fn policy(label: &str, high: usize) -> PinnedContextPolicy {
        PinnedContextPolicy::new(source(label), 1, high).unwrap()
    }

    fn user(id: &str, size: usize) -> ChatMessage {
        ChatMessage::text(id, ChatRole::User, "x".repeat(size))
    }

    fn tool_group(source: SourceContextKey) -> Vec<ChatMessage> {
        vec![
            ChatMessage::agent_tool_calls_with_replay(
                "a1",
                "",
                vec![ToolCallRef {
                    id: "c1".to_string(),
                    name: "read".to_string(),
                    arguments_json: "{}".to_string(),
                }],
                ReplayDisposition::NotRequired {
                    source_context_key: source,
                },
            ),
            ChatMessage::tool_result("t1", "c1", "ok"),
        ]
    }

    #[test]
    fn compression_targets_are_global_defaults_and_bounded_without_mutating_checkpoints() {
        let initial = PlatformContextPolicy::default();
        assert_eq!(initial.compression_history_target_percent, 50);
        assert_eq!(initial.compression_trigger_percent, 80);
        for target in [0, 100, 255] {
            assert!(initial.candidate(16384, target, 80).is_err());
        }
        for trigger in [0, 49, 96, 100] {
            assert!(initial.candidate(16384, 50, trigger).is_err());
        }
        for target in [1, 50, 99] {
            let saved = initial.candidate(16384, target, 75).unwrap();
            assert_eq!(
                saved.planning_options().compression_history_target_percent,
                target
            );
            assert_eq!(saved.planning_options().compression_trigger_percent, 75);
            assert_eq!(saved.revision, initial.revision + 1);
        }
        let mut value = serde_json::to_value(&initial).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .remove("compression_history_target_percent");
        value
            .as_object_mut()
            .unwrap()
            .remove("compression_trigger_percent");
        assert_eq!(
            serde_json::from_value::<PlatformContextPolicy>(value).unwrap(),
            initial
        );
    }

    #[test]
    fn ephemeral_input_limit_does_not_change_policy_key() {
        let base = PinnedContextPolicy::new(source("same"), 1, 128_000).unwrap();
        let capped = base.clone().with_ephemeral_input_limit_tokens(Some(64_000));
        assert_eq!(base.key(), capped.key());
        assert_eq!(capped.effective_input_limit_tokens(), 64_000);
        assert_eq!(base.effective_input_limit_tokens(), 102_400);
    }

    #[test]
    fn plain_agent_replay_obeys_source_shape_role_and_cost_guards() {
        let mut message = ChatMessage::text("answer", ChatRole::Assistant, "done");
        message.replay_disposition = Some(ReplayDisposition::Present {
            envelope: crate::replay::ProviderReplayEnvelope::new(
                crate::replay::ReplayCodec::OpenAiReasoningContent,
                source("same"),
                serde_json::json!("opaque reasoning"),
            ),
        });
        let groups = group_messages(std::slice::from_ref(&message), &source("same")).unwrap();
        assert!(groups[0].replay_safe);
        assert!(
            groups[0].cost
                > model_context_cost(&ChatMessage::text("answer", ChatRole::Assistant, "done"))
        );
        assert!(
            !group_messages(std::slice::from_ref(&message), &source("other")).unwrap()[0]
                .replay_safe
        );
        message.role = ChatRole::User;
        assert!(matches!(
            group_messages(std::slice::from_ref(&message), &source("same")),
            Err(ModelContextError::UnexpectedReplayDisposition(_))
        ));
        message.role = ChatRole::Assistant;
        if let Some(ReplayDisposition::Present { envelope }) = &mut message.replay_disposition {
            envelope.payload = serde_json::json!([]);
        }
        let groups = group_messages(&[message], &source("same")).unwrap();
        assert!(!groups[0].replay_safe);
        assert!(!groups[0].summary_eligible);
        assert!(groups[0].discard_only);
    }

    #[test]
    fn per_step_request_overhead_reduces_history_without_changing_policy_identity() {
        let base = policy("overhead", MIN_MODEL_CONTEXT_TOKENS * 2);
        let key = base.key();
        let reserved = base
            .clone()
            .with_request_overhead_tokens(MIN_MODEL_CONTEXT_TOKENS)
            .unwrap();
        assert_eq!(reserved.key(), key);
        assert_eq!(
            reserved.history_context_tokens(),
            reserved
                .effective_input_limit_tokens()
                .saturating_sub(MIN_MODEL_CONTEXT_TOKENS)
        );

        let conversation = vec![
            user("old", MIN_MODEL_CONTEXT_TOKENS * 4),
            user("new", 512 * 4),
        ];
        let state = ModelContextState::default();
        let plan = plan_model_context(&conversation, &state, &reserved, 1);
        assert!(!matches!(plan, Ok(ContextBuildPlan::Ready(_))));
        assert!(state.entries.is_empty());
    }

    #[test]
    fn pressure_never_advances_floor_without_a_checkpoint() {
        let policy = policy("same", MIN_MODEL_CONTEXT_TOKENS * 6);
        let state = ModelContextState::default();
        let conversation = vec![
            user("old", MIN_MODEL_CONTEXT_TOKENS * 16),
            user("new", MIN_MODEL_CONTEXT_TOKENS * 12),
        ];
        assert!(matches!(
            plan_model_context(&conversation, &state, &policy, 1),
            Ok(ContextBuildPlan::NeedsCompression(_))
        ));
        assert!(state.entries.is_empty());
        let short = &conversation[..1];
        let ContextBuildPlan::Ready(ready) = plan_model_context(short, &state, &policy, 2).unwrap()
        else {
            panic!("under budget")
        };
        assert_eq!(ready.view.messages, short);
        assert!(!ready.view.floor_advanced);
    }

    #[test]
    fn context_entries_are_bounded_and_deterministically_evicted() {
        let conversation = vec![user("u1", 10)];
        let mut state = ModelContextState::default();
        for revision in 1..=9 {
            let mut policy = policy("same", MIN_MODEL_CONTEXT_TOKENS);
            policy.profile_revision = revision;
            let ContextBuildPlan::Ready(ready) =
                plan_model_context(&conversation, &state, &policy, revision).unwrap()
            else {
                panic!()
            };
            state = ready.next_state;
        }
        assert_eq!(state.entries.len(), MAX_CONTEXT_POLICY_ENTRIES);
        assert!(
            state
                .entries
                .iter()
                .all(|entry| entry.last_used_session_version >= 2)
        );
    }

    #[test]
    fn platform_policy_defaults_to_summary_revision_zero_and_revision_is_keyed() {
        let platform = PlatformContextPolicy::default();
        assert_eq!(platform.summary_max_output_tokens, 16_384);
        assert_eq!(
            platform.schema_version,
            PLATFORM_CONTEXT_POLICY_SCHEMA_VERSION
        );
        assert_eq!(platform.revision, 0);
        let zero =
            PinnedContextPolicy::checkpoint_summary(source("same"), 1, MIN_MODEL_CONTEXT_TOKENS, 0)
                .unwrap();
        let one =
            PinnedContextPolicy::checkpoint_summary(source("same"), 1, MIN_MODEL_CONTEXT_TOKENS, 1)
                .unwrap();
        assert_ne!(zero.key(), one.key());
        let larger = PlatformContextPolicy::default()
            .candidate(32768, 50, 80)
            .unwrap();
        let frozen = larger
            .pin(source("same"), 1, MIN_MODEL_CONTEXT_TOKENS)
            .unwrap();
        assert_eq!(frozen.summary_max_output_tokens, 32768);
        assert_ne!(frozen.key(), one.key());
        assert!(larger.candidate(0, 50, 80).is_err());
        let window = platform.candidate(4096, 50, 80).unwrap();
        assert_eq!(window.revision, 1);
        let pinned = window
            .pin(source("same"), 1, MIN_MODEL_CONTEXT_TOKENS)
            .unwrap();
        assert_ne!(pinned.key(), zero.key());
        let mut invalid = platform.clone();
        invalid.schema_version += 1;
        assert!(
            invalid
                .pin(source("same"), 1, MIN_MODEL_CONTEXT_TOKENS)
                .is_err()
        );
        invalid = platform;
        invalid.revision = u64::MAX;
        assert!(invalid.candidate(4096, 50, 80).is_err());
    }

    #[test]
    fn context_cost_accumulation_fails_closed_on_overflow() {
        assert_eq!(
            checked_cost_sum([usize::MAX, 1]),
            Err(ModelContextError::ContextCostOverflow)
        );
    }

    #[test]
    fn versioned_context_state_rejects_unknown_fields() {
        assert!(
            serde_json::from_value::<ModelContextState>(serde_json::json!({
                "schema_version": MODEL_CONTEXT_STATE_SCHEMA_VERSION,
                "entries": [],
                "future_state": true
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<ModelContextState>(serde_json::json!({
                "schema_version": MODEL_CONTEXT_STATE_SCHEMA_VERSION,
                "entries": [{
                    "policy_key": "v1:test",
                    "strategy": "window",
                    "last_used_session_version": 1,
                    "future_entry": true
                }]
            }))
            .is_err()
        );
    }

    #[test]
    fn context_summary_is_grouped_with_raw_suffix() {
        let source = source("same");
        let mut conversation = vec![user("old", 10)];
        conversation.extend(tool_group(source.clone()));
        conversation.push(user("recent", 10));

        // A checkpoint may cover through the complete tool group, then prepend one
        // synthetic summary to the untouched raw suffix.
        let raw_suffix = conversation[3..].to_vec();
        let mut future_view = vec![ChatMessage::context_summary(
            "checkpoint:future",
            "The user asked for a diagnosis; one read-only inspection completed.",
        )];
        future_view.extend(raw_suffix);
        let groups = group_messages(&future_view, &source).unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(future_view[0].role, ChatRole::ContextSummary);
        assert!(model_context_cost(&future_view[0]) > future_view[0].text.len());
    }
}

mod compatibility;
pub use compatibility::{adopt_compatible_checkpoint, adopt_compatible_checkpoint_with_archive};
pub(crate) use compatibility::{group_messages_for_policy, project_portable_replay};
