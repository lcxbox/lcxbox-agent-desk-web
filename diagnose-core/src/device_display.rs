//! Display-only device name formatting for tool-call arguments.
//!
//! Stored call arguments, permission requests, and device dispatches always
//! keep their normalized native public references. This module formats a
//! display copy for live UI events (`DisplaySink`) and transcript snapshots
//! (`signal-facade`).

use std::collections::BTreeMap;

use desk_agent_protocol::AgentError;
use desk_agent_protocol::content_safety::StreamRetractionReason;
use serde_json::Value;

use crate::chat::{ChatMessage, ToolCallRef};
use crate::request_devices::RequestDevice;
use crate::seam::TurnSink;
use crate::session::PersistedAgentSession;
use crate::ui_references::is_device_alias_shape;

const UNKNOWN_DEVICE_PREFIX: &str = "未知设备（";
const UNKNOWN_DEVICE_SUFFIX: &str = "）";

/// Builds a display-only copy of `call.arguments_json`, replacing normalized
/// device targets with their current visible device names (or `未知设备（devN）`
/// when a device is unnamed or no longer visible).
pub fn display_arguments(
    session: &PersistedAgentSession,
    call: &ToolCallRef,
    names: &BTreeMap<String, String>,
) -> String {
    let original = session
        .conversation
        .iter()
        .find_map(|message| message.normalized_inputs.get(&call.id))
        .map(|input| input.original.as_str());
    let aliases = session.ui_references.native_to_device_alias_map();
    format_display_arguments(&call.name, &call.arguments_json, original, &aliases, names)
}

/// Formats a display-only copy of tool arguments given the session's
/// `public_reference -> devN` alias map and visible `public_reference -> name`
/// map. Never mutates durable state.
pub fn format_display_arguments(
    tool_name: &str,
    arguments_json: &str,
    original_arguments_json: Option<&str>,
    device_aliases: &BTreeMap<String, String>,
    names: &BTreeMap<String, String>,
) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(arguments_json) else {
        return arguments_json.to_owned();
    };
    let Some(object) = value.as_object_mut() else {
        return arguments_json.to_owned();
    };
    let original = original_arguments_json.and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    let mut changed = false;

    if let Some(target) = object.get_mut("target_ref")
        && let Some(native) = target.as_str()
    {
        let orig = original
            .as_ref()
            .and_then(|v| v.get("target_ref"))
            .and_then(Value::as_str);
        if let Some(label) = display_device_label(native, orig, device_aliases, names) {
            *target = Value::String(label);
            changed = true;
        }
    }

    if let Some(refs) = object.get_mut("device_refs").and_then(Value::as_array_mut) {
        let orig_refs = original
            .as_ref()
            .and_then(|v| v.get("device_refs"))
            .and_then(Value::as_array);
        for (idx, item) in refs.iter_mut().enumerate() {
            let Some(native) = item.as_str() else {
                continue;
            };
            let orig = orig_refs
                .and_then(|items| items.get(idx))
                .and_then(Value::as_str);
            if let Some(label) = display_device_label(native, orig, device_aliases, names) {
                *item = Value::String(label);
                changed = true;
            }
        }
    }

    if tool_name == crate::permission_tools::REQUEST_CAPABILITY_GRANTS_TOOL_NAME
        && let Some(items) = object.get_mut("items").and_then(Value::as_array_mut)
    {
        let orig_items = original
            .as_ref()
            .and_then(|v| v.get("items"))
            .and_then(Value::as_array);
        for (idx, item) in items.iter_mut().enumerate() {
            if let Some(target) = item.pointer_mut("/exact_input/target_ref")
                && let Some(native) = target.as_str()
            {
                let orig = orig_items
                    .and_then(|items| items.get(idx))
                    .and_then(|v| v.pointer("/exact_input/target_ref"))
                    .and_then(Value::as_str);
                if let Some(label) = display_device_label(native, orig, device_aliases, names) {
                    *target = Value::String(label);
                    changed = true;
                }
            }
        }
    }

    if changed {
        value.to_string()
    } else {
        arguments_json.to_owned()
    }
}

/// Applies display-only device name formatting to every tool call in a cloned
/// message copy before DTO conversion and page sizing.
pub fn apply_to_message(
    message: &mut ChatMessage,
    device_aliases: &BTreeMap<String, String>,
    names: &BTreeMap<String, String>,
) {
    if message.tool_calls.is_empty() {
        return;
    }
    for call in &mut message.tool_calls {
        let original = message
            .normalized_inputs
            .get(&call.id)
            .map(|input| input.original.as_str());
        call.arguments_json = format_display_arguments(
            &call.name,
            &call.arguments_json,
            original,
            device_aliases,
            names,
        );
    }
}

fn display_device_label(
    native_ref: &str,
    original_ref: Option<&str>,
    device_aliases: &BTreeMap<String, String>,
    names: &BTreeMap<String, String>,
) -> Option<String> {
    if let Some(name) = names.get(native_ref).filter(|name| !name.is_empty()) {
        return Some(name.clone());
    }
    let alias = original_ref
        .filter(|value| is_device_alias_shape(value))
        .or_else(|| device_aliases.get(native_ref).map(String::as_str))
        .or_else(|| is_device_alias_shape(native_ref).then_some(native_ref))?;
    Some(format!(
        "{UNKNOWN_DEVICE_PREFIX}{alias}{UNKNOWN_DEVICE_SUFFIX}"
    ))
}

/// Wraps a [`TurnSink`] at the shared emission boundary so live
/// `on_tool_started` and `on_awaiting_approval` events carry device display
/// names while host execution, approval requests, and dispatches keep native
/// references.
pub(crate) struct DisplaySink<'a> {
    inner: &'a mut dyn TurnSink,
    device_aliases: BTreeMap<String, String>,
    device_names: BTreeMap<String, String>,
    original_arguments: BTreeMap<String, String>,
}

impl<'a> DisplaySink<'a> {
    pub(crate) fn from_session(
        inner: &'a mut dyn TurnSink,
        session: &PersistedAgentSession,
        request_devices: &[RequestDevice],
        extra_originals: Option<&BTreeMap<String, crate::model_input::lenient::NormalizedInput>>,
    ) -> Self {
        let device_aliases = session.ui_references.native_to_device_alias_map();
        let device_names = request_devices
            .iter()
            .filter_map(|device| {
                let name = device.name.as_deref().filter(|n| !n.is_empty())?;
                Some((device.target_ref.clone(), name.to_owned()))
            })
            .collect();
        let mut original_arguments = BTreeMap::new();
        for message in session.conversation.iter().rev() {
            for (call_id, input) in &message.normalized_inputs {
                original_arguments
                    .entry(call_id.clone())
                    .or_insert_with(|| input.original.clone());
            }
        }
        if let Some(extra) = extra_originals {
            for (call_id, input) in extra {
                original_arguments.insert(call_id.clone(), input.original.clone());
            }
        }
        Self {
            inner,
            device_aliases,
            device_names,
            original_arguments,
        }
    }

    fn format(&self, tool_name: &str, call_id: &str, arguments_json: &str) -> String {
        format_display_arguments(
            tool_name,
            arguments_json,
            self.original_arguments.get(call_id).map(String::as_str),
            &self.device_aliases,
            &self.device_names,
        )
    }
}

impl TurnSink for DisplaySink<'_> {
    fn begin_display(&mut self, id: &str, turn: &str, sources: Option<&crate::openui::Sources>) {
        self.inner.begin_display(id, turn, sources)
    }
    fn finish_display(&mut self, text: &str) {
        self.inner.finish_display(text)
    }
    fn display_answer(&mut self, id: &str, turn: &str, text: &str) {
        self.inner.display_answer(id, turn, text)
    }
    fn on_provider_request(&mut self, body: &Value) {
        self.inner.on_provider_request(body);
    }

    fn on_provider_json_response(&mut self, body: &Value) {
        self.inner.on_provider_json_response(body);
    }

    fn on_request_not_started(&mut self, reason: crate::model_observability::NotStartedReason) {
        self.inner.on_request_not_started(reason);
    }

    fn on_reasoning_delta(&mut self, delta: &str) {
        self.inner.on_reasoning_delta(delta);
    }

    fn on_text_delta(&mut self, delta: &str) {
        self.inner.on_text_delta(delta);
    }

    fn on_partial_committed(&mut self) {
        self.inner.on_partial_committed();
    }

    fn on_turn_retracted(&mut self, reason: StreamRetractionReason, error: Option<AgentError>) {
        self.inner.on_turn_retracted(reason, error);
    }

    fn on_tool_started(&mut self, tool_name: &str, call_id: &str, arguments_json: &str) {
        let display = self.format(tool_name, call_id, arguments_json);
        self.inner.on_tool_started(tool_name, call_id, &display);
    }

    fn on_awaiting_approval(&mut self, tool_name: &str, call_id: &str, arguments_json: &str) {
        let display = self.format(tool_name, call_id, arguments_json);
        self.inner
            .on_awaiting_approval(tool_name, call_id, &display);
    }

    fn on_tool_finished(
        &mut self,
        call_id: &str,
        ok: bool,
        output: &str,
        background_task_id: Option<&str>,
    ) {
        self.inner
            .on_tool_finished(call_id, ok, output, background_task_id);
    }
    fn on_tool_outcome(
        &mut self,
        call_id: &str,
        ok: bool,
        output: &str,
        background_task_id: Option<&str>,
        status: Option<desk_agent_protocol::agent_event::ToolStatus>,
        authorization: Option<desk_agent_protocol::agent_event::ToolAuthorization>,
    ) {
        self.inner.on_tool_outcome(
            call_id,
            ok,
            output,
            background_task_id,
            status,
            authorization,
        );
    }
    fn on_tool_outcome_for_message(
        &mut self,
        message_id: Option<&str>,
        call_id: &str,
        ok: bool,
        output: &str,
        background_task_id: Option<&str>,
        status: Option<desk_agent_protocol::agent_event::ToolStatus>,
        authorization: Option<desk_agent_protocol::agent_event::ToolAuthorization>,
    ) {
        self.inner.on_tool_outcome_for_message(
            message_id,
            call_id,
            ok,
            output,
            background_task_id,
            status,
            authorization,
        );
    }
    fn on_tool_outcome_with_preview(
        &mut self,
        message_id: Option<&str>,
        call_id: &str,
        ok: bool,
        output: &str,
        model_output_preview: Option<Option<&str>>,
        background_task_id: Option<&str>,
        status: Option<desk_agent_protocol::agent_event::ToolStatus>,
        authorization: Option<desk_agent_protocol::agent_event::ToolAuthorization>,
    ) {
        self.inner.on_tool_outcome_with_preview(
            message_id,
            call_id,
            ok,
            output,
            model_output_preview,
            background_task_id,
            status,
            authorization,
        );
    }
    fn on_tool_model_output(
        &mut self,
        message_id: &str,
        call_id: &str,
        model_output: Option<&str>,
    ) {
        self.inner
            .on_tool_model_output(message_id, call_id, model_output);
    }

    fn on_visual_evidence(
        &mut self,
        evidence: &desk_agent_protocol::visual_evidence::VisualEvidenceFrame,
    ) {
        self.inner.on_visual_evidence(evidence);
    }

    fn on_document_preview(
        &mut self,
        preview: &desk_agent_protocol::document_conversion::DocumentPreviewFrame,
        target_ref: Option<&str>,
    ) {
        self.inner.on_document_preview(preview, target_ref);
    }

    fn on_permission_requested(&mut self, request_id: &str, item_count: usize) {
        self.inner.on_permission_requested(request_id, item_count);
    }

    fn on_answer_committed(&mut self, text: &str) {
        self.inner.on_answer_committed(text);
    }

    fn on_context_adjusted(
        &mut self,
        turn_id: &str,
        kind: crate::model_context::ContextNoticeKind,
    ) {
        self.inner.on_context_adjusted(turn_id, kind);
    }

    fn on_context_compressing(&mut self, turn_id: &str, generation: u32) {
        self.inner.on_context_compressing(turn_id, generation);
    }

    fn on_context_compacted(&mut self, turn_id: &str, generation: u32, covered_message_count: u32) {
        self.inner
            .on_context_compacted(turn_id, generation, covered_message_count);
    }

    fn verify_reasoning_projection(&self, final_display_reasoning: Option<&str>) -> bool {
        self.inner
            .verify_reasoning_projection(final_display_reasoning)
    }

    fn on_model_step_committed(&mut self) {
        self.inner.on_model_step_committed();
    }

    fn on_turn_discarded(&mut self) {
        self.inner.on_turn_discarded();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{ChatMessage, ChatRole, ModelTurn, ToolCall, ToolSpec};
    use crate::model_input::lenient::{AgentTurnIngress, NormalizedInput, normalize_model_turn};
    use crate::seam::ModelRequest;
    use crate::ui_references::UiReferenceState;
    use serde_json::json;

    #[derive(Default)]
    struct CaptureSink {
        started: Vec<(String, String, String)>,
        awaiting: Vec<(String, String, String)>,
    }

    impl TurnSink for CaptureSink {
        fn on_text_delta(&mut self, _delta: &str) {}

        fn on_tool_started(&mut self, tool_name: &str, call_id: &str, arguments_json: &str) {
            self.started.push((
                tool_name.to_owned(),
                call_id.to_owned(),
                arguments_json.to_owned(),
            ));
        }

        fn on_awaiting_approval(&mut self, tool_name: &str, call_id: &str, arguments_json: &str) {
            self.awaiting.push((
                tool_name.to_owned(),
                call_id.to_owned(),
                arguments_json.to_owned(),
            ));
        }
    }

    fn request_device(target_ref: &str, name: Option<&str>) -> RequestDevice {
        RequestDevice {
            native_readiness: None,
            read_target: None,
            ready_provider_ids: Vec::new(),
            approved_read_tools: Vec::new(),
            target_ref: target_ref.into(),
            name: name.map(str::to_owned),
            platform: Some("macOS"),
            online: true,
            ready_capabilities: Vec::new(),
        }
    }

    fn test_envelope(
        id: &str,
        provider: &str,
        tool: &str,
        text: &str,
    ) -> desk_agent_protocol::data_lineage::DataEnvelope {
        use desk_agent_protocol::data_lineage::*;
        DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: format!("env-{id}"),
            content: ContentRef::Message {
                message_id: id.into(),
                size_bytes: text.len() as u64,
                media_type: "application/json".into(),
            },
            provenance: DataProvenance {
                source_provider_id: provider.into(),
                source_tool_name: tool.into(),
                source_object_id: Some(id.into()),
                source_envelope_ids: Vec::new(),
            },
            sensitivity: Sensitivity::UserContent,
            allowed_destinations: Vec::new(),
            retention: RetentionBoundary {
                expires_at_unix_ms: None,
                delete_with_run: false,
            },
        }
    }

    #[test]
    fn b5_device_aliases_stay_stable_across_restart_pruning_and_readd() {
        let mut refs_a = UiReferenceState::default();
        assert!(
            refs_a
                .observe_request_devices(
                    &[
                        request_device("pub-mac-uuid", Some("MacBook Pro")),
                        request_device("pub-linux-uuid", Some("Build Server")),
                    ],
                    None,
                )
                .unwrap()
        );
        assert_eq!(refs_a.device_alias("pub-mac-uuid"), Some("dev1"));
        assert_eq!(refs_a.device_alias("pub-linux-uuid"), Some("dev2"));
        assert_eq!(refs_a.resolve_device_alias("dev1"), Some("pub-mac-uuid"));
        assert_eq!(refs_a.resolve_device_alias("dev2"), Some("pub-linux-uuid"));

        // Context pruning does not evict device aliases.
        assert!(!refs_a.retain_sources(&Default::default(), &Default::default()));
        assert_eq!(refs_a.device_alias("pub-mac-uuid"), Some("dev1"));

        // Persisted JSON roundtrip keeps identical aliases.
        let encoded = serde_json::to_string(&refs_a).unwrap();
        let mut reloaded: UiReferenceState = serde_json::from_str(&encoded).unwrap();
        assert_eq!(reloaded.device_alias("pub-mac-uuid"), Some("dev1"));
        assert_eq!(
            reloaded.resolve_device_alias("dev2"),
            Some("pub-linux-uuid")
        );

        // Removing a device from current request_devices does not erase its alias;
        // re-adding it reuses the exact same alias.
        assert!(
            !reloaded
                .observe_request_devices(
                    &[request_device("pub-linux-uuid", Some("Build Server"))],
                    None,
                )
                .unwrap()
        );
        assert_eq!(reloaded.device_alias("pub-mac-uuid"), Some("dev1"));
        assert!(
            !reloaded
                .observe_request_devices(
                    &[
                        request_device("pub-mac-uuid", Some("MacBook Pro")),
                        request_device("pub-linux-uuid", Some("Build Server")),
                    ],
                    None,
                )
                .unwrap()
        );
        assert_eq!(reloaded.device_alias("pub-mac-uuid"), Some("dev1"));

        // Independent sessions can map dev1 to different devices.
        let mut refs_b = UiReferenceState::default();
        refs_b.ensure_device_alias("pub-linux-uuid").unwrap();
        assert_eq!(refs_b.device_alias("pub-linux-uuid"), Some("dev1"));
    }

    #[test]
    fn b5_lenient_resolves_contract_fields_only_and_avoids_empty_input_notice() {
        let mut refs = UiReferenceState::default();
        refs.ensure_device_alias("pub-mac").unwrap();
        refs.ensure_device_alias("pub-linux").unwrap();

        let tools = vec![
            ToolSpec {
                name: "memory_manage".into(),
                description: "manage".into(),
                parameters_schema: json!({
                    "type": "object",
                    "properties": {
                        "action": {"type": "string"},
                        "scope": {"type": "string"},
                        "target_ref": {"type": "string"},
                        "content": {"type": "string"}
                    }
                }),
            },
            ToolSpec {
                name: crate::tool_names::SUBAGENT_MANAGE.into(),
                description: "create".into(),
                parameters_schema: json!({
                    "type": "object",
                    "properties": {
                        "name": {"type": "string"},
                        "instructions": {"type": "string"},
                        "device_refs": {"type": "array", "items": {"type": "string"}}
                    }
                }),
            },
        ];

        let mut request =
            ModelRequest::text_only(Vec::new(), crate::prompt::ResponseFormatSpec::None);
        request.tools = tools;
        request.ui_references = Some(refs.clone());

        let make_turn = || ModelTurn {
            text: String::new(),
            tool_calls: vec![
                ToolCall {
                    id: "c1".into(),
                    name: "memory_manage".into(),
                    arguments_json: json!({
                        "action": "remember",
                        "scope": "current_device",
                        "target_ref": "dev2",
                        "content": "Note about dev2 and dev1 in free text"
                    })
                    .to_string(),
                },
                ToolCall {
                    id: "c2".into(),
                    name: crate::tool_names::SUBAGENT_MANAGE.into(),
                    arguments_json: json!({
                        "name": "worker",
                        "instructions": "Inspect dev1 logs",
                        "device_refs": ["dev1", "dev2"]
                    })
                    .to_string(),
                },
            ],
            stop_reason: crate::chat::StopReason::ToolUse,
            usage: Default::default(),
            provider_meta: Default::default(),
        };

        // Manager path: normalize_model_turn
        let mut turn_mgr = make_turn();
        normalize_model_turn(&mut turn_mgr, &request);

        // OSS path: AgentTurnIngress::capture + apply
        let ingress = AgentTurnIngress::capture(&request).expect("agent ingress");
        let mut turn_oss = make_turn();
        ingress.apply(&mut turn_oss);

        assert_eq!(turn_mgr.tool_calls, turn_oss.tool_calls);
        assert_eq!(
            turn_mgr.provider_meta.normalized_inputs,
            turn_oss.provider_meta.normalized_inputs
        );

        let mem_args: Value = serde_json::from_str(&turn_mgr.tool_calls[0].arguments_json).unwrap();
        assert_eq!(mem_args["target_ref"], "pub-linux");
        assert_eq!(
            mem_args["content"], "Note about dev2 and dev1 in free text",
            "free text must never be rewritten"
        );
        let sub_args: Value = serde_json::from_str(&turn_mgr.tool_calls[1].arguments_json).unwrap();
        assert_eq!(sub_args["device_refs"], json!(["pub-mac", "pub-linux"]));
        assert_eq!(sub_args["instructions"], "Inspect dev1 logs");

        // Pure alias resolution leaves notice empty so project_request does not inject input_notice.
        assert_eq!(turn_mgr.provider_meta.normalized_inputs["c1"].notice, "");
        let mut assistant = ChatMessage::agent_tool_calls(
            "a1",
            "",
            turn_mgr.tool_calls.iter().map(ToolCall::to_ref).collect(),
        );
        assistant.normalized_inputs = turn_mgr.provider_meta.normalized_inputs.clone();
        let result = ChatMessage::tool_result("r1", "c1", r#"{"outcome":"saved"}"#);
        let mut replay_req = ModelRequest::text_only(
            vec![assistant, result],
            crate::prompt::ResponseFormatSpec::None,
        );
        replay_req.ui_references = Some(refs.clone());
        let projected = crate::ui_model_ids::project_request(&replay_req);
        let replayed_args: Value =
            serde_json::from_str(&projected.messages[0].tool_calls[0].arguments_json).unwrap();
        assert_eq!(replayed_args["target_ref"], "dev2");
        let replayed_result: Value = serde_json::from_str(&projected.messages[1].text).unwrap();
        assert!(replayed_result.get("input_notice").is_none());

        // Exact approval comparison treats devN and native public reference as equal.
        assert!(crate::ui_model_ids::matches_display_with_references(
            "system_read_info",
            r#"{"target_ref":"dev1"}"#,
            r#"{"target_ref":"pub-mac"}"#,
            Some(&refs),
            &[],
        ));
        assert!(crate::subagent::tools::same_arguments(
            &refs,
            crate::tool_names::SUBAGENT_MANAGE,
            r#"{"name":"w","instructions":"i","device_refs":["dev1"]}"#,
            r#"{"name":"w","instructions":"i","device_refs":["pub-mac"]}"#,
        ));

        // Real manage_memories schema from data_tools::memory_registry uses top-level oneOf
        // without top-level properties; devN aliases in target_ref must resolve cleanly there too.
        let real_memory_tool = crate::ai_agent::data_tools::memory_registry(&Default::default())
            .into_iter()
            .find(|tool| tool.name() == crate::tool_names::MEMORY_MANAGE)
            .expect("memory_manage tool")
            .spec;
        let mut real_mem_req =
            ModelRequest::text_only(Vec::new(), crate::prompt::ResponseFormatSpec::None);
        real_mem_req.tools = vec![real_memory_tool];
        real_mem_req.ui_references = Some(refs.clone());
        let make_real_mem_turn = || ModelTurn {
            text: String::new(),
            tool_calls: vec![
                ToolCall {
                    id: "m-rem".into(),
                    name: crate::tool_names::MEMORY_MANAGE.into(),
                    arguments_json: json!({
                        "operation": "remember",
                        "kind": "fact",
                        "scope": "current_device",
                        "target_ref": "dev1",
                        "content": "Real schema remembers dev1 in content"
                    })
                    .to_string(),
                },
                ToolCall {
                    id: "m-upd".into(),
                    name: crate::tool_names::MEMORY_MANAGE.into(),
                    arguments_json: json!({
                        "operation": "update",
                        "memory_id": "mem1",
                        "expected_revision": 1,
                        "scope": "current_device",
                        "target_ref": "dev2",
                        "content": "Updated for dev2"
                    })
                    .to_string(),
                },
            ],
            stop_reason: crate::chat::StopReason::ToolUse,
            usage: Default::default(),
            provider_meta: Default::default(),
        };
        let mut real_mgr = make_real_mem_turn();
        normalize_model_turn(&mut real_mgr, &real_mem_req);
        let real_ingress = AgentTurnIngress::capture(&real_mem_req).expect("agent ingress");
        let mut real_oss = make_real_mem_turn();
        real_ingress.apply(&mut real_oss);
        assert_eq!(real_mgr.tool_calls, real_oss.tool_calls);

        let rem_args: Value = serde_json::from_str(&real_mgr.tool_calls[0].arguments_json).unwrap();
        assert_eq!(rem_args["target_ref"], "pub-mac");
        assert_eq!(rem_args["content"], "Real schema remembers dev1 in content");
        assert_eq!(real_mgr.provider_meta.normalized_inputs["m-rem"].notice, "");

        let upd_args: Value = serde_json::from_str(&real_mgr.tool_calls[1].arguments_json).unwrap();
        assert_eq!(upd_args["target_ref"], "pub-linux");
        assert_eq!(real_mgr.provider_meta.normalized_inputs["m-upd"].notice, "");
    }

    #[test]
    fn b5_source_device_projects_session_alias_for_manager_and_oss_and_omits_foreign() {
        let mut refs = UiReferenceState::default();
        let d1 = request_device("desk-a", Some("Alpha"));
        refs.observe_request_devices(&[d1], Some("inst-1")).unwrap();
        let oss_binding = crate::native_ids::stable(
            crate::native_ids::Kind::AgentDeviceBinding,
            &("inst-1", "desk-a"),
        );

        // Current memories projection
        let mut current = ChatMessage::text(
            "cm1",
            ChatRole::User,
            json!({
                "format_version": 1,
                "notice": crate::ai_agent::current_memory::CURRENT_MEMORY_NOTICE,
                "memory_state_generation": 1,
                "memories": [
                    {"memory_id": "mem-1", "device": oss_binding, "summary": "Alpha summary"},
                    {"memory_id": "mem-2", "device": "foreign-uuid", "summary": "Other summary"}
                ]
            })
            .to_string(),
        );
        current.data_envelope = Some(test_envelope(
            "cm1",
            "agent-data-source",
            crate::model_message_labels::sources::CURRENT_MEMORIES,
            &current.text,
        ));
        refs.project_current_memories(&mut current);
        let projected: Value = serde_json::from_str(&current.text).unwrap();
        assert_eq!(projected["memories"][0]["device"], "dev1");
        assert!(projected["memories"][1].get("device").is_none());
        assert_eq!(projected["memories"][1]["summary"], "Other summary");

        // search_memories tool result projection
        let mut search = ChatMessage::tool_result(
            "sm1",
            "call-sm",
            json!({
                "memories": [
                    {"memory_id": "m1", "source_device": {"device_ref": "desk-a", "current_name": "Alpha", "historical": false}},
                    {"memory_id": "m2", "source_device": {"device_ref": "other-uuid", "current_name": "Beta", "historical": true}}
                ]
            })
            .to_string(),
        );
        search.data_envelope = Some(test_envelope(
            "sm1",
            "agent-data",
            "memory_search",
            &search.text,
        ));
        crate::agent_data_model::project_message(&mut search, Some(&refs));
        let search_val: Value = serde_json::from_str(&search.text).unwrap();
        assert_eq!(
            search_val["memories"][0]["source_device"]["device_ref"],
            "dev1"
        );
        assert!(
            search_val["memories"][1]["source_device"]
                .get("device_ref")
                .is_none()
        );
        assert_eq!(
            search_val["memories"][1]["source_device"]["current_name"],
            "Beta"
        );
    }

    #[test]
    fn b5_display_sink_formats_live_events_and_falls_back_for_removed_devices() {
        let mut session = PersistedAgentSession::new(
            "conv-1",
            "actor-1",
            "",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-01-01T00:00:00Z",
        );
        session
            .ui_references
            .observe_request_devices(
                &[
                    request_device("pub-mac", Some("Studio Mac")),
                    request_device("pub-removed", None),
                ],
                None,
            )
            .unwrap();

        let mut originals = BTreeMap::new();
        originals.insert(
            "call-1".into(),
            NormalizedInput {
                original: json!({"target_ref": "dev1", "content": "dev1"}).to_string(),
                notice: String::new(),
            },
        );
        originals.insert(
            "call-2".into(),
            NormalizedInput {
                original: json!({"device_refs": ["dev1", "dev2"], "name": "worker"}).to_string(),
                notice: String::new(),
            },
        );

        let mut inner = CaptureSink::default();
        {
            // Only d1 is currently visible; d2 is missing from request_devices.
            let mut display = DisplaySink::from_session(
                &mut inner,
                &session,
                &[request_device("pub-mac", Some("Studio Mac"))],
                Some(&originals),
            );
            display.on_tool_started(
                "memory_manage",
                "call-1",
                &json!({"target_ref": "pub-mac", "content": "dev1"}).to_string(),
            );
            display.on_awaiting_approval(
                crate::tool_names::SUBAGENT_MANAGE,
                "call-2",
                &json!({"device_refs": ["pub-mac", "pub-removed"], "name": "worker"}).to_string(),
            );
        }

        let started: Value = serde_json::from_str(&inner.started[0].2).unwrap();
        assert_eq!(started["target_ref"], "Studio Mac");
        assert_eq!(started["content"], "dev1");

        let awaiting: Value = serde_json::from_str(&inner.awaiting[0].2).unwrap();
        assert_eq!(
            awaiting["device_refs"],
            json!(["Studio Mac", "未知设备（dev2）"])
        );
    }
}
