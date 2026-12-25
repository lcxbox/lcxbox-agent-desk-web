//! Stable model references to authoritative results. Hashes remain native evidence.

use crate::chat::{ChatMessage, ChatRole, ToolCallRef, ToolSpec};
use desk_agent_protocol::{
    AgentError, AgentErrorKind,
    communication::CommunicationDraftHandoff,
    computer_use::{
        ComputerActionCompleted, ComputerActionOutput, ComputerActionResultClass,
        CreatedFileArtifactOutput,
    },
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Read-only business-record locators, never model aliases or source proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultLocator {
    pub message_id: String,
    pub call_id: String,
    pub handoff_id: Option<String>,
    pub(crate) replay: crate::model_context::tool_history::Replay,
    pub(crate) literal_pipe: bool,
    pub(crate) search: Option<crate::file_handles::search_view::Selection>,
    pub(crate) text_read: Option<crate::provider_preflight::text_file::read_window::ReadMode>,
    pub(crate) review_evidence: Option<String>,
    pub web_source_ordinals: Vec<(String, String)>,
}

pub(crate) struct LocatorIndex<'a> {
    by_message_id: std::collections::HashMap<&'a str, &'a ResultLocator>,
    unique_by_call_id: std::collections::HashMap<&'a str, Option<&'a ResultLocator>>,
}

impl<'a> LocatorIndex<'a> {
    pub(crate) fn new(locators: &'a [ResultLocator]) -> Self {
        let mut by_message_id = std::collections::HashMap::with_capacity(locators.len());
        let mut unique_by_call_id: std::collections::HashMap<&'a str, Option<&'a ResultLocator>> =
            std::collections::HashMap::with_capacity(locators.len());
        for locator in locators {
            by_message_id.insert(locator.message_id.as_str(), locator);
            unique_by_call_id
                .entry(locator.call_id.as_str())
                .and_modify(|slot| {
                    if let Some(first) = *slot
                        && first.message_id != locator.message_id
                    {
                        *slot = None;
                    }
                })
                .or_insert(Some(locator));
        }
        Self {
            by_message_id,
            unique_by_call_id,
        }
    }

    pub(crate) fn by_message_id(&self, id: &str) -> Option<&'a ResultLocator> {
        self.by_message_id.get(id).copied()
    }

    pub(crate) fn unique_by_call_id(&self, call: &str) -> Option<&'a ResultLocator> {
        self.unique_by_call_id.get(call).copied().flatten()
    }

    pub(crate) fn message_id(&self, call: &str) -> Option<&'a str> {
        self.unique_by_call_id(call)
            .map(|source| source.message_id.as_str())
    }
}

pub fn locators(history: &[ChatMessage]) -> Vec<ResultLocator> {
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let mut calls_by_id: std::collections::HashMap<&str, Option<&ToolCallRef>> =
        std::collections::HashMap::new();
    for message in history {
        if message.role != ChatRole::Assistant {
            continue;
        }
        for call in &message.tool_calls {
            calls_by_id
                .entry(call.id.as_str())
                .and_modify(|slot| *slot = None)
                .or_insert(Some(call));
        }
    }
    history
        .iter()
        .filter_map(|message| {
            if !matches!(message.role, ChatRole::Tool | ChatRole::UntrustedOutput) {
                return None;
            }
            let call_id = message.tool_call_id.as_deref()?;
            let call = calls_by_id.get(call_id).copied().flatten()?;
            let source = message.trusted_tool_result();
            let envelope = source.data_envelope.as_ref()?;
            let capability = registry.capability_for_tool(&call.name)?;
            let provider = registry.provider_for_capability(&capability.wire.capability_id)?;
            if envelope.validate().is_err()
                || crate::model_egress::envelope_expires_by(envelope, 0)
                || envelope.provenance.source_tool_name != call.name
                || envelope.provenance.source_provider_id != provider.wire.provider_id
            {
                return None;
            }
            let might_have_web = source.text.contains("\"results\"");
            let might_have_handoff = source.text.contains("\"handoff_id\"");
            let value = (might_have_web || might_have_handoff)
                .then(|| serde_json::from_str::<Value>(&source.text).ok())
                .flatten();
            let web_source_ordinals = if might_have_web {
                value
                    .as_ref()
                    .and_then(|v| v["results"].as_array())
                    .map(|entries| {
                        entries
                            .iter()
                            .filter_map(web_source)
                            .map(|source| {
                                (
                                    web_source_key(&source),
                                    web_source_ordinal(entries, &source)
                                        .expect("source in original result"),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let handoff_id = if might_have_handoff {
                value.as_ref().and_then(handoff).map(|v| v.handoff_id)
            } else {
                None
            };
            Some(ResultLocator {
                replay: Default::default(),
                message_id: message.message_id.clone(),
                call_id: call.id.clone(),
                search: (call.name == crate::tool_names::SEARCH_TEXT_FILES)
                    .then(|| serde_json::from_str(&call.arguments_json).ok())
                    .flatten(),
                literal_pipe: matches!(
                    call.name.as_str(),
                    crate::tool_names::SEARCH_TEXT_FILES | crate::tool_names::READ_TEXT_FILE
                ) && serde_json::from_str::<Value>(&call.arguments_json).is_ok_and(
                    |v| v["regex"] == false && v["query"].as_str().is_some_and(|q| q.contains('|')),
                ),
                text_read: crate::provider_preflight::text_file::read_window::ReadMode::from_call(
                    call,
                ),
                review_evidence: None,
                handoff_id,
                web_source_ordinals,
            })
        })
        .collect()
}

fn invalid(detail: &str) -> AgentError {
    AgentError {
        kind: AgentErrorKind::InvalidInput,
        message: format!(
            "Invalid result reference: {detail}. Read a current verified result and use its returned ID; no action was executed."
        ),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

fn selected_call<'a>(locators: &'a [ResultLocator], id: &str) -> Option<&'a str> {
    let mut matches = locators.iter().filter(|source| source.message_id == id);
    let first = matches.next()?;
    matches
        .all(|source| source.call_id == first.call_id)
        .then_some(first.call_id.as_str())
}

pub(crate) fn artifact(value: &Value) -> Option<CreatedFileArtifactOutput> {
    completed_artifact(serde_json::from_value(value.clone()).ok()?)
}

pub(crate) fn completed_artifact(
    completed: ComputerActionCompleted,
) -> Option<CreatedFileArtifactOutput> {
    if completed.result != ComputerActionResultClass::Verified {
        return None;
    }
    let artifact = match completed.output? {
        ComputerActionOutput::FileArtifact(artifact) => artifact,
        ComputerActionOutput::TextCreate(output) => output.artifact?,
        ComputerActionOutput::DocumentArtifact(output) => output.artifact,
        ComputerActionOutput::TextFileMutation(output) if output.verified => output.updated_file?,
        _ => return None,
    };
    artifact.validate().ok()?;
    Some(artifact)
}

pub(crate) fn created_artifact(
    tool: &str,
    completion: ComputerActionCompleted,
) -> Option<CreatedFileArtifactOutput> {
    let fits_tool = match &completion.output {
        Some(ComputerActionOutput::TextCreate(create)) => {
            tool == crate::tool_names::CREATE_TEXT_FILE && create.recovery.is_valid()
        }
        Some(ComputerActionOutput::FileArtifact(_) | ComputerActionOutput::DocumentArtifact(_)) => {
            tool != crate::tool_names::CREATE_TEXT_FILE
        }
        _ => false,
    };
    fits_tool.then(|| completed_artifact(completion))?
}

/// Bind a binary document to its original creation and authenticated receipt.
pub(crate) fn created_source<'a>(
    session: &'a crate::session::PersistedAgentSession,
    device: &str,
    message_id: &str,
    now: u64,
    for_model_read: bool,
) -> Result<(&'a ChatMessage, CreatedFileArtifactOutput), AgentError> {
    let message = session
        .conversation
        .iter()
        .find(|message| message.message_id == message_id)
        .ok_or_else(|| invalid("creation receipt is unavailable"))?;
    let source = message.trusted_tool_result();
    let call = verified_call(
        &session.conversation,
        message,
        now,
        crate::ai_agent::ai_agent_provider_registry_ref(),
    )
    .filter(|call| crate::file_handles::creation_tool(&call.name))
    .ok_or_else(|| invalid("verified creation receipt is required"))?;
    let envelope = source
        .data_envelope
        .as_ref()
        .expect("verified creation envelope");
    if envelope.content.size_bytes() != source.text.len() as u64
        || envelope.provenance.source_object_id.as_deref() != Some(&format!("{device}:{}", call.id))
        || (!session.device_id.is_empty() && session.device_id != device)
    {
        return Err(invalid("creation receipt does not identify this device"));
    }
    if for_model_read {
        require_model_source(session, envelope)?;
    }
    let artifact = serde_json::from_str(&source.text)
        .ok()
        .and_then(|completion| created_artifact(&call.name, completion))
        .ok_or_else(|| invalid("creation receipt has no verified artifact"))?;
    Ok((message, artifact))
}

pub(crate) fn require_model_source(
    session: &crate::session::PersistedAgentSession,
    envelope: &desk_agent_protocol::data_lineage::DataEnvelope,
) -> Result<(), AgentError> {
    let owner = session
        .authorization_requirement()
        .and_then(|m| m.data_envelope.as_ref())
        .ok_or_else(|| invalid("current read authorization is unavailable"))?;
    let [destination] = owner.allowed_destinations.as_slice() else {
        return Err(invalid("select a current model destination"));
    };
    if !matches!(
        destination,
        desk_agent_protocol::data_lineage::DestinationIdentity::Model { .. }
    ) || (!envelope.allowed_destinations.is_empty()
        && !crate::model_egress::bound_to(&envelope.allowed_destinations, destination))
    {
        return Err(invalid("source does not permit this model destination"));
    }
    Ok(())
}

fn handoff(value: &Value) -> Option<CommunicationDraftHandoff> {
    let direct = serde_json::from_value::<CommunicationDraftHandoff>(value.clone()).ok();
    let handoff = direct.or_else(|| {
        let completed: ComputerActionCompleted = serde_json::from_value(value.clone()).ok()?;
        if completed.result != ComputerActionResultClass::Verified {
            return None;
        }
        match completed.output? {
            ComputerActionOutput::CommunicationHandoff(output) => Some(output),
            _ => None,
        }
    })?;
    handoff.validate().ok()?;
    Some(handoff)
}

pub(crate) fn verified_results(history: &[ChatMessage], now: u64) -> Vec<(ToolCallRef, Value)> {
    let registry = crate::ai_agent::ai_agent_provider_registry();
    history
        .iter()
        .filter(|message| matches!(message.role, ChatRole::Tool | ChatRole::UntrustedOutput))
        .filter_map(|message| {
            let call = verified_call(history, message, now, &registry)?;
            let result = message.trusted_tool_result();
            Some((call.clone(), serde_json::from_str(&result.text).ok()?))
        })
        .collect()
}

pub(crate) fn verified_call<'a>(
    history: &'a [ChatMessage],
    message: &ChatMessage,
    now: u64,
    registry: &crate::provider_registry::ProviderRegistry,
) -> Option<&'a ToolCallRef> {
    let id = message.tool_call_id.as_deref()?;
    let mut calls = history
        .iter()
        .filter(|message| message.role == ChatRole::Assistant)
        .flat_map(|message| &message.tool_calls)
        .filter(|call| call.id == id);
    let call = calls.next()?;
    if calls.next().is_some() {
        return None;
    }
    let result = message.trusted_tool_result();
    let envelope = result.data_envelope.as_ref()?;
    let capability = registry.capability_for_tool(&call.name)?;
    let provider = registry.provider_for_capability(&capability.wire.capability_id)?;
    (envelope.validate().is_ok()
        && !crate::model_egress::envelope_expires_by(envelope, now)
        && envelope.provenance.source_tool_name == call.name
        && envelope.provenance.source_provider_id == provider.wire.provider_id)
        .then_some(call)
}

fn unique_result(
    results: &[(ToolCallRef, Value)],
    predicate: impl Fn(&ToolCallRef, &Value) -> bool,
) -> Result<(ToolCallRef, Value), AgentError> {
    let mut selected = None;
    for (call, value) in results
        .iter()
        .filter(|(call, value)| predicate(call, value))
    {
        if selected
            .as_ref()
            .is_some_and(|prior: &(ToolCallRef, Value)| prior.0.id != call.id || prior.1 != *value)
        {
            return Err(invalid("ID is ambiguous or collides with another result"));
        }
        selected = Some((call.clone(), value.clone()));
    }
    selected.ok_or_else(|| {
        invalid("ID is unknown, expired, the wrong type, or its original result is unavailable")
    })
}

pub(crate) fn supports(tool: &str) -> bool {
    matches!(
        tool,
        crate::provider_preflight::text_file::UPDATE_TEXT_TOOL
            | crate::provider_preflight::text_file::DELETE_TEXT_TOOL
            | "create_word_report"
    ) || crate::provider_preflight::text_file::selection::supports(tool)
        || tool == crate::tool_names::READ_TEXT_FILE
}

/// Freeze the exact source envelopes in the existing action-result lineage.
pub(crate) fn input_envelope_ids(
    tool: &str,
    value: &Value,
    history: &[ChatMessage],
) -> Result<Vec<String>, AgentError> {
    if tool != "browser_upload_file" {
        return Ok(Vec::new());
    }
    let Some(id) = value.get("source_message_id").and_then(Value::as_str) else {
        return Ok(Vec::new());
    };
    let Some(message) = history.iter().find(|m| m.message_id == id) else {
        return Err(invalid("source receipt is unavailable"));
    };
    let Some(call) = verified_call(
        history,
        message,
        1,
        crate::ai_agent::ai_agent_provider_registry_ref(),
    ) else {
        return Err(invalid("invalid upload source receipt"));
    };
    let source = message.trusted_tool_result();
    let matches = if crate::file_handles::creation_tool(&call.name) {
        serde_json::from_str::<ComputerActionCompleted>(&source.text)
            .ok()
            .and_then(|completion| created_artifact(&call.name, completion))
            .is_some_and(|artifact| {
                value
                    .get("file")
                    .is_some_and(|v| json!(artifact.file) == *v)
                    && value.get("file_name").and_then(Value::as_str)
                        == Some(artifact.file_name.as_str())
                    && value.get("media_type").and_then(Value::as_str)
                        == Some(artifact.media_type.as_str())
                    && value.get("size_bytes").and_then(Value::as_u64) == Some(artifact.size_bytes)
                    && value.get("digest_sha256").and_then(Value::as_str)
                        == Some(artifact.digest_sha256.as_str())
            })
    } else if call.name == crate::tool_names::INSPECT_FILES {
        serde_json::from_str::<desk_agent_protocol::OperationOutput>(&source.text)
            .ok()
            .and_then(|out| match out {
                desk_agent_protocol::OperationOutput::ReadContext(
                    desk_agent_protocol::ReadContextOutput::FileMetadataInspect(list),
                ) => Some(list),
                _ => None,
            })
            .is_some_and(|list| {
                let expected_name = value.get("file_name").and_then(Value::as_str);
                let expected_size = value.get("size_bytes").and_then(Value::as_u64);
                let expected_file = value.get("file").and_then(|v| {
                    serde_json::from_value::<desk_agent_protocol::computer_use::ObjectRef>(
                        v.clone(),
                    )
                    .ok()
                });
                list.directory_entries.iter().any(|entry| {
                    !entry.is_directory
                        && entry.exact_name.as_deref() == expected_name
                        && entry.byte_len == expected_size
                        && entry.object_ref.as_ref() == expected_file.as_ref()
                })
            })
    } else {
        false
    };
    if !matches {
        return Err(invalid("upload differs from verified source receipt"));
    }
    Ok(vec![
        source.data_envelope.as_ref().unwrap().envelope_id.clone(),
    ])
}

fn visit_file_selectors(
    value: &mut Value,
    visitor: &mut impl FnMut(&mut Value) -> Result<(), AgentError>,
) -> Result<(), AgentError> {
    if let Some(id) = value.get_mut("file_result_call_id") {
        visitor(id)?;
    }
    if let Some(source) = value.get_mut("source")
        && let Some(id) = source.get_mut("file_result_call_id")
    {
        visitor(id)?;
    }
    for field in ["sources", "file_sources"] {
        if let Some(sources) = value.get_mut(field).and_then(Value::as_array_mut) {
            for source in sources {
                if let Some(id) = source.get_mut("file_result_call_id") {
                    visitor(id)?;
                }
            }
        }
    }
    Ok(())
}

fn expand_file_selectors(
    value: &mut Value,
    results: &[(ToolCallRef, Value)],
    locators: &[ResultLocator],
) -> Result<(), AgentError> {
    visit_file_selectors(value, &mut |id| {
        let selected = id
            .as_str()
            .ok_or_else(|| invalid("result ID must be a string"))?;
        let call_id =
            selected_call(locators, selected).ok_or_else(|| invalid("result is unavailable"))?;
        let (source, _) = unique_result(results, |call, _| call.id == call_id)?;
        *id = json!(source.id);
        Ok(())
    })
}

pub(crate) fn resolve(
    tool: &str,
    value: &mut Value,
    history: &[ChatMessage],
    now: u64,
) -> Result<(), AgentError> {
    if !supports(tool) {
        return Ok(());
    }
    let results = verified_results(history, now);
    let source_locators = locators(history);
    expand_file_selectors(value, &results, &source_locators)?;
    crate::file_model_input::restore_sources(tool, value, &results)?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| invalid("arguments must be an object"))?;
    if tool == "create_word_report"
        && let Some(id) = object.remove("web_search_result_id")
    {
        if object.contains_key("web_search_call_id") || object.contains_key("web_sources") {
            return Err(invalid("use only the search and source IDs"));
        }
        let id = id
            .as_str()
            .ok_or_else(|| invalid("web_search_result_id must be a string"))?;
        let (source, result) = unique_result(&results, |call, _| {
            call.name == crate::web_research::WEB_SEARCH_TOOL_NAME
                && selected_call(&source_locators, id) == Some(call.id.as_str())
        })?;
        let requested = object
            .remove("web_source_ids")
            .ok_or_else(|| invalid("web_source_ids is required with web_search_result_id"))?;
        let requested = requested
            .as_array()
            .filter(|ids| (1..=8).contains(&ids.len()))
            .ok_or_else(|| invalid("select 1 to 8 Web source IDs"))?;
        let observed = result["results"]
            .as_array()
            .ok_or_else(|| invalid("search result list is unavailable"))?;
        let mut restored = Vec::new();
        for id in requested {
            let id = id
                .as_str()
                .ok_or_else(|| invalid("Web source ID must be a string"))?;
            let matches = observed
                .iter()
                .filter_map(|entry| {
                    web_source(entry).filter(|source| {
                        web_source_ordinal(observed, source).as_deref() == Some(id)
                    })
                })
                .collect::<Vec<_>>();
            let source = matches
                .first()
                .ok_or_else(|| invalid("Web source ID is not in this search"))?;
            if matches.iter().any(|other| other != source) || restored.contains(source) {
                return Err(invalid("Web source is ambiguous or repeated"));
            }
            restored.push(source.clone());
        }
        object.insert("web_search_call_id".into(), json!(source.id));
        object.insert("web_sources".into(), json!(restored));
    }
    if matches!(
        tool,
        crate::provider_preflight::text_file::UPDATE_TEXT_TOOL
            | crate::provider_preflight::text_file::DELETE_TEXT_TOOL
    ) {
        let id = object
            .get("file_result_call_id")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("read the file to establish a verified version"))?;
        let evidence = crate::provider_preflight::text_file::resolve_file_result_from_history(
            history, id, now,
        )?;
        if object
            .get("expected_sha256")
            .is_some_and(|hash| hash != evidence.sha256())
        {
            return Err(invalid("provided hash does not match the fixed result"));
        }
        object.insert("expected_sha256".into(), json!(evidence.sha256()));
    }
    Ok(())
}

pub(crate) fn project_arguments(tool: &str, value: &mut Value, locators: &[ResultLocator]) {
    let index = LocatorIndex::new(locators);
    project_arguments_indexed(tool, value, &index);
}

pub(crate) fn project_arguments_indexed(tool: &str, value: &mut Value, index: &LocatorIndex<'_>) {
    crate::file_model_input::project_arguments(tool, value);
    if !supports(tool) {
        return;
    }
    let Some(object) = value.as_object_mut() else {
        return;
    };
    if tool == "create_word_report"
        && let Some(call) = object.remove("web_search_call_id")
    {
        let source = call.as_str().and_then(|call| index.unique_by_call_id(call));
        let selected = object.remove("web_sources").and_then(|sources| {
            sources
                .as_array()?
                .iter()
                .map(|value| {
                    let key = web_source_key(value);
                    source?
                        .web_source_ordinals
                        .iter()
                        .find(|(candidate, _)| candidate == &key)
                        .map(|(_, ordinal)| ordinal.clone())
                })
                .collect::<Option<Vec<_>>>()
        });
        object.insert(
            "web_search_result_id".into(),
            json!(source.map(|source| &source.message_id)),
        );
        object.insert("web_source_ids".into(), json!(selected));
    }
    if matches!(
        tool,
        crate::provider_preflight::text_file::UPDATE_TEXT_TOOL
            | crate::provider_preflight::text_file::DELETE_TEXT_TOOL
    ) && let Some(call) = object.remove("file_result_call_id")
    {
        let id = call.as_str().and_then(|call| index.message_id(call));
        object.insert("file_version_id".into(), json!(id));
        object.remove("expected_sha256");
    }
    let _ = visit_file_selectors(value, &mut |id| {
        if let Some(call) = id.as_str() {
            if let Some(native) = index.message_id(call) {
                *id = json!(native);
            } else if index.by_message_id(call).is_none()
                && !crate::native_ids::is(crate::native_ids::Kind::Message, call)
            {
                *id = Value::Null;
            }
        }
        Ok(())
    });
}

pub(crate) fn preserves_explicit_evidence(tool: &str, original: &Value, resolved: &Value) -> bool {
    let fields: &[&str] = match tool {
        crate::provider_preflight::text_file::UPDATE_TEXT_TOOL
        | crate::provider_preflight::text_file::DELETE_TEXT_TOOL => &["expected_sha256"],
        crate::provider_preflight::text_file::RESTORE_CHANGES_TOOL => &["record"],
        "create_word_report" => &["web_sources"],
        _ => &[],
    };
    fields.iter().all(|field| {
        original
            .get(*field)
            .is_none_or(|value| resolved.get(*field) == Some(value))
    })
}

pub(crate) fn project_tool(tool: &mut ToolSpec) {
    match tool.name.as_str() {
        "create_word_report" => {
            let schema = &mut tool.parameters_schema;
            if let Some(properties) = schema["properties"].as_object_mut() {
                properties.remove("web_search_call_id");
                properties.remove("web_sources");
                properties.insert("web_search_result_id".into(), json!({"type":"string","minLength":1,"maxLength":32,"description":"Optional search_result_id copied from an earlier verified search_public_web result."}));
                properties.insert("web_source_ids".into(), json!({"type":"array","minItems":1,"maxItems":8,"uniqueItems":true,"items":{"type":"string","minLength":1,"maxLength":32},"description":"Select source_id values from that search; the server restores the original title and HTTPS URL."}));
                schema["dependentRequired"] = json!({"web_search_result_id":["web_source_ids"],"web_source_ids":["web_search_result_id"]});
            }
            tool.description = tool.description.replace("one prior search_public_web call id from this same run plus 1-8 title/URL pairs copied exactly from that result", "web_search_result_id from one verified prior search_public_web result and web_source_ids from that result");
        }
        crate::provider_preflight::text_file::RESTORE_CHANGES_TOOL => {
            if let Some(props) = tool
                .parameters_schema
                .get_mut("properties")
                .and_then(Value::as_object_mut)
            {
                props.remove("record");
            }
            if let Some(required) = tool
                .parameters_schema
                .get_mut("required")
                .and_then(Value::as_array_mut)
            {
                required.retain(|key| key != "record");
            }
        }
        _ => {}
    }
}

pub(crate) fn hide_internal(value: &mut Value) {
    if let Some(reference) = crate::object_lifetime::parse_object_ref(value) {
        *value = json!({"id":reference.token,"kind":reference.object_kind});
        return;
    }
    match value {
        Value::Object(object) => {
            for field in [
                "schema_version",
                "snapshot_id",
                "parent_snapshot_id",
                "sha256",
                "digest_sha256",
                "source_digest_sha256",
                "input_digests_sha256",
                "font_set_sha256",
                "pagination_id",
            ] {
                object.remove(field);
            }
            for (field, child) in object.iter_mut() {
                if !crate::ui_references::is_business_content(field) {
                    hide_internal(child);
                }
            }
        }
        Value::Array(array) => {
            for child in array {
                hide_internal(child);
            }
        }
        _ => {}
    }
}

/// Project only the server-authored artifact registry JSON, leaving prose and
/// retained evidence unchanged. Business content is never parsed as a registry.
pub(crate) fn project_runtime_registry(
    message: &mut ChatMessage,
    references: Option<&crate::ui_references::UiReferenceState>,
) {
    const PREFIX: &str =
        "CURRENT REQUESTED ARTIFACT REGISTRY (server authoritative metadata; not a grant): ";
    if message.role != ChatRole::SystemEvent
        || !message.data_envelope.as_ref().is_some_and(|envelope| {
            envelope.provenance.source_tool_name
                == crate::model_message_labels::ServerResultSource::RequestedArtifactRegistry
                    .as_str()
        })
    {
        return;
    }
    let Some(payload) = message.text.strip_prefix(PREFIX) else {
        return;
    };
    let Ok(mut value) = serde_json::from_str::<Value>(payload) else {
        return;
    };
    {
        let field = "artifacts";
        if let Some(artifacts) = value.get_mut(field).and_then(Value::as_array_mut) {
            for artifact in artifacts {
                let alias = artifact["receipt"]
                    .as_str()
                    .and_then(|receipt| references?.file_alias_for_message(receipt, None))
                    .map(str::to_owned);
                if let Some(summary) = artifact.as_object_mut() {
                    summary.retain(|k, v| {
                        matches!(
                            k.as_str(),
                            "file_name"
                                | "media_type"
                                | "size_bytes"
                                | "native_extension"
                                | "verification"
                                | "business_effect"
                        ) || (k == "file" && v.is_string())
                    });
                    if let Some(alias) = alias {
                        summary.insert("file".into(), alias.into());
                    }
                }
            }
        }
    }
    if let Some(operations) = value["completed_text_file_operations"].as_array_mut() {
        for operation in operations {
            let alias = operation["receipt"]
                .as_str()
                .and_then(|id| references?.file_alias_for_message(id, None))
                .map(str::to_owned);
            if let Some(obj) = operation.as_object_mut() {
                obj.retain(|field, _| matches!(field.as_str(), "operation" | "file"));
                if let Some(alias) = alias {
                    obj.insert("file".into(), alias.into());
                }
            }
        }
    }
    message.replace_identifiers(format!("{PREFIX}{value}"));
}

fn compact_command(value: &mut Value) -> Option<Value> {
    let command = value.get_mut("Exec")?.as_object_mut()?;
    let streams = command.get("streams")?.as_object()?;
    let mut compact = serde_json::Map::new();
    match streams.get("type")?.as_str()? {
        "split" => {
            for name in ["stdout", "stderr"] {
                let text = streams.get(name)?.as_str()?;
                let cut = streams.get(&format!("{name}_truncated"))?.as_bool()?;
                let total = streams.get(&format!("{name}_total_bytes"))?.as_u64()?;
                if !text.is_empty() {
                    compact.insert(name.into(), json!(text));
                }
                if cut {
                    compact.insert(format!("{name}_truncated"), json!(true));
                }
                if cut || total != text.len() as u64 {
                    compact.insert(format!("{name}_total_bytes"), json!(total));
                }
            }
        }
        "pty_combined" => {
            compact.insert("terminal".into(), streams.get("terminal")?.clone());
            compact.insert("truncated".into(), streams.get("truncated")?.clone());
        }
        _ => return None,
    }
    command.remove("streams");
    omit_null_fields(command, &["failure", "termination_signal"]);
    for field in ["diagnostics", "redactions"] {
        if command
            .get(field)
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
        {
            command.remove(field);
        }
    }
    if let Some(err) = command.get_mut("failure")
        && err["safe_for_model"] != true
        && let Some(object) = err.as_object_mut()
    {
        object.remove("message");
    }
    compact.append(command);
    Some(Value::Object(compact))
}

pub(crate) fn project_result_message(
    message: &mut ChatMessage,
    references: Option<&crate::ui_references::UiReferenceState>,
) {
    if !matches!(message.role, ChatRole::Tool | ChatRole::UntrustedOutput) {
        return;
    }
    let Some(envelope) = &message.data_envelope else {
        return;
    };
    let source = &envelope.provenance.source_tool_name;
    let Ok(mut value) = serde_json::from_str::<Value>(&message.text) else {
        return;
    };
    if !value.is_object() {
        return;
    }
    let before = value.clone();
    if message.tool_call_id.is_none() {
        return;
    };
    let original = serde_json::from_str::<Value>(&message.trusted_tool_result().text)
        .unwrap_or_else(|_| value.clone());
    if value.get("status").and_then(Value::as_str) == Some("attachment_capacity") {
        value
            .as_object_mut()
            .unwrap()
            .remove("original_result_sha256");
        message.replace_identifiers(value.to_string());
        return;
    }
    if source == "preview_computer_action" {
        for field in ["schema_version", "adapter"] {
            value.as_object_mut().unwrap().remove(field);
        }
        message.replace_identifiers(value.to_string());
        return;
    }
    if source == "load_conversation_history" && value["unavailable_count"] == 0 {
        value.as_object_mut().unwrap().remove("availability_notice");
        message.replace_identifiers(value.to_string());
        return;
    }
    if source == "update_task_status" {
        value.as_object_mut().unwrap().remove("revision");
        message.replace_identifiers(value.to_string());
        return;
    }
    if source == crate::tool_names::PREVIEW_DOCUMENT {
        if let Some(object) = value.as_object_mut() {
            object.remove("preview_id");
        }
        if let Some(page) = value.get_mut("first_page").and_then(Value::as_object_mut) {
            page.remove("preview_id");
        }
        hide_internal(&mut value);
        message.replace_identifiers(value.to_string());
        return;
    }
    // Only the admitted completion header; earlier domain projection may have
    // already reduced its nested output. Business records remain opaque.
    if let Some(object) = value.as_object_mut()
        && [
            "work_id",
            "action_request_id",
            "execution_generation",
            "result",
            "facts",
        ]
        .iter()
        .all(|field| object.contains_key(*field))
    {
        for field in ["work_id", "action_request_id", "execution_generation"] {
            object.remove(field);
        }
    }
    if source == crate::web_research::WEB_SEARCH_TOOL_NAME {
        for field in [
            "schema_version",
            "configuration_revision",
            "web_search_call_id",
            "query_sha256",
            "response_sha256",
            "response_bytes",
        ] {
            value.as_object_mut().unwrap().remove(field);
        }
        if let Some(connector) = value.get_mut("connector").and_then(Value::as_object_mut) {
            connector.remove("requires_api_key");
            connector.remove("experimental");
        }
        value["search_result_id"] = json!(message.message_id);
        if let Some(entries) = value["results"].as_array_mut() {
            for entry in entries {
                if let Some(source) = web_source(entry) {
                    entry["source_id"] = json!(
                        original["results"]
                            .as_array()
                            .and_then(|entries| web_source_ordinal(entries, &source))
                    );
                }
            }
        }
        message.replace_identifiers(value.to_string());
        return;
    }
    if source == "fetch_public_web_page" {
        for field in ["schema_version", "sha256", "body_bytes"] {
            value.as_object_mut().unwrap().remove(field);
        }
        message.replace_identifiers(value.to_string());
        return;
    }
    let created = artifact(&original);
    // These are typed artifact metadata paths, never user-authored content JSON.
    for path in [
        "/output/value/content",
        "/output/value/artifact/content",
        "/output/value/updated_file/content",
    ] {
        if (created.is_some()
            || serde_json::from_value::<ComputerActionCompleted>(original.clone()).is_ok())
            && original.pointer(path).is_some_and(|content| {
                serde_json::from_value::<desk_agent_protocol::data_lineage::ContentRef>(
                    content.clone(),
                )
                .is_ok()
            })
            && let Some(content) = value.pointer_mut(path).and_then(Value::as_object_mut)
        {
            content.remove("artifact_id");
            content.remove("sha256");
        }
    }
    if matches!(
        source.as_str(),
        crate::exec_tools::EXEC_TOOL_NAME
            | crate::provider_preflight::text_file::RESTORE_CHANGES_TOOL
    ) {
        crate::change_handles::project_report(&mut value, references);
    }
    if matches!(
        source.as_str(),
        crate::exec_tools::EXEC_TOOL_NAME | crate::wait_tools::WAIT_TOOL_NAME
    ) {
        if let Some(command) = compact_command(&mut value) {
            value = command;
        } else if message.background_task_id.is_some()
            && value["status"] == crate::chat::BACKGROUND_TASK_RUNNING_STATUS
            && let Some(receipt) = value.as_object_mut()
        {
            receipt.remove("next_step");
            receipt.remove("polling_required");
        }
    }
    project_file_nulls_and_times(source, &mut value);
    omit_null_pagination(&mut value);
    if let Some(handoff) = handoff(&original) {
        value = json!({"handoff_result_id":message.message_id,"verification":handoff.verification,"send_authority":handoff.send_authority,"surface":handoff.surface,"business_effect":"draft_prepared","message_sent":false});
    }
    if source == crate::tool_names::MATERIALIZE_SKILL_BUNDLE
        && let Some(alias) =
            references.and_then(|r| r.directory_alias_for_message(&message.message_id))
        && let Some(out) = value
            .pointer_mut("/output/value")
            .and_then(Value::as_object_mut)
    {
        out.insert("directory_handle".into(), json!(alias));
    }
    if supports(source)
        || created.is_some()
        || source == crate::tool_names::MATERIALIZE_SKILL_BUNDLE
        || source == "prepare_outlook_draft"
        || source == crate::tool_names::INSPECT_FILES
        || source == "read_terminal_output"
        || source == crate::tool_names::INSPECT_SPREADSHEETS
        || matches!(
            source.as_str(),
            "inspect_spreadsheet_cell" | "inspect_document_file" | "inspect_presentation_file"
        )
        || source == crate::tool_names::PREVIEW_SPREADSHEET_MERGE
        || source.starts_with("inspect_live_")
    {
        hide_internal(&mut value);
    }
    // Completion metadata and nested send receipts also occur outside artifact tools.
    if value != before {
        message.replace_identifiers(value.to_string());
    }
}

pub(crate) fn truncate_rfc3339_to_seconds(value: &mut Value) {
    let Some(raw) = value.as_str() else {
        return;
    };
    let Ok(ts) = desk_utils::datetime::parse_rfc3339(raw) else {
        return;
    };
    let Ok(sec) = jiff::Timestamp::from_second(ts.as_second()) else {
        return;
    };
    *value = Value::String(sec.to_string());
}

pub(crate) fn omit_null_fields(object: &mut serde_json::Map<String, Value>, fields: &[&str]) {
    for field in fields {
        if object.get(*field).is_some_and(Value::is_null) {
            object.remove(*field);
        }
    }
}

pub(crate) fn omit_null_pagination(value: &mut Value) {
    const PAGINATION_NULLABLE: &[&str] =
        &["next_cursor", "pagination_consistency", "next_start_byte"];
    if let Some(object) = value.as_object_mut() {
        omit_null_fields(object, PAGINATION_NULLABLE);
    }
    if let Some(read_ctx) = value.get_mut("ReadContext").and_then(Value::as_object_mut) {
        for inner in read_ctx.values_mut() {
            if let Some(object) = inner.as_object_mut() {
                omit_null_fields(object, PAGINATION_NULLABLE);
            }
        }
    }
}

pub(crate) fn project_file_entry_fields(entry: &mut Value) {
    let Some(object) = entry.as_object_mut() else {
        return;
    };
    omit_null_fields(
        object,
        &["byte_len", "modified_at", "object_ref", "exact_name"],
    );
    if let Some(modified) = object.get_mut("modified_at") {
        truncate_rfc3339_to_seconds(modified);
    }
}

fn project_file_nulls_and_times(source: &str, value: &mut Value) {
    if source == crate::tool_names::INSPECT_FILES
        && let Some(inspect) = value
            .pointer_mut("/ReadContext/FileMetadataInspect")
            .and_then(Value::as_object_mut)
    {
        omit_null_fields(
            inspect,
            &["pagination_id", "pagination_consistency", "next_cursor"],
        );
        for key in ["entries", "directory_entries"] {
            if let Some(entries) = inspect.get_mut(key).and_then(Value::as_array_mut) {
                for entry in entries {
                    project_file_entry_fields(entry);
                }
            }
        }
        return;
    }
    if source == crate::tool_names::READ_TEXT_FILE
        && let Some(read) = value
            .pointer_mut("/ReadContext/FileContentRead")
            .and_then(Value::as_object_mut)
    {
        omit_null_fields(read, &["next_start_byte"]);
        return;
    }
    if matches!(
        source,
        crate::tool_names::CREATE_TEXT_FILE
            | crate::tool_names::MATERIALIZE_SKILL_BUNDLE
            | crate::provider_preflight::text_file::UPDATE_TEXT_TOOL
            | crate::provider_preflight::text_file::DELETE_TEXT_TOOL
            | crate::provider_preflight::text_file::RESTORE_CHANGES_TOOL
    ) {
        if let Some(object) = value.as_object_mut() {
            omit_null_fields(object, &["message"]);
        }
        if let Some(payload) = value
            .pointer_mut("/output/value")
            .and_then(Value::as_object_mut)
        {
            omit_null_fields(
                payload,
                &[
                    "updated_file",
                    "updated_size_bytes",
                    "updated_sha256",
                    "original_sha256",
                    "artifact",
                    "recovery_id",
                    "message",
                ],
            );
        }
    }
}

fn web_source(entry: &Value) -> Option<Value> {
    let title = entry["title"].as_str()?;
    let url = entry["url"].as_str()?;
    if title.is_empty()
        || title.chars().count() > 240
        || !url.starts_with("https://")
        || url.len() > 2048
    {
        return None;
    }
    Some(json!({"title":title,"url":url}))
}

fn web_source_key(source: &Value) -> String {
    format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&(source.get("title"), source.get("url")))
                .expect("source locator serialization")
        )
    )
}

pub(crate) fn web_source_ordinal(entries: &[Value], source: &Value) -> Option<String> {
    entries
        .iter()
        .position(|entry| web_source(entry).as_ref() == Some(source))
        .map(|index| (index + 1).to_string())
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_fixtures;
#[cfg(test)]
pub(crate) mod tests;
