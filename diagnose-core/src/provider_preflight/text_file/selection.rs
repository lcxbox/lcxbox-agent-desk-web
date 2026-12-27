//! File selection by recorded results, shared by document and spreadsheet reads.
use super::*;

pub fn supports(name: &str) -> bool {
    crate::input_read_context::object_read::is_batch_document_read(name)
        || matches!(
            name,
            crate::tool_names::SPREADSHEET_INSPECT_FILES
                | crate::tool_names::SPREADSHEET_PREVIEW_MERGE
                | crate::tool_names::DOCUMENT_PREVIEW
                | crate::tool_names::DOCUMENT_CONVERT
        )
}

pub fn multiple(name: &str) -> bool {
    matches!(
        name,
        crate::tool_names::SPREADSHEET_INSPECT_FILES | crate::tool_names::SPREADSHEET_PREVIEW_MERGE
    )
}

pub fn has_source(call: &ToolCall) -> Result<bool, AgentError> {
    let value: serde_json::Value =
        serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?;
    let fields = value.as_object().ok_or_else(unavailable)?;
    Ok([
        "source",
        "sources",
        "file_sources",
        "file_result_call_id",
        "entry_name",
    ]
    .iter()
    .any(|field| fields.contains_key(*field)))
}

pub fn selectors(call: &ToolCall) -> Result<Vec<ToolCall>, AgentError> {
    let value: serde_json::Value =
        serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?;
    let fields = value.as_object().ok_or_else(unavailable)?;
    if ["file_result_call_id", "entry_name", "file_sources"]
        .iter()
        .any(|field| fields.contains_key(*field))
    {
        return Err(unavailable());
    }
    let items = if multiple(&call.name) {
        if fields.contains_key("source") {
            return Err(unavailable());
        }
        fields
            .get("sources")
            .and_then(serde_json::Value::as_array)
            .map(Vec::as_slice)
            .ok_or_else(unavailable)?
    } else {
        if fields.contains_key("sources") {
            return Err(unavailable());
        }
        std::slice::from_ref(fields.get("source").ok_or_else(unavailable)?)
    };
    if items.is_empty() || items.len() > 8 {
        return Err(unavailable());
    }
    items
        .iter()
        .map(|value| {
            let fields = value.as_object().ok_or_else(unavailable)?;
            let id = fields
                .get("file_result_call_id")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(unavailable)?;
            let selector = match fields.get("kind").and_then(serde_json::Value::as_str) {
                Some("directory_entry") if fields.len() == 3 => {
                    let name = fields
                        .get("entry_name")
                        .and_then(serde_json::Value::as_str)
                        .ok_or_else(unavailable)?;
                    serde_json::json!({"file_result_call_id":id,"entry_name":name})
                }
                Some("artifact_result") if fields.len() == 2 => {
                    serde_json::json!({"file_result_call_id":id})
                }
                _ => return Err(unavailable()),
            };
            let selector = ToolCall {
                id: call.id.clone(),
                name: crate::tool_names::FILE_READ_TEXT.into(),
                arguments_json: selector.to_string(),
            };
            if read_result_id(&selector)?.is_none() {
                return Err(unavailable());
            }
            Ok(selector)
        })
        .collect()
}

pub fn without_selectors(call: &ToolCall) -> Result<ToolCall, AgentError> {
    let mut value: serde_json::Value =
        serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())?;
    let map = value.as_object_mut().ok_or_else(unavailable)?;
    map.remove("source");
    map.remove("sources");
    Ok(ToolCall {
        id: call.id.clone(),
        name: call.name.clone(),
        arguments_json: value.to_string(),
    })
}

pub fn add_schema(tool: &mut crate::registry::RegisteredTool) {
    if !supports(&tool.spec.name) {
        return;
    }
    let selector = serde_json::json!({"oneOf":[
        {"type":"object","additionalProperties":false,
            "properties":{"kind":{"const":"directory_entry"},
                "file_result_call_id":{"type":"string","minLength":1,"maxLength":256},
                "entry_name":{"type":"string","minLength":1,"maxLength":512}},
            "required":["kind","file_result_call_id","entry_name"]},
        {"type":"object","additionalProperties":false,
            "properties":{"kind":{"const":"artifact_result"},
                "file_result_call_id":{"type":"string","minLength":1,"maxLength":256}},
            "required":["kind","file_result_call_id"]}
    ]});
    let schema = &mut tool.spec.parameters_schema;
    let mut required = schema["required"].as_array().cloned().unwrap_or_default();
    if multiple(&tool.spec.name) {
        schema["properties"]["sources"] =
            serde_json::json!({"type":"array","minItems":1,"maxItems":8,"items":selector});
    } else {
        schema["properties"]["source"] = selector;
        if tool.spec.name == crate::tool_names::DOCUMENT_CONVERT {
            required.push("source".into());
        }
    }
    schema["required"] = required.into();
    tool.spec.description.push_str(" Select each file with its observed file handle. Use source for one file and sources for multiple files.");
}
