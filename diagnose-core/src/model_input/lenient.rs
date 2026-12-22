//! Lenient normalization of model-supplied tool input against the
//! model-visible schema. Stored model output is never rewritten; callers apply
//! this to a derived copy before validation, permission planning and dispatch.
use serde_json::Value;

/// A normalized tool call's original model arguments and the notice telling
/// the model which fields the server ignored or treated as omitted.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NormalizedInput {
    pub original: String,
    pub notice: String,
}

/// Fields the normalization removed or inferred, reported back to the model.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Normalized {
    /// Undeclared fields removed from a non-side-effecting tool input.
    pub ignored: Vec<String>,
    /// Optional, non-nullable fields whose `null` was treated as omitted.
    pub nulls: Vec<String>,
    /// Missing `oneOf` discriminator fields unambiguously inferred from variant-unique fields.
    pub inferred: Vec<String>,
}

impl Normalized {
    pub fn is_empty(&self) -> bool {
        self.ignored.is_empty() && self.nulls.is_empty() && self.inferred.is_empty()
    }

    /// One model-facing sentence, empty when nothing changed.
    pub fn notice(&self) -> String {
        let mut parts = vec![];
        if !self.ignored.is_empty() {
            parts.push(format!(
                "Ignored unsupported input fields: {}.",
                self.ignored.join(", ")
            ));
        }
        if !self.nulls.is_empty() {
            parts.push(format!(
                "Null optional fields were treated as omitted: {}.",
                self.nulls.join(", ")
            ));
        }
        if !self.inferred.is_empty() {
            parts.push(format!(
                "Inferred missing discriminator fields: {}.",
                self.inferred.join(", ")
            ));
        }
        parts.join(" ")
    }
}

/// Fields this normalization never removes, at any level. Target and scope
/// selectors keep their strict meaning (omission can infer a target or widen a
/// scope); native reference names and server-owned metadata keep their explicit
/// validation errors instead of being silently dropped.
const PROTECTED_FIELDS: &[&str] = &[
    "target_ref",
    "window_id",
    "root_id",
    "element_id",
    "output_id",
    "display",
    "application_id",
    "directory_request_id",
    "application_scope",
    "application",
    "target",
    "root",
    "window",
    "element",
    "item_id",
    "resource_scope",
    "operation_scope",
];

pub fn normalize(schema: &Value, value: &mut Value, ignore_extra: bool) -> Normalized {
    let mut report = Normalized::default();
    walk(schema, value, "", ignore_extra, &mut report);
    report
}

fn infer_one_of_discriminator(
    schema: &Value,
    object: &mut serde_json::Map<String, Value>,
    path: &str,
    report: &mut Normalized,
) {
    if object.is_empty() {
        return;
    }
    let Some(variants) = schema["oneOf"].as_array().filter(|v| v.len() >= 2) else {
        return;
    };
    let Some(first_required) = variants[0]["required"].as_array() else {
        return;
    };

    let mut candidate_discriminators = Vec::new();
    for field in first_required.iter().filter_map(Value::as_str) {
        if PROTECTED_FIELDS.contains(&field) || object.contains_key(field) {
            continue;
        }
        let all_require_field = variants.iter().all(|variant| {
            variant["required"]
                .as_array()
                .is_some_and(|req| req.iter().any(|item| item.as_str() == Some(field)))
        });
        if !all_require_field {
            continue;
        }
        let mut const_values = Vec::with_capacity(variants.len());
        let mut all_distinct_string_consts = true;
        for variant in variants {
            let Some(const_val) = variant["properties"][field]["const"].as_str() else {
                all_distinct_string_consts = false;
                break;
            };
            if const_values.contains(&const_val) {
                all_distinct_string_consts = false;
                break;
            }
            const_values.push(const_val);
        }
        if all_distinct_string_consts {
            candidate_discriminators.push((field, const_values));
        }
    }

    if candidate_discriminators.len() != 1 {
        return;
    }
    let (disc, const_values) = candidate_discriminators.pop().unwrap();

    let mut matching_variants = Vec::new();
    for (index, variant) in variants.iter().enumerate() {
        let Some(props) = variant["properties"].as_object() else {
            continue;
        };
        let has_unique_present_key = object.keys().any(|key| {
            props.contains_key(key)
                && variants.iter().enumerate().all(|(other_index, other)| {
                    other_index == index
                        || !other["properties"]
                            .as_object()
                            .is_some_and(|other_props| other_props.contains_key(key))
                })
        });
        if !has_unique_present_key {
            continue;
        }
        let mut candidate = object.clone();
        let inserted = Value::String(const_values[index].to_string());
        candidate.insert(disc.to_string(), inserted.clone());
        if super::check(schema, &Value::Object(candidate), "$", 0).is_ok() {
            matching_variants.push(inserted);
        }
    }

    if matching_variants.len() == 1 {
        let inserted = matching_variants.pop().unwrap();
        report
            .inferred
            .push(format!("{}={}", join(path, disc), inserted));
        object.insert(disc.to_string(), inserted);
    }
}

fn walk(
    schema: &Value,
    value: &mut Value,
    path: &str,
    ignore_extra: bool,
    report: &mut Normalized,
) {
    match value {
        Value::Object(object) => {
            infer_one_of_discriminator(schema, object, path, report);
            let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
                return;
            };
            let required = schema["required"]
                .as_array()
                .map(|fields| fields.iter().filter_map(Value::as_str).collect::<Vec<_>>())
                .unwrap_or_default();
            // A variant declaring a property this level does not list may
            // legitimize that key; variants that only constrain listed fields
            // or name required fields cannot.
            let combined = ["oneOf", "anyOf"].iter().any(|key| {
                schema[key].as_array().is_some_and(|variants| {
                    variants.iter().any(|variant| {
                        variant["properties"].as_object().is_some_and(|declared| {
                            declared.keys().any(|name| !properties.contains_key(name))
                        })
                    })
                })
            });
            let keys = object.keys().cloned().collect::<Vec<_>>();
            for key in keys {
                if PROTECTED_FIELDS.contains(&key.as_str()) {
                    if let (Some(property), Some(child)) =
                        (properties.get(&key), object.get_mut(&key))
                    {
                        walk(property, child, &join(path, &key), ignore_extra, report);
                    }
                    continue;
                }
                let field = join(path, &key);
                match properties.get(&key) {
                    Some(property) => {
                        if object[&key].is_null()
                            && !required.contains(&key.as_str())
                            && !allows_null(property)
                        {
                            object.remove(&key);
                            report.nulls.push(field);
                        } else if let Some(child) = object.get_mut(&key) {
                            walk(property, child, &field, ignore_extra, report);
                        }
                    }
                    None if ignore_extra
                        && !combined
                        && schema["additionalProperties"] == Value::Bool(false) =>
                    {
                        object.remove(&key);
                        report.ignored.push(field);
                    }
                    None => {}
                }
            }
        }
        Value::Array(items) => {
            if let Some(item_schema) = schema.get("items") {
                for (index, item) in items.iter_mut().enumerate() {
                    walk(
                        item_schema,
                        item,
                        &format!("{path}[{index}]"),
                        ignore_extra,
                        report,
                    );
                }
            }
        }
        _ => {}
    }
}

/// Normalize the tool calls of one agent turn once, at the host, before the
/// output envelope binds them: each call gets a session-unique id, then its
/// input is normalized. Every later consumer sees only this copy.
pub fn normalize_model_turn(
    turn: &mut crate::chat::ModelTurn,
    request: &crate::seam::ModelRequest,
) {
    if request.use_case == crate::model_profile::ModelUseCase::Agent {
        crate::tool_call_ids::make_unique(turn, &request.issued_call_ids);
        let device_aliases = request
            .ui_references
            .as_ref()
            .map(crate::ui_references::UiReferenceState::device_alias_map)
            .unwrap_or_default();
        normalize_turn_tools_with_devices(
            turn,
            &request.tools,
            request.recovery_tools.as_deref().unwrap_or_default(),
            &device_aliases,
        );
    }
}

/// What [`normalize_model_turn`] needs from an agent request, captured before
/// a seam moves the request into its provider call.
pub struct AgentTurnIngress {
    recovery_tools: Option<std::sync::Arc<[crate::registry::RegisteredTool]>>,
    tools: Vec<crate::chat::ToolSpec>,
    issued_call_ids: std::collections::BTreeSet<String>,
    device_aliases: std::collections::BTreeMap<String, String>,
}

impl AgentTurnIngress {
    /// Only agent turns are normalized.
    pub fn capture(request: &crate::seam::ModelRequest) -> Option<Self> {
        (request.use_case == crate::model_profile::ModelUseCase::Agent).then(|| Self {
            tools: request.tools.clone(),
            recovery_tools: request.recovery_tools.clone(),
            issued_call_ids: request.issued_call_ids.clone(),
            device_aliases: request
                .ui_references
                .as_ref()
                .map(crate::ui_references::UiReferenceState::device_alias_map)
                .unwrap_or_default(),
        })
    }

    pub fn apply(&self, turn: &mut crate::chat::ModelTurn) {
        crate::tool_call_ids::make_unique(turn, &self.issued_call_ids);
        normalize_turn_tools_with_devices(
            turn,
            &self.tools,
            self.recovery_tools.as_deref().unwrap_or_default(),
            &self.device_aliases,
        );
    }
}

pub fn normalize_turn_tools(turn: &mut crate::chat::ModelTurn, tools: &[crate::chat::ToolSpec]) {
    normalize_turn_tools_with_devices(turn, tools, &[], &std::collections::BTreeMap::new());
}

fn normalize_turn_tools_with_devices(
    turn: &mut crate::chat::ModelTurn,
    tools: &[crate::chat::ToolSpec],
    recovery_tools: &[crate::registry::RegisteredTool],
    device_aliases: &std::collections::BTreeMap<String, String>,
) {
    for call in &mut turn.tool_calls {
        let Some(spec) = tools
            .iter()
            .chain(recovery_tools.iter().map(|tool| &tool.spec))
            .find(|tool| tool.name == call.name)
        else {
            continue;
        };
        let Ok(mut value) = serde_json::from_str::<Value>(&call.arguments_json) else {
            continue;
        };
        let mut spec = spec.clone();
        crate::ui_model_ids::project_tool(&mut spec);
        let alias_resolved = resolve_device_aliases(
            &call.name,
            &spec.parameters_schema,
            &mut value,
            device_aliases,
        );
        // Never turn a file-specific request into an unbounded directory scan.
        let range_selection =
            call.name == crate::tool_names::READ_TEXT_FILE && value.get("ranges").is_some();
        if range_selection && !value["ranges"].is_array() {
            continue;
        }
        let strict_selector = range_selection
            || (matches!(
                call.name.as_str(),
                "read_process_list"
                    | "read_service_status"
                    | "list_applications"
                    | "inspect_desktop_ui"
            ) && ["queries", "query_target", "ignore_case"]
                .iter()
                .any(|k| value.get(k).is_some()))
            || (call.name == crate::conversation_attachment::READ_ATTACHMENT_TOOL
                && [
                    "queries",
                    "ignore_case",
                    "before_context",
                    "after_context",
                    "query_target",
                ]
                .iter()
                .any(|key| value.get(key).is_some()))
            || matches!(
                call.name.as_str(),
                crate::tool_names::SEARCH_TEXT_FILES | crate::tool_names::INSPECT_FILES
            ) && !value["file"].is_null()
            || (call.name == crate::tool_names::INSPECT_FILES && value.get("file_name").is_some())
            || (matches!(
                call.name.as_str(),
                crate::tool_names::READ_TEXT_FILE | crate::tool_names::SEARCH_TEXT_FILES
            ) && value.get("query_target").is_some());
        let report = normalize(
            &spec.parameters_schema,
            &mut value,
            !strict_selector && lenient(&call.name),
        );
        if report.is_empty() && !alias_resolved {
            continue;
        }
        let original = std::mem::replace(&mut call.arguments_json, value.to_string());
        turn.provider_meta.normalized_inputs.insert(
            call.id.clone(),
            NormalizedInput {
                original,
                notice: report.notice(),
            },
        );
    }
}

fn schema_declares_top_level_property(schema: &Value, field: &str) -> bool {
    if schema
        .get("properties")
        .and_then(Value::as_object)
        .is_some_and(|props| props.contains_key(field))
    {
        return true;
    }
    ["oneOf", "anyOf", "allOf"].iter().any(|key| {
        schema
            .get(*key)
            .and_then(Value::as_array)
            .is_some_and(|variants| {
                variants.iter().any(|variant| {
                    variant
                        .get("properties")
                        .and_then(Value::as_object)
                        .is_some_and(|props| props.contains_key(field))
                })
            })
    })
}

/// Resolves per-session `devN` aliases to public device references in
/// schema-declared device target fields only; free-text fields stay intact.
fn resolve_device_aliases(
    tool_name: &str,
    schema: &Value,
    value: &mut Value,
    device_aliases: &std::collections::BTreeMap<String, String>,
) -> bool {
    if device_aliases.is_empty() {
        return false;
    }
    let Some(object) = value.as_object_mut() else {
        return false;
    };
    let mut changed = false;

    if schema_declares_top_level_property(schema, "target_ref")
        && let Some(target) = object.get_mut("target_ref")
        && let Some(native) = target.as_str().and_then(|alias| device_aliases.get(alias))
    {
        *target = Value::String(native.clone());
        changed = true;
    }

    if schema_declares_top_level_property(schema, "device_refs")
        && let Some(refs) = object.get_mut("device_refs").and_then(Value::as_array_mut)
    {
        for item in refs {
            if let Some(native) = item.as_str().and_then(|alias| device_aliases.get(alias)) {
                *item = Value::String(native.clone());
                changed = true;
            }
        }
    }

    if tool_name == crate::permission_tools::REQUEST_CAPABILITY_GRANTS_TOOL_NAME
        && let Some(items) = object.get_mut("items").and_then(Value::as_array_mut)
    {
        for item in items {
            if let Some(target) = item.pointer_mut("/exact_input/target_ref")
                && let Some(native) = target.as_str().and_then(|alias| device_aliases.get(alias))
            {
                *target = Value::String(native.clone());
                changed = true;
            }
        }
    }

    changed
}

/// Undeclared fields are ignored only for tools whose effect cannot widen or
/// change a device, external or persistent outcome. Unknown tools stay strict.
fn lenient(name: &str) -> bool {
    use crate::registry::ToolEffect;
    use desk_agent_protocol::capability_provider::CapabilityEffect;
    if let Some(capability) =
        crate::ai_agent::ai_agent_provider_registry_ref().capability_for_tool(name)
    {
        let effect = capability.wire.effect;
        return !effect.is_side_effecting()
            && !matches!(
                effect,
                CapabilityEffect::ExportData | CapabilityEffect::CaptureScreen
            );
    }
    builtin_effects().get(name).is_some_and(|effect| {
        matches!(
            effect,
            ToolEffect::ReadOnly
                | ToolEffect::ActionPreview
                | ToolEffect::ExternalRead
                | ToolEffect::WaitTask
                | ToolEffect::RunProjection
                | ToolEffect::CapabilityDiscovery
                | ToolEffect::ConversationHistory
                | ToolEffect::AgentHistory
                | ToolEffect::MemoryQuery
                | ToolEffect::ScheduleQuery
                | ToolEffect::SubAgentQuery
                | ToolEffect::SkillLoading
        )
    })
}

fn builtin_effects() -> &'static std::collections::BTreeMap<String, crate::registry::ToolEffect> {
    static EFFECTS: std::sync::OnceLock<
        std::collections::BTreeMap<String, crate::registry::ToolEffect>,
    > = std::sync::OnceLock::new();
    EFFECTS.get_or_init(|| {
        crate::capability_disclosure::capability_discovery_tool_registry()
            .into_iter()
            .chain(crate::task_status_tools::task_status_tool_registry())
            .chain(crate::subagent::tools::registry())
            .chain(crate::goal_tools::registry())
            .chain(crate::owner_question::registry())
            .chain(crate::goal_tools::open_registry())
            .chain(crate::directory_tools::registry())
            .chain(crate::schedule::proposal::registry())
            .chain(crate::skills::authoring::registry())
            .chain(crate::conversation_history::conversation_history_tool_registry())
            .chain(crate::wait_tools::wait_tool_registry())
            .chain(crate::read_tools::read_tool_registry())
            .chain(std::iter::once(crate::ai_agent::exec_command_tool()))
            .map(|tool| (tool.spec.name.clone(), tool.effect))
            .collect()
    })
}

fn allows_null(schema: &Value) -> bool {
    match &schema["type"] {
        Value::String(kind) => kind == "null",
        Value::Array(kinds) => kinds.iter().any(|kind| kind == "null"),
        // Untyped or combinator schemas keep null for the validator to judge.
        _ => true,
    }
}

fn join(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.into()
    } else {
        format!("{path}.{key}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Value {
        json!({
            "type":"object","additionalProperties":false,
            "required":["command"],
            "properties":{
                "command":{"type":"string"},
                "cwd":{"type":"string"},
                "clear":{"type":["string","null"]},
                "target_ref":{"type":"string"},
                "steps":{"type":"array","items":{
                    "type":"object","additionalProperties":false,
                    "properties":{"kind":{"type":"string"},"note":{"type":"string"}}
                }},
                "action":{"oneOf":[{"type":"object","properties":{"other":{"type":"integer"}}}],"type":"object",
                    "additionalProperties":false,"properties":{"kind":{"type":"string"}}}
            }
        })
    }

    #[test]
    fn optional_nulls_are_omitted_but_required_nullable_and_selection_nulls_stay() {
        let mut value = json!({"command":null,"cwd":null,"clear":null,"target_ref":null});
        let report = normalize(&schema(), &mut value, false);
        assert_eq!(
            value,
            json!({"command":null,"clear":null,"target_ref":null})
        );
        assert_eq!(report.nulls, ["cwd"]);
        assert!(report.ignored.is_empty());
    }

    #[test]
    fn protected_selectors_aliases_and_server_fields_are_never_removed() {
        let mut value = json!({
            "command":"pwd","window_id":null,"target_ref":"a","root":{"id":"x"},
            "item_id":"i","steps":[{"kind":"a","target_ref":"b"}]
        });
        let original = value.clone();
        let schema = json!({"type":"object","additionalProperties":false,
            "properties":{"command":{"type":"string"},"window_id":{"type":"string"},
                "steps":{"type":"array","items":{"type":"object","additionalProperties":false,
                    "properties":{"kind":{"type":"string"}}}}}});
        let report = normalize(&schema, &mut value, true);
        assert_eq!(value, original);
        assert!(report.is_empty());
    }

    #[test]
    fn extras_are_dropped_only_when_allowed_and_never_inside_combinators() {
        let input = json!({
            "command":"pwd","dry_run":true,
            "steps":[{"kind":"a","extra":1,"note":null}],
            "action":{"kind":"x","other":2}
        });
        let mut strict = input.clone();
        let report = normalize(&schema(), &mut strict, false);
        assert_eq!(strict["dry_run"], true);
        assert!(report.ignored.is_empty());
        assert_eq!(report.nulls, ["steps[0].note"]);

        let mut lenient = input;
        let report = normalize(&schema(), &mut lenient, true);
        assert_eq!(
            lenient,
            json!({"command":"pwd","steps":[{"kind":"a"}],"action":{"kind":"x","other":2}})
        );
        assert_eq!(report.ignored, ["dry_run", "steps[0].extra"]);
        assert_eq!(
            report.notice(),
            "Ignored unsupported input fields: dry_run, steps[0].extra. Null optional fields were treated as omitted: steps[0].note."
        );
    }
}

#[cfg(test)]
mod turn_tests {
    use super::*;
    use crate::chat::{ModelTurn, ToolCall};
    use crate::prompt::ResponseFormatSpec;
    use crate::seam::ModelRequest;
    use serde_json::json;

    fn request(names: &[&str]) -> ModelRequest {
        let registry = crate::ai_agent::ai_agent_provider_registry();
        let mut request = ModelRequest::text_only(vec![], ResponseFormatSpec::None);
        request.tools = names
            .iter()
            .map(|name| {
                let mut tool = registry
                    .capability_for_tool(name)
                    .unwrap()
                    .registered_tool();
                crate::request_devices::add_target_selector(&mut tool, false);
                tool.spec
            })
            .collect();
        request
    }

    fn turn(calls: &[(&str, Value)]) -> ModelTurn {
        ModelTurn {
            tool_calls: calls
                .iter()
                .enumerate()
                .map(|(index, (name, input))| ToolCall {
                    id: format!("call-{index}"),
                    name: (*name).into(),
                    arguments_json: input.to_string(),
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn both_ingress_paths_use_only_the_current_recovery_definitions() {
        let mut request = request(&[]);
        let mut tool = crate::ai_agent::ai_agent_provider_registry()
            .capability_for_tool("inspect_desktop_ui")
            .unwrap()
            .registered_tool();
        crate::request_devices::add_target_selector(&mut tool, false);
        request.recovery_tools = Some(vec![tool].into());
        request.issued_call_ids.insert("call-0".into());
        let input = json!({"target_ref":"a","query":"test","extra":true});
        for capture in [true, false] {
            let mut turn = turn(&[
                ("inspect_desktop_ui", input.clone()),
                ("unknown", input.clone()),
            ]);
            if capture {
                AgentTurnIngress::capture(&request)
                    .unwrap()
                    .apply(&mut turn);
            } else {
                normalize_model_turn(&mut turn, &request);
            }
            let first = &turn.tool_calls[0];
            assert_ne!(first.id, "call-0");
            assert_eq!(
                serde_json::from_str::<Value>(&first.arguments_json).unwrap(),
                json!({"target_ref":"a","query":"test"})
            );
            assert_eq!(
                turn.provider_meta.normalized_inputs[&first.id].original,
                input.to_string()
            );
            assert_eq!(turn.tool_calls[1].arguments_json, input.to_string());
            assert!(request.tools.is_empty());
        }
    }

    #[test]
    fn read_tools_drop_extras_side_effecting_tools_keep_them_and_selectors_survive() {
        let request = request(&["inspect_desktop_ui", "update_text_file"]);
        let mut turn = turn(&[
            (
                "inspect_desktop_ui",
                json!({"target_ref":"a","query":"Calculator","verbose":true,"max_depth":null}),
            ),
            (
                "update_text_file",
                json!({"file_version_id":"v1","replacement":"x","dry_run":true}),
            ),
        ]);
        let original_read = turn.tool_calls[0].arguments_json.clone();
        let original_update = turn.tool_calls[1].arguments_json.clone();
        normalize_model_turn(&mut turn, &request);
        assert_eq!(
            turn.provider_meta.normalized_inputs["call-0"].original,
            original_read
        );
        let read: Value = serde_json::from_str(&turn.tool_calls[0].arguments_json).unwrap();
        assert_eq!(read, json!({"target_ref":"a","query":"Calculator"}));
        assert_eq!(
            turn.provider_meta.normalized_inputs["call-0"].notice,
            "Ignored unsupported input fields: verbose. Null optional fields were treated as omitted: max_depth."
        );
        assert_eq!(turn.tool_calls[1].arguments_json, original_update);
        assert!(!turn.provider_meta.normalized_inputs.contains_key("call-1"));
    }

    #[test]
    fn unchanged_unparsable_unknown_and_non_agent_calls_keep_their_bytes() {
        let request = request(&["inspect_desktop_ui"]);
        let inputs = [
            ("inspect_desktop_ui", "{\"queries\": [\"a\"]}".to_string()),
            ("inspect_desktop_ui", "{not json".to_string()),
            ("unknown_tool", "{\"x\":null}".to_string()),
        ];
        let mut turn = ModelTurn {
            tool_calls: inputs
                .iter()
                .enumerate()
                .map(|(index, (name, input))| ToolCall {
                    id: format!("call-{index}"),
                    name: (*name).into(),
                    arguments_json: input.clone(),
                })
                .collect(),
            ..Default::default()
        };
        normalize_model_turn(&mut turn, &request);
        for (call, (_, input)) in turn.tool_calls.iter().zip(&inputs) {
            assert_eq!(&call.arguments_json, input);
        }
        assert!(turn.provider_meta.normalized_inputs.is_empty());

        let mut review = request.clone();
        review.use_case = crate::model_profile::ModelUseCase::Approval;
        let mut turn = turn_with_extra();
        let before = turn.clone();
        normalize_model_turn(&mut turn, &review);
        assert_eq!(turn, before);
    }

    fn turn_with_extra() -> ModelTurn {
        turn(&[("inspect_desktop_ui", json!({"query":"a","verbose":true}))])
    }

    #[test]
    fn notices_stay_outside_the_bytes_bound_by_the_output_envelope() {
        let mut turn = turn_with_extra();
        normalize_model_turn(&mut turn, &request(&["inspect_desktop_ui"]));
        assert!(!turn.provider_meta.normalized_inputs.is_empty());
        let mut message = crate::chat::ChatMessage::agent_tool_calls(
            "m",
            turn.text.clone(),
            turn.tool_calls.iter().map(|call| call.to_ref()).collect(),
        );
        let bound = crate::model_egress::message_content_bytes(&message).unwrap();
        message.normalized_inputs = turn.provider_meta.normalized_inputs.clone();
        assert_eq!(
            crate::model_egress::message_content_bytes(&message).unwrap(),
            bound
        );
        assert_eq!(
            crate::model_egress::model_turn_content_bytes(&turn).unwrap(),
            bound
        );
    }

    #[test]
    fn resolves_device_aliases_declared_inside_top_level_combinators() {
        let mut refs = crate::ui_references::UiReferenceState::default();
        refs.ensure_device_alias("pub-mac").unwrap();
        refs.ensure_device_alias("pub-linux").unwrap();

        let tools = vec![
            crate::chat::ToolSpec {
                name: "one_of_tool".into(),
                description: "oneOf".into(),
                parameters_schema: json!({
                    "type": "object",
                    "oneOf": [
                        {"type": "object", "properties": {"target_ref": {"type": "string"}, "content": {"type": "string"}}},
                        {"type": "object", "properties": {"other": {"type": "string"}}}
                    ]
                }),
            },
            crate::chat::ToolSpec {
                name: "any_of_tool".into(),
                description: "anyOf".into(),
                parameters_schema: json!({
                    "type": "object",
                    "anyOf": [
                        {"type": "object", "properties": {"device_refs": {"type": "array", "items": {"type": "string"}}}}
                    ]
                }),
            },
            crate::chat::ToolSpec {
                name: "all_of_tool".into(),
                description: "allOf".into(),
                parameters_schema: json!({
                    "type": "object",
                    "allOf": [
                        {"type": "object", "properties": {"target_ref": {"type": "string"}}}
                    ]
                }),
            },
        ];

        let mut request = crate::seam::ModelRequest::text_only(
            Vec::new(),
            crate::prompt::ResponseFormatSpec::None,
        );
        request.tools = tools;
        request.ui_references = Some(refs);

        let mut turn = ModelTurn {
            tool_calls: vec![
                ToolCall {
                    id: "c1".into(),
                    name: "one_of_tool".into(),
                    arguments_json: json!({"target_ref": "dev1", "content": "keep dev1 in text"})
                        .to_string(),
                },
                ToolCall {
                    id: "c2".into(),
                    name: "any_of_tool".into(),
                    arguments_json: json!({"device_refs": ["dev1", "dev2"]}).to_string(),
                },
                ToolCall {
                    id: "c3".into(),
                    name: "all_of_tool".into(),
                    arguments_json: json!({"target_ref": "dev2"}).to_string(),
                },
            ],
            ..Default::default()
        };

        normalize_model_turn(&mut turn, &request);

        let args1: Value = serde_json::from_str(&turn.tool_calls[0].arguments_json).unwrap();
        assert_eq!(args1["target_ref"], "pub-mac");
        assert_eq!(args1["content"], "keep dev1 in text");

        let args2: Value = serde_json::from_str(&turn.tool_calls[1].arguments_json).unwrap();
        assert_eq!(args2["device_refs"], json!(["pub-mac", "pub-linux"]));

        let args3: Value = serde_json::from_str(&turn.tool_calls[2].arguments_json).unwrap();
        assert_eq!(args3["target_ref"], "pub-linux");
    }

    fn memory_request() -> crate::seam::ModelRequest {
        let mut req = crate::seam::ModelRequest::text_only(
            Vec::new(),
            crate::prompt::ResponseFormatSpec::None,
        );
        req.tools = crate::ai_agent::data_tools::memory_registry(&Default::default())
            .into_iter()
            .filter(|tool| tool.name() == crate::ai_agent::data_tools::MANAGE_MEMORIES)
            .map(|tool| tool.spec)
            .collect();
        assert_eq!(req.tools.len(), 1);
        req
    }

    #[test]
    fn infers_unambiguous_one_of_discriminator_for_update_text_file() {
        let req = request(&["update_text_file"]);
        let mut projected = req.tools[0].clone();
        crate::ui_model_ids::project_tool(&mut projected);

        // 1. Omitting `kind` with `edits` infers `"kind":"edit"`.
        let original_edit = json!({
            "file": "f4",
            "change": {
                "edits": [{"old_text": "before", "new_text": "after"}]
            }
        });
        let mut turn_edit = turn(&[("update_text_file", original_edit.clone())]);
        normalize_model_turn(&mut turn_edit, &req);
        let normalized_edit: Value =
            serde_json::from_str(&turn_edit.tool_calls[0].arguments_json).unwrap();
        assert_eq!(normalized_edit["change"]["kind"], "edit");
        assert_eq!(
            serde_json::from_str::<Value>(
                &turn_edit.provider_meta.normalized_inputs["call-0"].original
            )
            .unwrap(),
            original_edit
        );
        assert!(
            turn_edit.provider_meta.normalized_inputs["call-0"]
                .notice
                .contains(r#"Inferred missing discriminator fields: change.kind="edit"."#)
        );
        assert_eq!(
            crate::model_input::validate_format_reported(
                "update_text_file",
                &projected.parameters_schema,
                &normalized_edit
            ),
            Ok(())
        );

        // 2. Omitting `kind` with `content_utf8` infers `"kind":"write"`.
        let original_write = json!({
            "file": "f4",
            "change": {
                "content_utf8": "hello\n"
            }
        });
        let mut turn_write = turn(&[("update_text_file", original_write.clone())]);
        normalize_model_turn(&mut turn_write, &req);
        let normalized_write: Value =
            serde_json::from_str(&turn_write.tool_calls[0].arguments_json).unwrap();
        assert_eq!(normalized_write["change"]["kind"], "write");
        assert!(
            crate::model_input::validate_format_reported(
                "update_text_file",
                &projected.parameters_schema,
                &normalized_write
            )
            .is_ok()
        );
    }

    #[test]
    fn does_not_infer_ambiguous_invalid_or_any_of_discriminators() {
        let req = request(&["update_text_file", "list_applications"]);
        let both = json!({
            "file": "f4",
            "change": {
                "edits": [{"old_text": "a", "new_text": "b"}],
                "content_utf8": "hello"
            }
        });
        let wrong_kind = json!({
            "file": "f4",
            "change": {
                "kind": "write",
                "edits": [{"old_text": "a", "new_text": "b"}]
            }
        });
        let empty_change = json!({
            "file": "f4",
            "change": {}
        });
        let empty_edits = json!({
            "file": "f4",
            "change": {"edits": []}
        });
        let list_empty = json!({});

        let mut t = turn(&[
            ("update_text_file", both),
            ("update_text_file", wrong_kind),
            ("update_text_file", empty_change),
            ("update_text_file", empty_edits),
            ("list_applications", list_empty),
        ]);
        let originals: Vec<String> = t
            .tool_calls
            .iter()
            .map(|c| c.arguments_json.clone())
            .collect();
        normalize_model_turn(&mut t, &req);
        for (call, orig) in t.tool_calls.iter().zip(&originals) {
            assert_eq!(&call.arguments_json, orig);
        }
        assert!(t.provider_meta.normalized_inputs.is_empty());

        // `manage_memories` with shared fields only must NOT infer `operation="forget"`.
        let mem_req = memory_request();
        let incomplete_mem = json!({"memory_id": "mem1", "expected_revision": 1});
        let mut mem_turn = turn(&[("manage_memories", incomplete_mem)]);
        let mem_orig = mem_turn.tool_calls[0].arguments_json.clone();
        normalize_model_turn(&mut mem_turn, &mem_req);
        assert_eq!(mem_turn.tool_calls[0].arguments_json, mem_orig);
        assert!(mem_turn.provider_meta.normalized_inputs.is_empty());
    }
}
