//! Model-facing input assistance; protocol versions remain server-owned metadata.
use crate::chat::ToolSpec;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::OnceLock,
};

pub mod lenient;

/// Conversation tools the host exposes directly; they are never Provider
/// capabilities and are never loaded through capability discovery.
fn built_in_specs() -> impl Iterator<Item = ToolSpec> {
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
        .map(|tool| tool.spec)
        .chain(crate::schedule::management_tools::specs())
}

pub(crate) fn is_built_in_tool(name: &str) -> bool {
    static NAMES: OnceLock<BTreeSet<String>> = OnceLock::new();
    NAMES
        .get_or_init(|| {
            built_in_specs()
                .map(|spec| spec.name)
                .chain([crate::tool_names::SKILL_LOAD.to_string()])
                .collect()
        })
        .contains(name)
        || crate::ai_agent::data_tools::is_data_tool(name)
}

fn tools() -> &'static BTreeMap<String, ToolSpec> {
    static TOOLS: OnceLock<BTreeMap<String, ToolSpec>> = OnceLock::new();
    TOOLS.get_or_init(|| {
        crate::ai_agent::ai_agent_provider_registry()
            .registered_tools()
            .into_iter()
            .map(|tool| tool.spec)
            .chain(built_in_specs())
            .map(|spec| (spec.name.clone(), spec))
            .collect()
    })
}

pub fn hide_versions(schema: &mut Value) {
    if let Some(object) = schema.as_object_mut() {
        let fixed = object
            .get("properties")
            .and_then(|v| v.get("schema_version"))
            .and_then(|v| v.get("const"))
            .is_some();
        if fixed {
            object
                .get_mut("properties")
                .and_then(Value::as_object_mut)
                .unwrap()
                .remove("schema_version");
            if let Some(required) = object.get_mut("required").and_then(Value::as_array_mut) {
                required.retain(|v| v != "schema_version");
            }
        }
        for value in object.values_mut() {
            hide_versions(value);
        }
    } else if let Some(array) = schema.as_array_mut() {
        for value in array {
            hide_versions(value);
        }
    }
}

fn fill(schema: &Value, input: &mut Value, canonical: bool) {
    if let (Some(properties), Some(object)) =
        (schema["properties"].as_object(), input.as_object_mut())
    {
        for (name, schema) in properties {
            // Some native defaults already use omission in stored exact inputs.
            // Preserve that representation without inventing arguments at runtime.
            if schema["x-canonical-omit-default"] == true
                && let Some(default) = schema.get("default")
            {
                if canonical && object.get(name) == Some(default) {
                    object.remove(name);
                }
                continue;
            }
            if let Some(default) = schema.get("const").or_else(|| schema.get("default")) {
                object
                    .entry(name.clone())
                    .or_insert_with(|| default.clone());
            }
        }
        for (key, value) in object {
            if let Some(child) = properties.get(key) {
                fill(child, value, canonical);
            }
        }
    }
    if let Some(items) = input.as_array_mut() {
        for value in items {
            fill(&schema["items"], value, canonical);
        }
    }
    for key in ["oneOf", "anyOf", "allOf"] {
        if let Some(variants) = schema[key].as_array() {
            for variant in variants {
                if variant["properties"]["kind"]["const"].is_null()
                    || variant["properties"]["kind"]["const"] == input["kind"]
                {
                    fill(variant, input, canonical);
                }
            }
        }
    }
}

pub fn fill_versions(name: &str, input: &mut Value) {
    fill_arguments(name, input, false);
}

pub(crate) fn fill_canonical_arguments(name: &str, input: &mut Value) {
    fill_arguments(name, input, true);
}

fn fill_arguments(name: &str, input: &mut Value, canonical: bool) {
    if let Some(tool) = tools().get(name) {
        fill(&tool.parameters_schema, input, canonical);
    }
    if let Some(recipients) = input
        .pointer_mut("/draft/recipients")
        .and_then(Value::as_array_mut)
    {
        for recipient in recipients {
            if let Some(recipient) = recipient.as_object_mut() {
                recipient.entry("display_name").or_insert(Value::Null);
            }
        }
    }
    if matches!(name, "draft_prepare_email" | "draft_create_local")
        && let Some(draft) = input.get_mut("draft").and_then(Value::as_object_mut)
    {
        draft
            .entry("attachment_labels")
            .or_insert_with(|| json!([]));
    }
}

pub(crate) fn project_defaults(tool: &mut ToolSpec) {
    fn remove(schema: &mut Value, field: &str) {
        if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
            properties.remove(field);
        }
        if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
            required.retain(|key| key != field);
        }
    }
    if tool.name == "draft_prepare_email"
        && let Some(recipient) = tool
            .parameters_schema
            .pointer_mut("/properties/draft/properties/recipients/items")
        && let Some(required) = recipient.get_mut("required").and_then(Value::as_array_mut)
    {
        required.retain(|key| key != "display_name");
    }
    if tool.name == "draft_prepare_email"
        && let Some(draft) = tool.parameters_schema.pointer_mut("/properties/draft")
    {
        remove(draft, "attachment_labels");
    }
    if tool.name == "draft_create_local"
        && let Some(required) = tool
            .parameters_schema
            .pointer_mut("/properties/draft/required")
            .and_then(Value::as_array_mut)
    {
        required.retain(|key| key != "attachment_labels");
    }
}

pub(crate) fn project_fixed_arguments(tool: &str, value: &mut Value) {
    if tool == "draft_prepare_email"
        && let Some(draft) = value.get_mut("draft").and_then(Value::as_object_mut)
    {
        draft.remove("attachment_labels");
    }
}

pub(crate) fn project_protocol_versions(tool: &str, value: &mut Value) {
    if let Some(spec) = tools().get(tool) {
        project_versions(&spec.parameters_schema, value);
    }
}

/// Hide only schema-declared, matching fixed protocol versions. Unknown fields,
/// unsupported versions and arbitrary business payloads remain unchanged.
fn project_versions(schema: &Value, input: &mut Value) {
    if let (Some(properties), Some(object)) =
        (schema["properties"].as_object(), input.as_object_mut())
    {
        if let Some(version) = properties
            .get("schema_version")
            .and_then(|field| field.get("const"))
            && object.get("schema_version") == Some(version)
        {
            object.remove("schema_version");
        }
        for (key, value) in object {
            if let Some(child) = properties.get(key) {
                project_versions(child, value);
            }
        }
    }
    if let Some(items) = input.as_array_mut() {
        for value in items {
            project_versions(&schema["items"], value);
        }
    }
    for key in ["oneOf", "anyOf", "allOf"] {
        if let Some(variants) = schema[key].as_array() {
            for variant in variants {
                if variant["properties"]["kind"]["const"].is_null()
                    || variant["properties"]["kind"]["const"] == input["kind"]
                {
                    project_versions(variant, input);
                }
            }
        }
    }
}

#[cfg(test)]
mod protocol_version_tests {
    use super::*;

    #[test]
    fn registered_tool_defaults_preserve_exact_argument_identity() {
        fn check_defaults(tool: &str, schema: &Value, path: &str) {
            if let Some(properties) = schema["properties"].as_object() {
                for (field, property) in properties {
                    let path = format!("{path}.{field}");
                    let omit = property["x-canonical-omit-default"] == true;
                    let default = property.get("default");
                    if omit {
                        assert!(default.is_some(), "{tool} {path} has no default");
                        assert!(property.get("const").is_none(), "{tool} {path} is fixed");
                        assert!(
                            !schema["required"].as_array().is_some_and(|required| {
                                required.iter().any(|value| value == field.as_str())
                            }),
                            "{tool} {path} cannot omit a required field"
                        );
                    }
                    if let Some(default) = default {
                        check(property, default, &path, 0).unwrap_or_else(|error| {
                            panic!("{tool} {path} has an invalid default: {}", error.message)
                        });
                        let mut omitted = json!({});
                        let mut explicit = json!({field: default});
                        fill(schema, &mut omitted, true);
                        fill(schema, &mut explicit, true);
                        assert_eq!(omitted, explicit, "{tool} {path}");
                    }
                    check_defaults(tool, property, &path);
                }
            }
            if let Some(items) = schema.get("items") {
                check_defaults(tool, items, &format!("{path}[]"));
            }
            for key in ["oneOf", "anyOf", "allOf"] {
                if let Some(variants) = schema[key].as_array() {
                    for (index, variant) in variants.iter().enumerate() {
                        check_defaults(tool, variant, &format!("{path}.{key}[{index}]"));
                    }
                }
            }
        }

        for (name, spec) in tools() {
            check_defaults(name, &spec.parameters_schema, "$");
        }
    }

    #[test]
    fn registered_tool_versions_round_trip_without_changing_business_arguments() {
        let mut affected = Vec::new();
        for (name, spec) in tools() {
            let mut canonical = example(&spec.parameters_schema);
            fill_versions(name, &mut canonical);
            let mut projected = canonical.clone();
            project_protocol_versions(name, &mut projected);
            if projected != canonical {
                affected.push(name.as_str());
            }
            let stable = projected.clone();
            project_protocol_versions(name, &mut projected);
            assert_eq!(projected, stable, "projection must be stable for {name}");
            fill_versions(name, &mut projected);
            assert_eq!(
                projected, canonical,
                "approved values must survive for {name}"
            );
        }
        assert!(affected.contains(&crate::tool_names::COMMAND_RUN));
        assert!(affected.contains(&"draft_prepare_email"));
        eprintln!(
            "Tools with fixed protocol versions: {}",
            affected.join(", ")
        );
    }

    #[test]
    fn arbitrary_business_versions_and_unsupported_protocol_versions_are_preserved() {
        let schema = json!({"properties":{
            "schema_version":{"const":1},
            "payload":{"type":"object","additionalProperties":true},
            "revision":{"type":"integer"}
        }});
        let mut input = json!({"schema_version":1,"payload":{"schema_version":42},"revision":7});
        project_versions(&schema, &mut input);
        assert_eq!(input, json!({"payload":{"schema_version":42},"revision":7}));
        input["schema_version"] = json!(99);
        let original = input.clone();
        project_versions(&schema, &mut input);
        assert_eq!(input, original);
    }
}

#[cfg(test)]
fn example(schema: &Value) -> Value {
    example_for_input(schema, None)
}

fn example_for_input(schema: &Value, input: Option<&Value>) -> Value {
    if let Some(value) = schema["examples"]
        .as_array()
        .and_then(|values| values.first())
    {
        return value.clone();
    }
    if let Some(v) = schema.get("const").or_else(|| schema.get("default")) {
        return v.clone();
    }
    if let Some(v) = schema["enum"].as_array().and_then(|v| v.first()) {
        return v.clone();
    }
    for key in ["oneOf", "anyOf"] {
        if let Some(variants) = schema[key].as_array() {
            let mut indices: Vec<usize> = (0..variants.len()).collect();
            if let Some(obj) = input
                .and_then(Value::as_object)
                .filter(|obj| !obj.is_empty())
            {
                indices.sort_by(|&a, &b| {
                    let score = |i: usize| {
                        let props = variants[i]["properties"].as_object();
                        let const_matches = obj
                            .iter()
                            .filter(|(k, v)| {
                                props.and_then(|p| p.get(*k)).and_then(|s| s.get("const"))
                                    == Some(*v)
                            })
                            .count();
                        let prop_matches = obj
                            .keys()
                            .filter(|k| props.is_some_and(|p| p.contains_key(*k)))
                            .count();
                        (const_matches, prop_matches)
                    };
                    score(b).cmp(&score(a))
                });
            }
            for index in indices {
                let variant = &variants[index];
                let mut merged = schema.clone();
                merged.as_object_mut().unwrap().remove(key);
                merge_schema(&mut merged, variant);
                let sample = example_for_input(&merged, input);
                if check(schema, &sample, "$", 0).is_ok() {
                    return sample;
                }
            }
        }
    }
    match schema["type"].as_str().or_else(|| {
        schema["type"]
            .as_array()
            .and_then(|v| v.first())
            .and_then(Value::as_str)
    }) {
        Some("object") => {
            let mut object = serde_json::Map::new();
            if let Some(required) = schema["required"].as_array() {
                for key in required.iter().filter_map(Value::as_str) {
                    object.insert(
                        key.into(),
                        example_for_input(
                            &schema["properties"][key],
                            input.and_then(|v| v.get(key)),
                        ),
                    );
                }
            }
            Value::Object(object)
        }
        Some("array") => Value::Array(
            (0..schema["minItems"]
                .as_u64()
                .unwrap_or(0)
                .min(schema["maxItems"].as_u64().unwrap_or(20))
                .min(20))
                .map(|_| example_for_input(&schema["items"], None))
                .collect(),
        ),
        Some("integer" | "number") => schema
            .get("minimum")
            .cloned()
            .unwrap_or_else(|| json!(schema["maximum"].as_f64().unwrap_or(1.0).min(1.0) as i64)),
        Some("boolean") => json!(false),
        Some("null") => Value::Null,
        _ => string_example(schema),
    }
}

fn merge_schema(base: &mut Value, extra: &Value) {
    let Some(fields) = extra.as_object() else {
        return;
    };
    for (name, value) in fields {
        if name == "properties" {
            if !base[name].is_object() {
                base[name] = json!({});
            }
            if let Some(properties) = value.as_object() {
                for (key, child) in properties {
                    if base[name].get(key).is_some() {
                        merge_schema(&mut base[name][key], child);
                    } else {
                        base[name][key] = child.clone();
                    }
                }
            }
        } else if name == "required" {
            let mut required = base[name].as_array().cloned().unwrap_or_default();
            for key in value.as_array().into_iter().flatten() {
                if !required.contains(key) {
                    required.push(key.clone());
                }
            }
            base[name] = json!(required);
        } else {
            base[name] = value.clone();
        }
    }
}

fn string_example(schema: &Value) -> Value {
    if schema["format"] == "date-time" {
        return json!("2026-01-01T00:00:00Z");
    }
    let pattern = schema["pattern"].as_str().unwrap_or("");
    let mut value = if pattern.contains("[0-9a-f]{64}") {
        "0".repeat(64)
    } else if let Some(prefix) = pattern
        .strip_prefix('^')
        .and_then(|rest| {
            rest.strip_suffix("[1-9][0-9]{0,13}$")
                .or(rest.strip_suffix("[1-9][0-9]{0,12}$"))
                .or(rest.strip_suffix("[1-9][0-9]*$"))
        })
        .filter(|prefix| prefix.bytes().all(|b| b.is_ascii_lowercase()))
    {
        format!("{prefix}1")
    } else if pattern.starts_with("^https://") || pattern.starts_with("^https?://") {
        "https://example.invalid/".into()
    } else if pattern.starts_with("^Merged!") {
        "Merged!A1".into()
    } else if pattern.starts_with("^[A-Z]{1,3}") {
        "A1".into()
    } else if pattern == "^=" {
        "=SUM(A1:A2)".into()
    } else if pattern.contains("A-Za-z0-9._-") {
        ".txt".into()
    } else if let Some(extension) = [
        "draft.txt",
        "numbers",
        "pages",
        "key",
        "xlsx",
        "docx",
        "pptx",
    ]
    .into_iter()
    .find(|extension| {
        pattern
            .replace('\\', "")
            .contains(&format!(".{extension}$"))
    }) {
        format!("example.{extension}")
    } else {
        "<value>".into()
    };
    if let Some(max) = schema["maxLength"].as_u64() {
        value = value.chars().take(max as usize).collect();
    }
    while value.chars().count() < schema["minLength"].as_u64().unwrap_or(0) as usize {
        value.push('x');
    }
    json!(value)
}

/// Check structural constraints before typed parsing can collapse a useful error.
pub fn validate_format(name: &str, input: &Value) -> Result<(), String> {
    let Some(tool) = tools().get(name) else {
        return Ok(());
    };
    check(&tool.parameters_schema, input, "$", 0).map_err(|reason| {
        let mut tool = tool.clone();
        crate::ui_model_ids::project_tool(&mut tool);
        describe_error_with_schema_for_input(
            name,
            &required_by_input(&tool.parameters_schema, input),
            Some(input),
            &reason.message,
        )
    })
}
pub fn validate_format_with_schema(
    name: &str,
    schema: &Value,
    input: &Value,
) -> Result<(), String> {
    validate_format_reported(name, schema, input).map_err(|reason| reason.message)
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatError {
    pub message: String,
    pub issue: crate::model_observability::InputIssue,
    pub schema_path: Option<String>,
}

impl FormatError {
    fn new(
        issue: crate::model_observability::InputIssue,
        schema_path: &str,
        message: String,
    ) -> Self {
        Self {
            message,
            issue,
            schema_path: (schema_path.len() <= 192).then(|| schema_path.to_string()),
        }
    }
}

pub fn validate_format_reported(
    name: &str,
    schema: &Value,
    input: &Value,
) -> Result<(), FormatError> {
    check(schema, input, "$", 0).map_err(|mut error| {
        error.message = describe_error_with_schema_for_input(
            name,
            &required_by_input(schema, input),
            Some(input),
            &error.message,
        );
        error
    })
}

/// `schema` with the fields that the keys present in `input` make required
/// added to `required`, so feedback names and exemplifies a conditional field.
fn required_by_input(schema: &Value, input: &Value) -> Value {
    let mut schema = schema.clone();
    let (Some(dependencies), Some(object)) =
        (schema["dependentRequired"].as_object(), input.as_object())
    else {
        return schema;
    };
    let required = dependencies
        .iter()
        .filter(|(key, _)| object.contains_key(*key))
        .flat_map(|(key, fields)| {
            std::iter::once(json!(key)).chain(fields.as_array().cloned().unwrap_or_default())
        })
        .collect::<Vec<_>>();
    merge_schema(&mut schema, &json!({ "required": required }));
    schema
}

fn check(schema: &Value, value: &Value, path: &str, depth: usize) -> Result<(), FormatError> {
    check_at(schema, value, path, "$", depth)
}

fn cached_pattern_match(pattern: &str, text: &str) -> Option<bool> {
    const MAX_CACHED_PATTERNS: usize = 256;
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, regex::Regex>>,
    > = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let cached = cache
        .lock()
        .ok()
        .and_then(|guard| guard.get(pattern).cloned());
    if let Some(regex) = cached {
        return Some(regex.is_match(text));
    }
    let regex = regex::Regex::new(pattern).ok()?;
    let matched = regex.is_match(text);
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= MAX_CACHED_PATTERNS && !guard.contains_key(pattern) {
            guard.clear();
        }
        guard.entry(pattern.to_owned()).or_insert(regex);
    }
    Some(matched)
}

fn check_at(
    schema: &Value,
    value: &Value,
    path: &str,
    schema_path: &str,
    depth: usize,
) -> Result<(), FormatError> {
    use crate::model_observability::InputIssue as Issue;
    if schema == &Value::Bool(false) {
        return Err(FormatError::new(
            Issue::Combination,
            schema_path,
            format!("Invalid input at {path}: value is forbidden"),
        ));
    }
    if depth > 32 {
        return Err(FormatError::new(
            Issue::Length,
            schema_path,
            format!("Invalid input at {path}: nesting exceeds 32 levels"),
        ));
    }
    for key in ["oneOf", "anyOf"] {
        if let Some(variants) = schema[key].as_array() {
            let errors: Vec<_> = variants
                .iter()
                .filter_map(|s| check_at(s, value, path, schema_path, depth + 1).err())
                .collect();
            let matches = variants.len() - errors.len();
            let missing = errors
                .iter()
                .map(|error| {
                    error
                        .message
                        .strip_prefix(&format!("Invalid input at {path}."))
                        .and_then(|rest| rest.strip_suffix(": missing required field"))
                })
                .collect::<Option<Vec<_>>>();
            if matches == 0
                && let Some(fields) = missing.filter(|fields| !fields.is_empty())
            {
                let mut unique = Vec::new();
                for field in fields {
                    if !unique.contains(&field) {
                        unique.push(field);
                    }
                }
                if unique.len() == 1 {
                    let field = unique[0];
                    let mut expected = Vec::new();
                    for variant in variants {
                        let prop = &variant["properties"][field];
                        if let Some(value) = prop.get("const") {
                            let rendered = value.to_string();
                            if !expected.contains(&rendered) {
                                expected.push(rendered);
                            }
                        }
                        if let Some(values) = prop["enum"].as_array() {
                            for value in values {
                                let rendered = value.to_string();
                                if !expected.contains(&rendered) {
                                    expected.push(rendered);
                                }
                            }
                        }
                    }
                    let message = if expected.is_empty() {
                        format!("Invalid input at {path}.{field}: missing required field")
                    } else {
                        format!(
                            "Invalid input at {path}.{field}: missing required field (expected one of {})",
                            expected.join(", ")
                        )
                    };
                    return Err(FormatError::new(
                        Issue::Combination,
                        &format!("{schema_path}.{field}"),
                        message,
                    ));
                }
                return Err(FormatError::new(
                    Issue::Combination,
                    schema_path,
                    format!(
                        "Invalid input at {path}: provide at least one of the fields {}",
                        unique.join(", ")
                    ),
                ));
            }
            if matches == 0 || (key == "oneOf" && matches != 1) {
                return Err(FormatError::new(
                    Issue::Combination,
                    schema_path,
                    format!(
                        "Invalid input at {path}: {key} requires {} matching variant(s), observed {matches}: {}",
                        if key == "oneOf" {
                            "exactly one"
                        } else {
                            "at least one"
                        },
                        errors
                            .iter()
                            .map(|error| error.message.as_str())
                            .collect::<Vec<_>>()
                            .join("; ")
                    ),
                ));
            }
        }
    }
    if let Some(variants) = schema["allOf"].as_array() {
        for variant in variants {
            check_at(variant, value, path, schema_path, depth + 1)?;
        }
    }
    if let Some(negated) = schema.get("not")
        && check_at(negated, value, path, schema_path, depth + 1).is_ok()
    {
        return Err(FormatError::new(
            Issue::Combination,
            schema_path,
            format!("Invalid input at {path}: forbidden parameter combination"),
        ));
    }
    if let Some(condition) = schema.get("if") {
        let branch = if check_at(condition, value, path, schema_path, depth + 1).is_ok() {
            "then"
        } else {
            "else"
        };
        if let Some(branch) = schema.get(branch) {
            check_at(branch, value, path, schema_path, depth + 1)?;
        }
    }
    let matches_type = |kind: &str| match kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => true,
    };
    let valid = match &schema["type"] {
        Value::String(kind) => matches_type(kind),
        Value::Array(kinds) => kinds.iter().filter_map(Value::as_str).any(matches_type),
        _ => true,
    };
    if !valid {
        return Err(FormatError::new(
            Issue::Type,
            schema_path,
            format!(
                "Invalid input at {path}: expected type {}{}",
                schema["type"],
                if value.is_null() {
                    "; omit an optional field instead of passing null"
                } else {
                    ""
                }
            ),
        ));
    }
    if let Some(expected) = schema.get("const")
        && expected != value
    {
        return Err(FormatError::new(
            Issue::Enum,
            schema_path,
            format!("Invalid input at {path}: expected {expected}"),
        ));
    }
    if let Some(allowed) = schema["enum"].as_array()
        && !allowed.contains(value)
    {
        return Err(FormatError::new(
            Issue::Enum,
            schema_path,
            format!("Invalid input at {path}: allowed values {}", schema["enum"]),
        ));
    }
    if let Some(object) = value.as_object() {
        if let Some(dependencies) = schema["dependentRequired"].as_object() {
            for (key, required) in dependencies {
                if object.contains_key(key) {
                    for field in required
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                    {
                        if !object.contains_key(field) {
                            return Err(FormatError::new(
                                Issue::MissingField,
                                &format!("{schema_path}.{field}"),
                                format!("Invalid input at {path}.{field}: required with {key}"),
                            ));
                        }
                    }
                }
            }
        }
        if let Some(required) = schema["required"].as_array() {
            for key in required.iter().filter_map(Value::as_str) {
                if !object.contains_key(key) {
                    return Err(FormatError::new(
                        Issue::MissingField,
                        &format!("{schema_path}.{key}"),
                        format!("Invalid input at {path}.{key}: missing required field"),
                    ));
                }
            }
        }
        for (key, value) in object {
            if let Some(child) = schema["properties"].get(key) {
                check_at(
                    child,
                    value,
                    &format!("{path}.{key}"),
                    &format!("{schema_path}.{key}"),
                    depth + 1,
                )?;
            } else if schema["additionalProperties"] == false {
                return Err(FormatError::new(
                    Issue::UnknownField,
                    &format!("{schema_path}.*"),
                    format!(
                        "Invalid input at {path}.{key}: unknown field; remove it (unknown fields are only ignored for read-only tools, never where they could change a target, scope or effect)"
                    ),
                ));
            } else if schema["additionalProperties"].is_object() {
                check_at(
                    &schema["additionalProperties"],
                    value,
                    &format!("{path}.{key}"),
                    &format!("{schema_path}.*"),
                    depth + 1,
                )?;
            }
        }
    }
    if let Some(array) = value.as_array() {
        if schema["uniqueItems"] == true {
            for (i, item) in array.iter().enumerate() {
                if array[..i].contains(item) {
                    return Err(FormatError::new(
                        Issue::Combination,
                        schema_path,
                        format!("Invalid input at {path}[{i}]: duplicate array item"),
                    ));
                }
            }
        }
        for (i, value) in array.iter().enumerate() {
            check_at(
                &schema["items"],
                value,
                &format!("{path}[{i}]"),
                &format!("{schema_path}[]"),
                depth + 1,
            )?;
        }
    }
    if let Some(text) = value.as_str() {
        if schema["x-maxUtf8Bytes"]
            .as_u64()
            .is_some_and(|limit| text.len() as u64 > limit)
        {
            return Err(FormatError::new(
                Issue::Length,
                schema_path,
                format!(
                    "Invalid input at {path}: maximum {} UTF-8 bytes, observed {}",
                    schema["x-maxUtf8Bytes"],
                    text.len()
                ),
            ));
        }
        if let Some(pattern) = schema["pattern"].as_str() {
            let matches = cached_pattern_match(pattern, text).ok_or_else(|| {
                FormatError::new(
                    Issue::SchemaUnavailable,
                    schema_path,
                    format!("Invalid schema pattern at {path}"),
                )
            })?;
            if !matches {
                return Err(FormatError::new(
                    Issue::Pattern,
                    schema_path,
                    format!("Invalid input at {path}: expected pattern {pattern}"),
                ));
            }
        }
        if schema["format"] == "date-time" && desk_utils::datetime::parse_rfc3339(text).is_err() {
            return Err(FormatError::new(
                Issue::Pattern,
                schema_path,
                format!("Invalid input at {path}: expected RFC3339 date-time"),
            ));
        }
    }
    for (min, max, n) in [
        (
            "minLength",
            "maxLength",
            value.as_str().map(|v| v.chars().count() as f64),
        ),
        (
            "minItems",
            "maxItems",
            value.as_array().map(|v| v.len() as f64),
        ),
        ("minimum", "maximum", value.as_f64()),
    ] {
        if let Some(n) = n
            && (schema[min].as_f64().is_some_and(|m| n < m)
                || schema[max].as_f64().is_some_and(|m| n > m))
        {
            return Err(FormatError::new(
                Issue::Length,
                schema_path,
                format!(
                    "Invalid input at {path}: bounds {min}={}, {max}={}; observed {n}",
                    schema[min], schema[max]
                ),
            ));
        }
    }
    Ok(())
}

pub fn describe_error(name: &str, reason: &str) -> String {
    let Some(tool) = tools().get(name) else {
        return format!("tool error: {reason}");
    };
    let mut tool = tool.clone();
    crate::ui_model_ids::project_tool(&mut tool);
    describe_error_with_schema(name, &tool.parameters_schema, reason)
}

/// Freeze the same model-safe error bytes at the provider and history boundary.
pub fn error_output(
    name: &str,
    error: &desk_agent_protocol::AgentError,
) -> crate::seam::ToolRunOutput {
    crate::seam::ToolRunOutput {
        ui_retirements: vec![],
        directory_registration: false,
        authorization: None,
        format: crate::seam::ToolOutputFormat::Text,
        content: if error.safe_for_model {
            describe_error(name, &error.message)
        } else {
            "tool error: the tool could not complete".into()
        },
        image_data_url: None,
        document_preview: None,
    }
}

/// Ends every schema-described input error, so describing it again is a no-op.
const CORRECTION_ADVICE: &str =
    "Correct the arguments rather than repeating them or asking the user to supply the format.";

pub fn describe_error_with_schema(name: &str, schema: &Value, reason: &str) -> String {
    describe_error_with_schema_for_input(name, schema, None, reason)
}

fn describe_error_with_schema_for_input(
    name: &str,
    schema: &Value,
    input: Option<&Value>,
    reason: &str,
) -> String {
    if reason.contains(CORRECTION_ADVICE) {
        return reason.into();
    }
    let lower = reason.to_ascii_lowercase();
    if ![
        "invalid",
        "missing",
        "expected",
        "required",
        "unknown field",
        "parse",
        "format",
    ]
    .iter()
    .any(|word| lower.contains(word))
    {
        return format!("tool error: {reason}");
    }

    let mut schema = schema.clone();
    hide_versions(&mut schema);
    let mut text = format!("tool error: {reason}. Tool: {name}.");
    if let Some(required) = schema["required"]
        .as_array()
        .filter(|required| !required.is_empty())
    {
        text.push_str(&format!(
            " Required fields: {}.",
            Value::from(required.clone())
        ));
    }
    if name == crate::tool_names::COMMAND_RUN {
        text.push_str(
            " Foreground requires timeout_ms. Omit timeout_ms for run_in_background=true.",
        );
    } else if name == crate::tool_names::DESKTOP_INSPECT_UI {
        text.push_str(" Use root_id with a query for sessions and applications. For a window or control overview use root_id alone. Do not use wait to discover controls.");
    }
    let mut sample = example_for_input(&schema, input);
    if name == crate::tool_names::COMMAND_RUN && sample.get("timeout_ms").is_some() {
        // Illustrate a usable foreground timeout without changing the proposal.
        let limit = schema["properties"]["timeout_ms"]["maximum"]
            .as_u64()
            .unwrap_or(10_000);
        sample["timeout_ms"] = json!(limit.min(10_000));
    }
    if sample.as_object().is_none_or(|fields| !fields.is_empty()) {
        text.push_str(&format!(
            " Structural example (replace placeholders with observed IDs and intended values): {sample}."
        ));
    }
    if !is_built_in_tool(name) {
        text.push_str(" Load missing Provider field constraints via the indexed discovery entry if offered before requesting permission.");
    }
    text.push(' ');
    text.push_str(CORRECTION_ADVICE);
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feedback_names_alternative_fields_and_null_optional_values() {
        let schema = json!({
            "type":"object",
            "properties":{"queries":{"type":"array"},"allow_unfiltered":{"const":true},"io_mode":{"type":"string"}},
            "anyOf":[{"required":["queries"]},{"required":["allow_unfiltered"]}]
        });
        let error = validate_format_reported("app_list", &schema, &json!({})).unwrap_err();
        assert!(
            error
                .message
                .contains("provide at least one of the fields queries, allow_unfiltered"),
            "{}",
            error.message
        );
        // Alternatives are not required fields; the example picks one.
        assert!(
            !error.message.contains("Required fields"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains(r#"Structural example (replace placeholders with observed IDs and intended values): {"queries":[]}"#)
                || error.message.contains(r#"{"allow_unfiltered":true}"#),
            "{}",
            error.message
        );
        let error =
            validate_format_reported("app_list", &schema, &json!({"queries":[],"io_mode":null}))
                .unwrap_err();
        assert!(
            error
                .message
                .contains("omit an optional field instead of passing null"),
            "{}",
            error.message
        );
    }

    #[test]
    fn file_handle_feedback_names_the_required_field_and_shows_a_valid_example() {
        let schema = model_schema("file_delete_text");
        let error =
            validate_format_reported("file_delete_text", &schema, &json!({"entry_name":"app.js"}))
                .unwrap_err();
        let message = error.message;
        assert!(
            message.contains("$.file: missing required field"),
            "{message}"
        );
        assert!(
            message.contains(r#"Required fields: ["file"]."#),
            "{message}"
        );
        let example: Value = serde_json::from_str(
            message
                .split("intended values): ")
                .nth(1)
                .and_then(|rest| rest.split(". Load").next())
                .unwrap(),
        )
        .unwrap();
        let fields = example.as_object().unwrap();
        assert_eq!(fields["file"], "f1");
        assert!(!message.contains("Required fields: none"));
        assert!(!message.contains(": {}."));
        // delete_text_file is a Provider tool, so loading its details applies.
        assert!(message.contains("indexed discovery entry"));
        // Described feedback is not described twice.
        assert_eq!(describe_error("file_read_text", &message), message);
    }

    #[test]
    fn built_in_tool_feedback_does_not_suggest_loading_it() {
        let schema = model_schema(crate::tool_names::CONVERSATION_READ_ATTACHMENT);
        let error = validate_format_reported(
            crate::tool_names::CONVERSATION_READ_ATTACHMENT,
            &schema,
            &json!({}),
        )
        .unwrap_err();
        assert!(
            error
                .message
                .contains(r#"Required fields: ["attachment_id"]."#)
        );
        assert!(
            error.message.contains(r#"{"attachment_id":"#),
            "{}",
            error.message
        );
        assert!(
            !error.message.contains("indexed discovery entry"),
            "{}",
            error.message
        );
    }

    #[test]
    fn launch_feedback_points_to_the_listed_target_instead_of_a_fixed_kind() {
        let registry = crate::ai_agent::ai_agent_provider_registry();
        let schema = registry
            .capability_for_tool("app_launch")
            .unwrap()
            .tool_spec
            .parameters_schema
            .clone();
        let error =
            validate_format_with_schema("app_launch", &schema, &json!({"queries":["Calculator"]}))
                .unwrap_err();
        assert!(error.contains("copied from app_list"), "{error}");
        assert!(!error.contains(r#""kind":"executable""#), "{error}");
    }

    #[test]
    fn bounds_feedback_reports_observed_size_instead_of_input_contents() {
        let schema = json!({"type":"object","properties":{"queries":{"type":"array","minItems":1,"maxItems":2},"text":{"type":"string","maxLength":3},"limit":{"type":"integer","maximum":5}}});
        for (input, path, bound, observed) in [
            (
                json!({"queries":["PRIVATE_VALUE","b","c"]}),
                "$.queries",
                "maxItems=2",
                "observed 3",
            ),
            (
                json!({"text":"中文🙂a"}),
                "$.text",
                "maxLength=3",
                "observed 4",
            ),
            (json!({"limit":6}), "$.limit", "maximum=5", "observed 6"),
        ] {
            let error = validate_format_reported("sample", &schema, &input).unwrap_err();
            for expected in [path, bound, observed] {
                assert!(error.message.contains(expected), "{}", error.message);
            }
            assert!(!error.message.contains("PRIVATE_VALUE"));
            assert!(!error.message.contains("中文🙂a"));
        }
    }

    #[test]
    fn final_schemas_hide_derived_fields_and_keep_business_identifiers() {
        for name in ["schedule_cancel", "desktop_preview_action"] {
            let mut tool = tools()[name].clone();
            crate::ui_model_ids::project_tool(&mut tool);
            let schema = tool.parameters_schema;
            for pointer in [
                "/properties/expected_input_revision",
                "/properties/expected_control_revision",
                "/properties/expected_revision",
                "/properties/adapter",
            ] {
                assert!(schema.pointer(pointer).is_none(), "{name}: {pointer}");
            }
        }
        // A subagent task control compares the revision the model read.
        let mut cancel = tools()["subagent_manage_task"].clone();
        crate::ui_model_ids::project_tool(&mut cancel);
        assert!(
            cancel
                .parameters_schema
                .pointer("/properties/expected_revision")
                .is_some()
        );
        let mut task = tools()["plan_update"].clone();
        crate::ui_model_ids::project_tool(&mut task);
        assert!(
            task.parameters_schema
                .pointer("/properties/items/items/properties/item_id")
                .is_some()
        );
    }
    #[test]
    fn reported_errors_expose_schema_paths_without_dynamic_property_values() {
        use crate::model_observability::InputIssue;
        let schema = json!({"type":"object", "properties":{"items":{"type":"array", "items":{"type":"object", "properties":{"count":{"type":"integer"}}, "additionalProperties":false}}}});
        let error = validate_format_reported(
            "test",
            &schema,
            &json!({"items":[{"secret-user-key":"secret-value"}]}),
        )
        .unwrap_err();
        assert_eq!(error.issue, InputIssue::UnknownField);
        assert_eq!(error.schema_path.as_deref(), Some("$.items[].*"));
        let error = validate_format_reported(
            "test",
            &schema,
            &json!({"items":[{"count":"secret-value"}]}),
        )
        .unwrap_err();
        assert_eq!(error.issue, InputIssue::Type);
        assert_eq!(error.schema_path.as_deref(), Some("$.items[].count"));
        assert!(!error.schema_path.unwrap().contains("secret"));
    }

    #[test]
    fn unavailable_server_pattern_is_not_a_model_input_error() {
        let error = validate_format_reported(
            "test",
            &json!({"type":"string", "pattern":"["}),
            &json!("value"),
        )
        .unwrap_err();
        assert_eq!(
            error.issue,
            crate::model_observability::InputIssue::SchemaUnavailable
        );
    }
    #[test]
    fn every_model_schema_has_a_valid_structural_example_and_projection_is_stable() {
        let mut failures = Vec::new();
        for original in tools().values() {
            let mut tool = original.clone();
            crate::ui_model_ids::project_tool(&mut tool);
            let sample = example(&tool.parameters_schema);
            if let Err(error) = check(&tool.parameters_schema, &sample, "$", 0) {
                failures.push(format!("{}: {error:?}: {sample}", tool.name));
            }
            let mut again = tool.clone();
            crate::ui_model_ids::project_tool(&mut again);
            assert_eq!(
                again.parameters_schema, tool.parameters_schema,
                "{} schema projection changed twice",
                tool.name
            );
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn constraints_enforce_patterns_dates_unique_arrays_and_exclusive_combinations() {
        for (schema, good, bad) in [
            (
                json!({"type":"string","pattern":"^[0-9a-f]{64}$"}),
                json!("a".repeat(64)),
                json!("not-a-hash"),
            ),
            (
                json!({"type":"string","format":"date-time"}),
                json!("2026-10-07T01:02:03-07:00"),
                json!("tomorrow"),
            ),
            (
                json!({"type":"array","uniqueItems":true,"items":{"type":"string"}}),
                json!(["a", "b"]),
                json!(["a", "a"]),
            ),
            (
                json!({"oneOf":[{"type":"integer"},{"minimum":1}]}),
                json!(0),
                json!(1),
            ),
            (
                json!({"type":"object","dependentRequired":{"a":["b"]}}),
                json!({"a":1,"b":2}),
                json!({"a":1}),
            ),
            (
                json!({"not":{"required":["a","b"]}}),
                json!({"a":1}),
                json!({"a":1,"b":2}),
            ),
            (
                json!({"allOf":[{"minimum":1},{"maximum":2}]}),
                json!(1),
                json!(3),
            ),
            (
                json!({"if":{"required":["a"]},"then":{"required":["b"]},"else":{"required":["c"]}}),
                json!({"a":1,"b":2}),
                json!({"a":1}),
            ),
            (
                json!({"type":"object","additionalProperties":{"type":"integer"}}),
                json!({"a":1}),
                json!({"a":"bad"}),
            ),
        ] {
            assert!(check(&schema, &good, "$", 0).is_ok());
            assert!(check(&schema, &bad, "$", 0).is_err());
        }
    }

    fn model_schema(name: &str) -> Value {
        let mut spec = tools().get(name).unwrap().clone();
        crate::ui_model_ids::project_tool(&mut spec);
        spec.parameters_schema
    }

    #[test]
    fn audited_input_defects_and_parameter_combinations_are_rejected_early() {
        let cases = [
            (
                "desktop_capture_screen",
                json!({"display":"one","window_id":"window"}),
            ),
            (
                "desktop_inspect_ui",
                json!({"element_id":"control","element_only":true,"query":"wrong"}),
            ),
            ("file_list", json!({"cursor":"cursor","paginate":false})),
            ("file_read_text", json!({"entry_name":"notes.txt"})),
            (
                "schedule_request",
                json!({"kind":"fresh_task","title":"test","prompt":"test","rule":{"kind":"after_confirmation","delay_seconds":10},"time_input":{"timezone":"UTC","reference_date":"2026-10-07","local_time":"08:00:00","rule":{"kind":"once"}}}),
            ),
            ("subagent_wait", json!({"task_ids":["same","same"]})),
            (
                "document_create_report",
                json!({"preview_id":"p","file_name":"report.docx","title":"Report","web_source_ids":["source_id"]}),
            ),
            (
                "document_convert",
                json!({"source":{"kind":"artifact_result","file_result_call_id":"result"},"output_name":"report.pdf","conversion":{"kind":"text_to_pdf","pages":[{"start":1,"end":2}]}}),
            ),
            (
                "app_launch",
                json!({"target":{"kind":"macos_bundle","value":"/Applications/Test.app"},"cwd":"/tmp","run_as_admin":true}),
            ),
            (
                "conversation_read_attachment",
                json!({"attachment_id":"part","query":"test","start_line":1}),
            ),
        ];
        for (name, input) in cases {
            assert!(
                check(&model_schema(name), &input, "$", 0).is_err(),
                "{name}: {input}"
            );
        }
        assert!(check(&model_schema("file_delete_text"), &json!({}), "$", 0).is_err());
        assert!(
            check(
                &model_schema("file_read_text"),
                &json!({"file":"f1"}),
                "$",
                0
            )
            .is_ok()
        );
        assert!(
            check(
                &model_schema("file_read_text"),
                &json!({"directory":"d1","relative_path":"src/lib.rs"}),
                "$",
                0
            )
            .is_ok()
        );
        assert!(check(&model_schema("document_inspect_live"), &json!({}), "$", 0).is_ok());
        assert_eq!(
            model_schema("document_inspect_live")["properties"]["max_bytes"]["default"],
            32768
        );
        assert!(
            check(
                &model_schema("document_create_report"),
                &json!({"preview_id":"p","file_name":"报告.docx","title":"报告"}),
                "$",
                0
            )
            .is_ok()
        );
    }

    #[test]
    fn natural_language_limits_count_unicode_and_native_content_keeps_a_byte_limit() {
        let call = crate::chat::ToolCall {
            id: "goal".into(),
            name: crate::tool_names::GOAL_REQUEST.into(),
            arguments_json: json!({"goal_text":"目标😀".repeat(3000)}).to_string(),
        };
        validate_format_with_schema(
            &call.name,
            &model_schema(&call.name),
            &serde_json::from_str(&call.arguments_json).unwrap(),
        )
        .unwrap();
        crate::goal_tools::parse_open(&call).unwrap();
        crate::subagent::role::validate_task(
            "任务😀",
            &"任务😀".repeat(2000),
            &["验收😀".repeat(300)],
        )
        .unwrap();
        let schema = json!({"type":"string","maxLength":4,"x-maxUtf8Bytes":8});
        assert!(check(&schema, &json!("中文"), "$", 0).is_ok());
        assert!(check(&schema, &json!("中文😀"), "$", 0).is_err());
    }

    #[test]
    fn error_examples_use_current_shell_and_maximum_runtime() {
        let mut tool = tools()["command_run"].clone();
        crate::ui_model_ids::project_tool(&mut tool);
        tool.parameters_schema["properties"]["shell"]["enum"] = json!(["zsh"]);
        tool.parameters_schema["properties"]["timeout_ms"]["maximum"] = json!(50);
        tool.parameters_schema["properties"]["timeout_ms"]
            .as_object_mut()
            .unwrap()
            .remove("default");
        let text = describe_error_with_schema(
            &tool.name,
            &tool.parameters_schema,
            "missing required shell",
        );
        assert!(text.contains("\"shell\":\"zsh\""));
        assert!(text.contains("\"timeout_ms\":50"));
        assert!(!text.contains("\"shell\":\"bash\""));
        assert!(
            check(
                &tool.parameters_schema,
                &example(&tool.parameters_schema),
                "$",
                0
            )
            .is_ok()
        );
        let outlook = model_schema("draft_prepare_email");
        assert!(
            outlook
                .pointer("/properties/draft/properties/attachment_labels")
                .is_none()
        );
        let input = example(&outlook);
        assert!(check(&outlook, &input, "$", 0).is_ok());
    }
    #[test]
    fn all_fixed_versions_are_hidden_and_nested_versions_are_restored() {
        for tool in tools().values() {
            let mut schema = tool.parameters_schema.clone();
            hide_versions(&mut schema);
            fn check(v: &Value) {
                if let Some(p) = v.get("properties") {
                    assert!(p.get("schema_version").is_none());
                }
                if let Some(o) = v.as_object() {
                    for v in o.values() {
                        check(v);
                    }
                }
                if let Some(a) = v.as_array() {
                    for v in a {
                        check(v);
                    }
                }
            }
            check(&schema);
        }
        let mut input = json!({"draft":{"recipients":[],"subject":"test","body_plain_text":"test","attachment_labels":[]}});
        fill_versions("draft_prepare_email", &mut input);
        assert_eq!(
            input["draft"]["schema_version"],
            desk_agent_protocol::communication::COMMUNICATION_SCHEMA_VERSION
        );
        let mut command = json!({"shell":"bash","command":"pwd","timeout_ms":10000});
        fill_versions("command_run", &mut command);
        assert_eq!(
            command["schema_version"],
            desk_agent_protocol::exec::COMMAND_DRAFT_SCHEMA_VERSION
        );
    }
    #[test]
    fn command_without_version_preserves_exact_approval_identity() {
        let input = json!({"shell":"bash","command":"pwd","timeout_ms":10000});
        let original = input.to_string();
        let canonical =
            crate::permission_tools::canonical_tool_permission_input_json("command_run", input)
                .unwrap();
        let policy = crate::command_confirmation::test_policy();
        let confirmation = policy.prepare(&canonical, 1).unwrap();
        policy.revalidate(&confirmation, &canonical, 1).unwrap();
        assert!(crate::ui_model_ids::matches_display(
            "command_run",
            &original,
            &canonical
        ));
        assert!(!crate::ui_model_ids::matches_display(
            "command_run",
            &original,
            &canonical.replace("pwd", "date")
        ));
        let error = validate_format("command_run", &json!({"schema_version":2,"command":"pwd"}))
            .unwrap_err();
        assert!(error.contains("$.shell"));
        assert!(error.contains("Structural example"));
    }
    #[test]
    fn desktop_selection_and_command_modes_reject_incomplete_calls() {
        let inspect = "desktop_inspect_ui";
        let command = "command_run";
        let validate = |name: &str, value: Value| {
            validate_format_with_schema(name, &model_schema(name), &value)
        };
        assert!(validate(inspect, json!({"root_id":"w2"})).is_ok());
        assert!(validate(inspect, json!({"root_id":"a1","query":"window","wait":{"condition":"appeared","timeout_ms":1000}})).is_ok());
        assert!(
            validate(
                inspect,
                json!({"root_id":"a1","wait":{"condition":"appeared","timeout_ms":1000}})
            )
            .is_err()
        );
        assert!(
            validate(inspect, json!({"max_nodes":60}))
                .unwrap_err()
                .contains("root_id with a query")
        );
        let shell = model_schema(command)["properties"]["shell"]["enum"][0]
            .as_str()
            .unwrap_or("bash")
            .to_owned();
        let mut cmd = json!({"command":"pwd","shell":shell});
        assert!(
            validate(command, cmd.clone())
                .unwrap_err()
                .contains("Foreground requires timeout_ms")
        );
        cmd["timeout_ms"] = json!(1000);
        assert!(validate(command, cmd.clone()).is_ok());
        cmd["run_in_background"] = json!(true);
        let background = validate(command, cmd.clone()).unwrap_err();
        assert!(
            background.contains("\"run_in_background\":true"),
            "{background}"
        );
        assert!(!background.contains("\"timeout_ms\":"), "{background}");
        cmd.as_object_mut().unwrap().remove("timeout_ms");
        assert!(validate(command, cmd).is_ok());
    }

    #[test]
    fn input_error_explains_required_fields_and_example_without_versions() {
        let text = describe_error("command_run", "missing field `shell`");
        assert!(text.contains("missing field `shell`"));
        assert!(text.contains("Foreground requires timeout_ms"));
        assert!(text.contains("\"timeout_ms\":10000"));
        // timeout_ms depends on the run mode, so it is not a required field;
        // a foreground draft without it is refused with its own reason.
        assert!(
            text.contains(r#"Required fields: ["shell","command"]"#),
            "{text}"
        );
        let missing = desk_agent_protocol::exec::CommandContractError::MissingTimeout.to_string();
        let text = describe_error(
            "command_run",
            &format!("Invalid exact command input: {missing}"),
        );
        assert!(text.contains("timeout_ms is required for a foreground command"));
        assert!(text.contains("\"command\":\"pwd\""));
        assert!(!text.contains("schema_version"));
    }

    #[test]
    fn one_of_missing_discriminator_deduplicates_lists_consts_and_matches_input_variant() {
        let schema = model_schema("file_update_text");
        let with_edits = json!({
            "file": "f1",
            "change": {
                "edits": [{"old_text": "a", "new_text": "b"}]
            }
        });
        let error = validate_format_reported("file_update_text", &schema, &with_edits).unwrap_err();
        assert!(
            error.message.contains(
                r#"$.change.kind: missing required field (expected one of "write", "edit")"#
            ),
            "{}",
            error.message
        );
        assert!(!error.message.contains("kind, kind"), "{}", error.message);
        assert!(
            !error.message.contains("provide at least one of the fields"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains(r#""kind":"edit""#)
                && error.message.contains(r#""edits":["#)
                && !error.message.contains(r#""kind":"write""#),
            "{}",
            error.message
        );

        let empty_change = json!({
            "file": "f1",
            "change": {}
        });
        let error =
            validate_format_reported("file_update_text", &schema, &empty_change).unwrap_err();
        assert!(
            error.message.contains(
                r#"$.change.kind: missing required field (expected one of "write", "edit")"#
            ),
            "{}",
            error.message
        );

        let mixed_schema = json!({
            "type": "object",
            "oneOf": [
                {"required": ["kind"], "properties": {"kind": {"const": "a"}}},
                {"required": ["kind"], "properties": {"kind": {"const": "b"}}},
                {"required": ["other"], "properties": {"other": {"type": "string"}}}
            ]
        });
        let error = validate_format_reported("sample", &mixed_schema, &json!({})).unwrap_err();
        assert!(
            error
                .message
                .contains("provide at least one of the fields kind, other"),
            "{}",
            error.message
        );
        assert!(!error.message.contains("kind, kind"), "{}", error.message);
    }

    #[test]
    fn data_tools_are_built_in_and_flattened_manage_memories_schema_validates_by_operation() {
        let tools = crate::ai_agent::data_tools::memory_registry(&Default::default());
        let schema = &tools
            .iter()
            .find(|tool| tool.name() == crate::tool_names::MEMORY_MANAGE)
            .unwrap()
            .spec
            .parameters_schema;

        assert!(is_built_in_tool(crate::tool_names::MEMORY_MANAGE));
        assert!(is_built_in_tool(crate::tool_names::CONVERSATION_SEARCH));

        let empty_err =
            validate_format_reported(crate::tool_names::MEMORY_MANAGE, schema, &json!({}))
                .unwrap_err();
        assert!(
            empty_err.message.contains("$.operation"),
            "{}",
            empty_err.message
        );
        assert!(
            !empty_err.message.contains("$.content"),
            "{}",
            empty_err.message
        );
        assert!(
            !empty_err.message.contains("before requesting permission"),
            "{}",
            empty_err.message
        );

        let remember_err = validate_format_reported(
            crate::tool_names::MEMORY_MANAGE,
            schema,
            &json!({"operation": "remember"}),
        )
        .unwrap_err();
        assert!(
            remember_err.message.contains("$.summary"),
            "{}",
            remember_err.message
        );
        let remember_content_err = validate_format_reported(
            crate::tool_names::MEMORY_MANAGE,
            schema,
            &json!({"operation": "remember", "summary": "User preference"}),
        )
        .unwrap_err();
        assert!(
            remember_content_err.message.contains("$.content"),
            "{}",
            remember_content_err.message
        );

        let update_err = validate_format_reported(
            crate::tool_names::MEMORY_MANAGE,
            schema,
            &json!({"operation": "update"}),
        )
        .unwrap_err();
        assert!(
            update_err.message.contains("$.memory_id"),
            "{}",
            update_err.message
        );

        let forget_err = validate_format_reported(
            crate::tool_names::MEMORY_MANAGE,
            schema,
            &json!({"operation": "forget"}),
        )
        .unwrap_err();
        assert!(
            forget_err.message.contains("$.memory_id"),
            "{}",
            forget_err.message
        );

        validate_format_reported(
            crate::tool_names::MEMORY_MANAGE,
            schema,
            &json!({"operation": "forget", "memory_id": "mem1", "expected_revision": 1, "content": "extra"}),
        )
        .unwrap_err();

        validate_format_reported(
            crate::tool_names::MEMORY_MANAGE,
            schema,
            &json!({"operation": "remember", "summary": "User prefers Rust", "content": "User prefers Rust"}),
        )
        .unwrap();
        validate_format_reported(
            crate::tool_names::MEMORY_MANAGE,
            schema,
            &json!({"operation": "update", "memory_id": "mem1", "expected_revision": 2, "summary": "User prefers Rust 2024", "content": "User prefers Rust 2024"}),
        )
        .unwrap();
        validate_format_reported(
            crate::tool_names::MEMORY_MANAGE,
            schema,
            &json!({"operation": "forget", "memory_id": "mem1", "expected_revision": 2}),
        )
        .unwrap();
        assert_eq!(
            example_for_input(schema, None),
            json!({"operation": "remember", "summary": "<short unique line>", "content": "<value>"})
        );
    }

    #[test]
    fn browser_fill_form_commit_enter_false_canonicalizes_identically_to_omitted() {
        let omitted = json!({
            "page": {"page_id": "p1"},
            "fields": [{"element": {"element_id": "e1"}, "value": "alice@example.com"}]
        });
        let explicit_false = json!({
            "page": {"page_id": "p1"},
            "fields": [{"element": {"element_id": "e1"}, "value": "alice@example.com", "commit_enter": false}]
        });
        let explicit_true = json!({
            "page": {"page_id": "p1"},
            "fields": [{"element": {"element_id": "e1"}, "value": "alice@example.com", "commit_enter": true}]
        });
        let canon_omitted = crate::permission_tools::canonical_tool_permission_input_json(
            "browser_fill_form",
            omitted.clone(),
        )
        .unwrap();
        let canon_false = crate::permission_tools::canonical_tool_permission_input_json(
            "browser_fill_form",
            explicit_false,
        )
        .unwrap();
        let canon_true = crate::permission_tools::canonical_tool_permission_input_json(
            "browser_fill_form",
            explicit_true,
        )
        .unwrap();
        assert_eq!(canon_omitted, canon_false);
        assert_ne!(canon_omitted, canon_true);
        assert!(crate::ui_model_ids::matches_display(
            "browser_fill_form",
            &omitted.to_string(),
            &canon_false
        ));
    }
}
