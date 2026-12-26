//! Logical tool disclosure history shared by the host protocol adapters.
use crate::{
    capability_disclosure::LOAD_CAPABILITY_DETAILS_TOOL_NAME as LOAD,
    chat::{ChatMessage, ChatRole},
    model_context::{ContextCheckpointV1, ContextPolicyKey, PinnedContextPolicy},
    model_profile::WireProtocol,
    seam::ModelRequest,
    session::PersistedAgentSession,
};
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// One admitted call and the definitions first exposed through its result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadedTools {
    pub batch_id: String,
    pub call_id: String,
    pub message_id: String,
    pub names: Vec<String>,
    /// Regenerated from the authoritative fragment table, never stored.
    #[serde(skip)]
    pub guidance: String,
}

/// Names refer only to definitions in the current admitted request.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeTools {
    #[serde(skip)]
    pub search: bool,
    #[serde(skip)]
    pub boundary: Option<String>,
    /// A policy change can reuse the last committed source view.
    #[serde(skip)]
    pub previous_key: Option<ContextPolicyKey>,
    pub initial: Vec<String>,
    pub results: Vec<LoadedTools>,
    #[serde(skip)]
    pub added: usize,
    #[serde(skip)]
    pub reason: Option<&'static str>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ToolView {
    key: ContextPolicyKey,
    source: crate::replay::SourceContextKey,
    profile_revision: i64,
    contract: crate::model_profile::ReasoningContract,
    checkpoint: Option<String>,
    remaining_tokens: Option<usize>,
    baseline: String,
    response_id: String,
    versions: Versions,
    projection: Option<NativeTools>,
}

impl ToolView {
    pub(crate) fn native(&self) -> bool {
        self.projection.is_some()
    }

    pub(crate) fn source(&self) -> &crate::replay::SourceContextKey {
        &self.source
    }

    pub(crate) fn response_id(&self) -> &str {
        &self.response_id
    }

    pub(crate) fn baseline(&self) -> &str {
        &self.baseline
    }
}

/// Budget owned by the model response that produced a pending load call.
/// A resumed batch keeps the same baseline even after a host restart.
pub(crate) struct LoadBudget<'a> {
    pub search: bool,
    previous: &'a ToolView,
    batch: &'a [ChatMessage],
    measure: &'a dyn Fn(&mut ModelRequest) -> Option<usize>,
}

pub(crate) fn load_budget<'a>(
    session: &'a PersistedAgentSession,
    response_id: &str,
    policy: &PinnedContextPolicy,
    measure: &'a dyn Fn(&mut ModelRequest) -> Option<usize>,
) -> Option<LoadBudget<'a>> {
    let previous = session
        .tool_views
        .iter()
        .find(|view| view.response_id == response_id && view.projection.is_some())?;
    let index = session
        .conversation
        .iter()
        .rposition(|msg| msg.message_id == response_id)?;
    Some(LoadBudget {
        search: policy.wire_protocol == Some(WireProtocol::OpenAiResponses),
        previous,
        batch: &session.conversation[index..],
        measure,
    })
}

/// Only charge elements appended to the already open history and tools arrays.
/// The existing model header, instructions and declarations are in the baseline.
pub fn appended_context_tokens(mut body: serde_json::Value) -> usize {
    let (full, full_images) = crate::token_estimate::value_token_counts(&body);
    let mut separators = 0usize;
    for key in ["messages", "input", "tools"] {
        if let Some(array) = body.get_mut(key).and_then(serde_json::Value::as_array_mut)
            && !array.is_empty()
        {
            separators += 1;
            array.clear();
        }
    }
    let (empty, empty_images) = crate::token_estimate::value_token_counts(&body);
    let delta = crate::token_estimate::TokenCountWriter {
        ascii_bytes: full
            .ascii_bytes
            .saturating_sub(empty.ascii_bytes)
            .saturating_add(separators),
        non_ascii_bytes: full.non_ascii_bytes.saturating_sub(empty.non_ascii_bytes),
    };
    delta
        .finish()
        .saturating_add(full_images.saturating_sub(empty_images))
}

impl LoadBudget<'_> {
    /// Re-render the known batch from its issuing response. This includes
    /// previous results across approval pauses, without caching a copy of them.
    pub fn check(
        &self,
        context: &crate::capability_disclosure::CapabilityLoadContext<'_>,
        projection: &crate::capability_disclosure::CapabilityDisclosureProjection,
        names: &[String],
        call_id: &str,
        receipt: &str,
    ) -> Result<(), crate::capability_disclosure::CapabilityDisclosureError> {
        use crate::capability_disclosure::CapabilityDisclosureError as Error;
        let Some(remaining_tokens) = self.previous.remaining_tokens else {
            return Ok(());
        };
        let maximum = remaining_tokens;
        let mut tools = Vec::new();
        for name in names {
            if self.previous.versions.contains_key(name)
                || !projection.active_working_set.contains(name)
            {
                continue;
            }
            if let Some(tool) = context
                .callable_tools
                .iter()
                .chain(context.deferred_builtin_tools)
                .find(|tool| tool.name() == name)
            {
                tools.push(tool.spec.clone());
            }
        }
        if tools.is_empty() {
            return Ok(());
        }
        let invalid = || Error::InvalidLoad("cannot project the current tool batch".into());
        let mut messages = self.batch.to_vec();
        let mut result = ChatMessage::tool_result_from(
            format!("candidate-{call_id}"),
            call_id,
            &crate::model_content::ModelContent::server_text(receipt.to_owned()),
            messages[0].data_envelope.as_ref(),
            crate::model_message_labels::ServerResultSource::DescribeTools,
        )
        .map_err(|_| invalid())?;
        result.tool_ok = Some(true);
        result.tool_status = Some(desk_agent_protocol::agent_event::ToolStatus::Completed);
        messages.push(result);
        let mut missing = tools.iter().map(|t| t.name.clone()).collect();
        let mut results = additions(&messages, &self.previous.response_id, &mut missing);
        let mut seen = self
            .previous
            .versions
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        for result in &mut results {
            result.guidance = crate::ai_agent::additional_guidance(&seen, &result.names);
            seen.extend(result.names.iter().map(String::as_str));
        }
        let mut request =
            ModelRequest::text_only(messages, crate::prompt::ResponseFormatSpec::None);
        request.pinned_source_context_key = Some(self.previous.source.clone());
        request.native_tools = Some(Box::new(NativeTools {
            search: self.search,
            initial: missing.into_iter().collect(),
            results,
            ..Default::default()
        }));
        request.tools = tools;
        let actual = (self.measure)(&mut request).ok_or_else(invalid)?;
        if actual > maximum {
            return Err(Error::AdvertisedToolsTooLarge { actual, maximum });
        }
        Ok(())
    }
}

/// Freeze the entry choice on first accepted model output for this source.
/// Signed turns cannot rebuild a revoked definition or an expired runtime tail.
pub(crate) fn enabled(
    session: &PersistedAgentSession,
    policy: &PinnedContextPolicy,
    has_entry: bool,
) -> bool {
    if !policy
        .wire_protocol
        .is_some_and(|wire| wire.supports_native_tool_loading(policy.anthropic_prefix_binding))
    {
        return false;
    }
    source_view(session, policy).map_or(policy.native_tool_loading && has_entry, ToolView::native)
}

// A checkpoint policy describes history retention, not which discovery
// protocol the gateway was configured to use when the source was opened.
fn source_view<'a>(
    session: &'a PersistedAgentSession,
    policy: &PinnedContextPolicy,
) -> Option<&'a ToolView> {
    session.tool_views.iter().rev().find(|view| {
        view.source == policy.source_context_key
            && view.profile_revision == policy.profile_revision
            && view.contract == policy.reasoning_contract
    })
}

type Versions = BTreeMap<String, String>;

fn versions(request: &ModelRequest) -> Versions {
    use sha2::{Digest, Sha256};
    let mut tools = request.tools.clone();
    crate::ui_model_ids::project_outbound_tools(&mut tools, &request.custom_redaction);
    tools
        .into_iter()
        .map(|spec| {
            let revision =
                Sha256::digest(serde_json::to_vec(&spec).expect("tool definitions serialize"));
            (spec.name, format!("{revision:x}"))
        })
        .collect()
}

/// Assign only newly exposed definitions to successful calls in the current batch.
/// A receipt's cumulative list is not the set requested by that call.
fn additions(
    messages: &[ChatMessage],
    response_id: &str,
    missing: &mut BTreeSet<String>,
) -> Vec<LoadedTools> {
    let Some(index) = messages.iter().rposition(|message| {
        message.message_id == response_id && message.role == ChatRole::Assistant
    }) else {
        return vec![];
    };
    let mut results = Vec::new();
    for call in messages[index]
        .tool_calls
        .iter()
        .filter(|call| call.name == LOAD)
    {
        let Some(result) = messages[index + 1..].iter().find(|message| {
            message.role == ChatRole::Tool
                && message.tool_call_id.as_deref() == Some(call.id.as_str())
                && message.tool_ok == Some(true)
        }) else {
            continue;
        };
        let Ok(input) = serde_json::from_str::<serde_json::Value>(&call.arguments_json) else {
            continue;
        };
        let Some(requested) = input["tool_names"].as_array() else {
            continue;
        };
        let mut names = requested
            .iter()
            .filter_map(|v| v.as_str())
            .filter_map(|n| missing.take(n))
            .collect::<Vec<_>>();
        if !names.is_empty() {
            names.sort();
            results.push(LoadedTools {
                batch_id: response_id.into(),
                call_id: call.id.clone(),
                message_id: result.message_id.clone(),
                names,
                guidance: String::new(),
            });
        }
    }
    results
}

fn project(
    previous: Option<&ToolView>,
    current: &Versions,
    checkpoint: Option<&str>,
    messages: &[ChatMessage],
    search: bool,
) -> NativeTools {
    let rebuild = |reason| NativeTools {
        initial: current.keys().cloned().collect(),
        reason: Some(reason),
        ..NativeTools::default()
    };
    let Some(previous) = previous else {
        return rebuild("initial");
    };
    if previous.checkpoint.as_deref() != checkpoint {
        return rebuild("compaction");
    }
    let Some(mut next) = previous.projection.clone() else {
        return rebuild("initial");
    };
    next.reason = None;
    next.added = 0;
    if next.results.iter().any(|result| {
        !messages.iter().any(|message| {
            message.message_id == result.message_id
                && message.tool_call_id.as_ref() == Some(&result.call_id)
        })
    }) {
        return rebuild("compaction");
    }
    if previous
        .versions
        .iter()
        .any(|(name, version)| current.get(name).is_some_and(|v| v != version))
    {
        return rebuild("changed");
    }
    if previous
        .versions
        .keys()
        .any(|name| !current.contains_key(name))
    {
        if !search || next.initial.iter().any(|name| !current.contains_key(name)) {
            return rebuild("removed");
        }
        for result in &mut next.results {
            result.names.retain(|name| current.contains_key(name));
        }
        next.results.retain(|r| !r.names.is_empty());
        next.reason = Some("removed");
    }
    let mut missing = current
        .keys()
        .filter(|name| !previous.versions.contains_key(*name))
        .cloned()
        .collect::<BTreeSet<_>>();
    if !missing.is_empty() {
        next.added = missing.len();
        let loaded = additions(messages, &previous.response_id, &mut missing);
        if !missing.is_empty()
            || loaded.iter().any(|item| {
                next.results
                    .iter()
                    .any(|prior| prior.call_id == item.call_id)
            })
        {
            return rebuild("implicit");
        }
        next.results.extend(loaded);
    }
    let mut seen = next.initial.iter().map(String::as_str).collect::<Vec<_>>();
    for result in &mut next.results {
        result.guidance = crate::ai_agent::additional_guidance(&seen, &result.names);
        seen.extend(result.names.iter().map(String::as_str));
    }
    next
}

impl NativeTools {
    /// Declaration order is independent of host selection order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.initial
            .iter()
            .chain(
                self.results
                    .chunk_by(|a, b| a.batch_id == b.batch_id)
                    .flat_map(|batch| {
                        let mut names = batch
                            .iter()
                            .flat_map(|result| &result.names)
                            .collect::<Vec<_>>();
                        names.sort_unstable();
                        names
                    }),
            )
            .map(String::as_str)
    }

    pub(crate) fn seed(
        search: bool,
        tools: &[crate::chat::ToolSpec],
        session: &PersistedAgentSession,
        policy: &PinnedContextPolicy,
    ) -> Box<Self> {
        Box::new(Self {
            previous_key: source_view(session, policy).map(|view| view.key.clone()),
            search,
            initial: tools.iter().map(|t| t.name.clone()).collect(),
            ..Self::default()
        })
    }
}

/// Rehearsal and final preparation both call this after inserting the active history.
pub(crate) fn assemble(
    request: &mut ModelRequest,
    session: &PersistedAgentSession,
    key: &ContextPolicyKey,
    checkpoint: Option<&ContextCheckpointV1>,
) {
    let Some(seed) = request.native_tools.take() else {
        return;
    };
    let previous = session
        .tool_views
        .iter()
        .find(|v| &v.key == seed.previous_key.as_ref().unwrap_or(key));
    let boundary = checkpoint.map(|cp| cp.covered_through_message_id.as_str());
    let mut next = project(
        previous,
        &versions(request),
        boundary,
        &request.messages,
        seed.search,
    );
    next.search = seed.search;
    next.boundary = boundary.map(str::to_owned);
    if let Some(system) = request.messages.first_mut() {
        crate::ai_agent::native_instructions(system, &seed.initial, &next.initial, seed.search);
    }
    request.native_tools = Some(Box::new(next));
}

pub(crate) fn candidate(
    policy: &PinnedContextPolicy,
    request: &ModelRequest,
) -> Option<Box<ToolView>> {
    if !policy.preserve_history
        || !matches!(
            policy.wire_protocol,
            Some(WireProtocol::AnthropicMessages | WireProtocol::OpenAiResponses)
        )
    {
        return None;
    }
    let projection = request.native_tools.as_deref().cloned();
    Some(Box::new(ToolView {
        key: policy.key(),
        source: policy.source_context_key.clone(),
        profile_revision: policy.profile_revision,
        contract: policy.reasoning_contract,
        checkpoint: projection.as_ref().and_then(|p| p.boundary.clone()),
        remaining_tokens: request.preparation.as_ref().map(|p| {
            policy
                .effective_input_limit_tokens()
                .saturating_sub(p.estimated_input_tokens)
        }),
        baseline: String::new(),
        response_id: String::new(),
        versions: if projection.is_some() {
            versions(request)
        } else {
            Versions::new()
        },
        projection,
    }))
}

pub(crate) fn commit(
    session: &mut PersistedAgentSession,
    candidate: Option<Box<ToolView>>,
    response_id: &str,
) {
    let Some(mut view) = candidate else {
        return;
    };
    view.response_id = response_id.to_owned();
    view.baseline = view.response_id.clone();
    let stable = view.projection.as_ref().is_some_and(|p| p.reason.is_none());
    if let Some(projection) = &mut view.projection {
        projection.added = 0;
        projection.reason = None;
        projection.search = false;
        projection.boundary = None;
        for result in &mut projection.results {
            result.guidance = String::new();
        }
    }
    if stable
        && let Some(prior) = session.tool_views.iter().rev().find(|prior| {
            prior.source == view.source
                && prior.profile_revision == view.profile_revision
                && prior.contract == view.contract
        })
    {
        view.baseline = prior.baseline.clone();
    }
    session.tool_views.retain(|v| {
        v.key != view.key
            && session
                .model_context_state
                .entries
                .iter()
                .any(|entry| entry.policy_key == v.key)
    });
    session.tool_views.push(*view);
}

/// Retain provider history while a policy for that source can still replay it.
/// Compare real message boundaries, including checkpoints adopted across policies.
pub(crate) fn replay_needed(session: &PersistedAgentSession, index: usize) -> bool {
    let Some(source) = session.conversation[index]
        .replay_disposition
        .as_ref()
        .and_then(crate::replay::ReplayDisposition::source_context_key)
    else {
        return false;
    };
    session
        .tool_views
        .iter()
        .filter(|view| &view.source == source)
        .any(|view| {
            let Some(entry) = session
                .model_context_state
                .entries
                .iter()
                .find(|entry| entry.policy_key == view.key)
            else {
                return false;
            };
            let covered = entry
                .checkpoint
                .as_ref()
                .map(|checkpoint| checkpoint.v1().covered_through_message_id.as_str());
            covered.is_none_or(|boundary| {
                !session.conversation[index..]
                    .iter()
                    .any(|message| message.message_id == boundary)
            })
        })
}

/// Return the host's projection order. Keep results in their original batch
/// and move any intervening owner text after all the replies.
pub fn message_groups(request: &ModelRequest) -> Vec<Vec<&ChatMessage>> {
    let merge = request.native_tools.is_some();
    let mut groups: Vec<Vec<&ChatMessage>> = Vec::new();
    let mut batch = None;
    for message in &request.messages {
        match message.role {
            ChatRole::System => continue,
            ChatRole::Assistant => {
                batch = (merge && !message.tool_calls.is_empty()).then_some(groups.len() + 1);
            }
            ChatRole::Tool if let Some(index) = batch => {
                if groups
                    .get(index)
                    .is_some_and(|group| group[0].role == ChatRole::Tool)
                {
                    groups[index].push(message);
                } else {
                    groups.insert(index, vec![message]);
                }
                continue;
            }
            _ => {}
        }
        groups.push(vec![message]);
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::ToolCallRef;
    use serde_json::json;

    fn versions_for(names: &[&str]) -> Versions {
        names
            .iter()
            .map(|name| (name.to_string(), "v1".into()))
            .collect()
    }

    fn baseline(versions: Versions, projection: NativeTools) -> ToolView {
        let source =
            crate::replay::SourceContextKey::derive(WireProtocol::AnthropicMessages, "a", "x", "y");
        let key = PinnedContextPolicy::new(source.clone(), 1, crate::MIN_MODEL_CONTEXT_TOKENS)
            .unwrap()
            .key();
        ToolView {
            source,
            profile_revision: 1,
            contract: Default::default(),
            key,
            versions,
            projection: Some(projection),
            baseline: "a".into(),
            checkpoint: None,
            remaining_tokens: None,
            response_id: "a".into(),
        }
    }

    fn history() -> Vec<ChatMessage> {
        let mut calls = vec![];
        let mut history = vec![];
        for (id, requested, ok) in [
            ("reject", vec!["a"], false),
            ("first", vec!["z", "q", "s", "w"], true),
            ("second", vec!["q", "d", "b", "c", "a"], true),
        ] {
            calls.push(ToolCallRef {
                id: id.into(),
                name: LOAD.into(),
                arguments_json: json!({"tool_names":requested}).to_string(),
            });
            let mut result = ChatMessage::tool_result(
                format!("result-{id}"),
                id,
                r#"{"loaded":["a","b","c","d","q","s","w","z"]}"#,
            );
            result.tool_ok = Some(ok);
            history.push(result);
        }
        history.insert(0, ChatMessage::agent_tool_calls("a", "", calls));
        history
    }

    #[test]
    fn rejected_native_load_does_not_change_focus_or_advertised_tools() {
        use crate::capability_disclosure::{
            CapabilityDisclosureState, CapabilityLoadContext, apply_offered_load,
        };
        let registry = crate::ai_agent::ai_agent_provider_registry();
        let deferred = crate::schedule::proposal::registry();
        let context = CapabilityLoadContext {
            registry: &registry,
            inventory: &[],
            max_context_tokens: 65_536,
            callable_tools: &[],
            permission_candidates: &[],
            deferred_builtin_tools: &deferred,
        };
        let call = crate::chat::ToolCall {
            id: "call".into(),
            name: LOAD.into(),
            arguments_json: r#"{"tool_names":["request_scheduled_task"]}"#.into(),
        };
        for search in [true, false] {
            let mut state = CapabilityDisclosureState::default();
            let mut previous = baseline(versions_for(&[LOAD]), NativeTools::default());
            let batch = [ChatMessage::agent_tool_calls(
                "a",
                "",
                vec![ToolCallRef {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    arguments_json: call.arguments_json.clone(),
                }],
            )];
            let measure = |request: &mut ModelRequest| {
                assert_eq!(request.messages.len(), 2);
                assert_eq!(
                    request.native_tools.as_ref().unwrap().results[0].names,
                    ["request_scheduled_task"]
                );
                Some(2048)
            };
            previous.remaining_tokens = Some(2047);
            let error = apply_offered_load(
                &call,
                &mut state,
                1,
                &context,
                Some(LoadBudget {
                    search,
                    previous: &previous,
                    batch: &batch,
                    measure: &measure,
                }),
            )
            .unwrap_err();
            assert!(error.message.contains("working_set_changed"));
            assert_eq!(state, CapabilityDisclosureState::default());
            previous.remaining_tokens = Some(2048);
            apply_offered_load(
                &call,
                &mut state,
                1,
                &context,
                Some(LoadBudget {
                    search,
                    previous: &previous,
                    batch: &batch,
                    measure: &measure,
                }),
            )
            .unwrap();
            assert_eq!(state.loaded_tool_names, ["request_scheduled_task"]);
        }
    }

    #[test]
    fn batch_ownership_order_replay_and_rebuild_are_stable() {
        let initial = versions_for(&[LOAD, "m1", "m2", "m3", "m4", "m5", "m6", "m7"]);
        let prior = baseline(initial.clone(), project(None, &initial, None, &[], false));
        let mut current = initial;
        current.extend(versions_for(&["a", "b", "c", "d", "q", "s", "w", "z"]));
        let messages = history();
        let loaded = project(Some(&prior), &current, None, &messages, false);
        assert_eq!(loaded.added, 8);
        assert_eq!(loaded.initial.len(), 8);
        assert_eq!(loaded.results.len(), 2);
        assert_eq!(loaded.results[0].names, ["q", "s", "w", "z"]);
        assert_eq!(loaded.results[1].names, ["a", "b", "c", "d"]);
        assert_eq!(
            loaded.names().skip(8).collect::<Vec<_>>(),
            ["a", "b", "c", "d", "q", "s", "w", "z"]
        );
        let mut state = baseline(current.clone(), loaded.clone());
        for _ in 0..4 {
            let wire = serde_json::to_string(&state).unwrap();
            state = serde_json::from_str(&wire).unwrap();
            let stable = project(Some(&state), &current, None, &messages, false);
            assert_eq!(stable.added, 0);
            assert_eq!(stable.reason, None);
            assert_eq!(stable.results, loaded.results);
            state = baseline(current.clone(), stable);
        }
        let mut shrunk = current.clone();
        shrunk.remove("a");
        let revoked = project(Some(&state), &shrunk, None, &messages, false);
        assert_eq!(revoked.initial.len(), 15);
        assert!(revoked.results.is_empty());
        assert_eq!(revoked.reason, Some("removed"));
        let after = baseline(shrunk.clone(), revoked);
        assert_eq!(
            project(Some(&after), &shrunk, None, &messages, false).reason,
            None
        );
        let selective = project(Some(&state), &shrunk, None, &messages, true);
        assert_eq!(selective.initial.len(), 8);
        assert_eq!(selective.names().count(), 15);
        assert_eq!(selective.results[1].names, ["b", "c", "d"]);
        let mut after = baseline(shrunk.clone(), selective);
        after.response_id = "cross-source".into();
        assert_eq!(
            project(Some(&after), &shrunk, None, &messages, true).reason,
            None
        );
        assert_eq!(
            project(Some(&after), &current, None, &messages, true).reason,
            Some("implicit")
        );
        assert_eq!(
            project(Some(&state), &current, Some("covered"), &messages, false).reason,
            Some("compaction")
        );
        assert_eq!(
            project(Some(&state), &current, None, &[], false).reason,
            Some("compaction")
        );
        current.insert("d".into(), "v2".into());
        assert_eq!(
            project(Some(&state), &current, None, &messages, false).reason,
            Some("changed")
        );
    }

    #[test]
    fn deferred_definition_changes_start_at_the_first_reference_and_history_anchor_uses_the_group()
    {
        use crate::prompt_cache::{apply_anthropic, observe};
        let source =
            crate::replay::SourceContextKey::derive(WireProtocol::AnthropicMessages, "a", "x", "y");
        let mut messages = history();
        messages.push(ChatMessage::system_event(
            crate::runtime_context::MESSAGE_ID,
            "runtime",
        ));
        let mut request =
            ModelRequest::text_only(messages, crate::prompt::ResponseFormatSpec::None);
        request.native_tools = Some(Box::default());
        let mut body = json!({
            "system":"rules","tools":[{"name":LOAD},{"name":"z","defer_loading":true,"description":"v1"}],
            "messages":[
                {"role":"assistant","content":[{"type":"tool_use","id":"first"}]},
                {"role":"user","content":[
                    {"type":"tool_result","tool_use_id":"reject","content":"sorry"},
                    {"type":"tool_result","tool_use_id":"first","content":[{"type":"tool_reference","tool_name":"z"}]},
                    {"type":"tool_result","tool_use_id":"second","content":"other"}
                ]},
                {"role":"user","content":"runtime"}
            ]
        });
        apply_anthropic(
            &mut body,
            &request,
            &json!({"prompt_cache":{"mode":"anthropic_explicit","cache_history":true}}),
        );
        assert_eq!(
            body["messages"][1]["content"][2]["cache_control"]["type"],
            "ephemeral"
        );
        assert_eq!(body["messages"][2]["content"], "runtime");
        let first = observe(&mut body, None, b"key", &source).unwrap();
        let mut changed = body.clone();
        changed["tools"][1]["description"] = json!("v2");
        let next = observe(&mut changed, Some(&first), b"key", &source).unwrap();
        assert_eq!(next.common_prefix_blocks, 4);
        assert_eq!(changed["messages"], body["messages"]);
        let mut cold = body.clone();
        cold["tools"].as_array_mut().unwrap().pop();
        cold["messages"].as_array_mut().unwrap().truncate(1);
        let prefix = observe(&mut cold, None, b"key", &source).unwrap();
        let appended = observe(&mut body, Some(&prefix), b"key", &source).unwrap();
        assert_eq!(appended.common_prefix_blocks, prefix.blocks.len());
    }
}
