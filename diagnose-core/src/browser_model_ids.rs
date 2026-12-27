//! Model-facing browser IDs and derived fixed inputs. Durable results retain the
//! complete edge-issued references used for authorization and execution.

use crate::chat::{ChatMessage, ChatRole, ToolCall, ToolSpec};
use desk_agent_protocol::browser_control::{
    BrowserActionResult, BrowserElementRef, BrowserOrigin, BrowserOriginKind, BrowserPageRef,
};
use desk_agent_protocol::{AgentError, AgentErrorKind};
use serde_json::{Value, json};

fn invalid(message: impl Into<String>) -> AgentError {
    AgentError {
        kind: AgentErrorKind::InvalidInput,
        message: message.into(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

pub(crate) fn is_browser_tool(tool: &str) -> bool {
    matches!(
        tool,
        crate::tool_names::BROWSER_NAVIGATE
            | crate::tool_names::BROWSER_SNAPSHOT_PAGE
            | crate::tool_names::BROWSER_WAIT
            | crate::tool_names::BROWSER_FILL_FORM
            | crate::tool_names::BROWSER_UPLOAD_FILE
            | crate::tool_names::BROWSER_ACTIVATE_ELEMENT
    )
}

pub(crate) fn supports(tool: &str) -> bool {
    is_browser_tool(tool) || tool == crate::tool_names::SPREADSHEET_CREATE_FILE
}

/// Returns true for browser tools that always require an observed page reference.
pub(crate) fn browser_tool(tool: &str) -> bool {
    is_browser_tool(tool) && tool != crate::tool_names::BROWSER_NAVIGATE
}

/// Returns true if the call arguments explicitly supply either `page_id` or
/// `page` (including `null` or empty values, so callers never fall back to
/// opening a new page when a page reference was intended).
pub(crate) fn has_page_key(object: &serde_json::Map<String, Value>) -> bool {
    object.contains_key("page_id") || object.contains_key("page")
}

fn element_fields(tool: &str) -> &'static [&'static str] {
    match tool {
        crate::tool_names::BROWSER_WAIT
        | crate::tool_names::BROWSER_UPLOAD_FILE
        | crate::tool_names::BROWSER_ACTIVATE_ELEMENT => &["element"],
        _ => &[],
    }
}

fn observed_id(value: &Value, field: &str) -> Result<String, AgentError> {
    let id = value
        .as_str()
        .ok_or_else(|| invalid(format!("{field} must be an observed ID string")))?;
    if id.is_empty() || id.len() > 256 {
        return Err(invalid(format!(
            "{field} must be an observed ID of at most 256 bytes"
        )));
    }
    Ok(id.to_owned())
}

fn origin_for_url(url: &str) -> Result<BrowserOrigin, AgentError> {
    let parsed = url::Url::parse(url).map_err(|_| invalid("invalid browser navigation URL"))?;
    let kind = match parsed.scheme() {
        "https" => BrowserOriginKind::Https,
        "http" if matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")) => {
            BrowserOriginKind::HttpLoopback
        }
        "http" => BrowserOriginKind::Http,
        _ => return Err(invalid("invalid browser navigation URL scheme")),
    };
    let origin = BrowserOrigin {
        kind,
        host_ascii: parsed
            .host_str()
            .ok_or_else(|| invalid("browser navigation URL must have a host"))?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_ascii_lowercase(),
        port: parsed
            .port_or_known_default()
            .ok_or_else(|| invalid("browser navigation URL must have a port"))?,
    };
    origin
        .validate()
        .map_err(|error| invalid(error.to_string()))?;
    // Keep the protocol's complete URL and origin validation authoritative.
    desk_agent_protocol::browser_control::BrowserNavigationTarget {
        url: url.to_owned(),
        origin: origin.clone(),
    }
    .validate()
    .map_err(|error| invalid(error.to_string()))?;
    Ok(origin)
}

fn remove_element_id(
    object: &mut serde_json::Map<String, Value>,
    field: &str,
) -> Result<Option<String>, AgentError> {
    let model = format!("{field}_id");
    if object.contains_key(field) && object.contains_key(&model) {
        return Err(invalid(format!("use either {model} or {field}, not both")));
    }
    object
        .remove(&model)
        .map(|value| observed_id(&value, &model))
        .transpose()
}

fn observed_browser_results(history: &[ChatMessage], now_ms: u64) -> Vec<BrowserActionResult> {
    history
        .iter()
        .rev()
        .filter(|message| matches!(message.role, ChatRole::Tool | ChatRole::UntrustedOutput))
        .filter(|message| {
            message.data_envelope.as_ref().is_some_and(|envelope| {
                envelope
                    .retention
                    .expires_at_unix_ms
                    .is_none_or(|expiry| expiry > now_ms)
            })
        })
        .filter_map(crate::agent_loop::verified_browser_result)
        .collect()
}

/// An observed browser ID is local to a single physical device and profile.
pub(crate) fn require_device_page(
    history: &[ChatMessage],
    device_id: &str,
    page: &BrowserPageRef,
    now_ms: u64,
) -> Result<(), AgentError> {
    let latest = history.iter().rev().find_map(|message| {
        let source = message.trusted_tool_result();
        let call_id = source.tool_call_id.as_deref()?;
        let envelope = source.data_envelope.as_ref()?;
        if envelope.provenance.source_object_id.as_deref()
            != Some(&format!("{device_id}:{call_id}"))
            || envelope
                .retention
                .expires_at_unix_ms
                .is_some_and(|expiry| expiry <= now_ms)
        {
            return None;
        }
        let result = crate::agent_loop::verified_browser_result(message)?;
        (result.page.page_id == page.page_id && result.page.adapter == page.adapter)
            .then_some(result.page)
    });
    if latest.as_ref() != Some(page) {
        return Err(invalid(
            "Use a current browser page observed on the same target device and browser profile",
        ));
    }
    Ok(())
}

pub(crate) fn resolve_with_references(
    call: &ToolCall,
    value: &mut Value,
    history: &[ChatMessage],
    now_ms: u64,
    expected: &[Value],
) -> Result<(), AgentError> {
    if !supports(&call.name) {
        return Ok(());
    }
    let object = value
        .as_object_mut()
        .ok_or_else(|| invalid("tool arguments must be an object"))?;
    if call.name == crate::tool_names::SPREADSHEET_CREATE_FILE {
        if let Some(formula_cell) = object.get_mut("formula_cell") {
            let Some(cell) = formula_cell.as_object_mut() else {
                return Err(invalid("formula_cell must be an object"));
            };
            match cell.get("locale") {
                Some(locale) if locale != "en-US-a1" => {
                    return Err(invalid("formula_cell.locale must be en-US-a1"));
                }
                Some(_) => {}
                None => {
                    cell.insert("locale".into(), json!("en-US-a1"));
                }
            }
        }
        return Ok(());
    }
    if call.name == crate::tool_names::BROWSER_NAVIGATE {
        let target = object
            .get_mut("target")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| invalid("browser target is required"))?;
        let url = target
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("browser target.url is required"))?;
        let derived = serde_json::to_value(origin_for_url(url)?).unwrap();
        match target.get("origin") {
            Some(origin) if origin != &derived => {
                return Err(invalid("browser target.origin does not match target.url"));
            }
            Some(_) => {}
            None => {
                target.insert("origin".into(), derived);
            }
        }
    }
    if call.name == crate::tool_names::BROWSER_WAIT {
        match object.get("state") {
            Some(state) if state != "present" => {
                return Err(invalid("browser wait state must be present"));
            }
            Some(_) => {}
            None => {
                object.insert("state".into(), json!("present"));
            }
        }
    }
    if call.name == crate::tool_names::BROWSER_NAVIGATE && !has_page_key(object) {
        return Ok(());
    }
    if !is_browser_tool(&call.name) {
        return Ok(());
    }
    if object.contains_key("page") && object.contains_key("page_id") {
        return Err(invalid("use page_id or page, not both"));
    }
    let Some(page_id) = object.remove("page_id") else {
        // For browser_navigate, an explicit `page` key that is not a valid object
        // (e.g. `null` or empty string) must be rejected instead of falling back.
        if call.name == crate::tool_names::BROWSER_NAVIGATE
            && let Some(page) = object.get("page")
            && !page.is_object()
        {
            return Err(invalid("page must be an observed browser page reference"));
        }
        return Ok(()); // Historical complete references remain readable.
    };
    let page_id = observed_id(&page_id, "page_id")?;
    let mut requested = Vec::new();
    for field in element_fields(&call.name) {
        if let Some(id) = remove_element_id(object, field)? {
            requested.push(((*field).to_owned(), id));
        }
    }
    if call.name == crate::tool_names::BROWSER_FILL_FORM {
        let fields = object
            .get_mut("fields")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| invalid("browser fields must be an array"))?;
        for (index, field) in fields.iter_mut().enumerate() {
            let item = field
                .as_object_mut()
                .ok_or_else(|| invalid("browser field must be an object"))?;
            if let Some(id) = remove_element_id(item, "element")? {
                requested.push((format!("fields[{index}].element"), id));
            }
        }
    }
    let mut expected_pages = expected
        .iter()
        .filter_map(|value| serde_json::from_value::<BrowserPageRef>(value.clone()).ok())
        .filter(|page| page.page_id == page_id);
    let expected_page = expected_pages.next();
    if expected_pages.any(|page| Some(&page) != expected_page.as_ref()) {
        return Err(invalid(
            "Conflicting browser references; select an observed page",
        ));
    }
    let results = observed_browser_results(history, now_ms);
    let latest = results.iter().find(|result| {
        result.page.page_id == page_id
            && expected_page
                .as_ref()
                .is_none_or(|page| page.adapter == result.page.adapter)
    });
    if expected_page.is_none()
        && let Some(latest) = latest
        && results.iter().any(|result| {
            result.page.page_id == page_id && result.page.adapter != latest.page.adapter
        })
    {
        return Err(invalid(
            "page_id is ambiguous across browser profiles; refresh the page",
        ));
    }
    let page = latest.map(|result| result.page.clone()).or(expected_page)
        .ok_or_else(|| invalid("page_id was not observed in a current verified browser result or authorized attachment"))?;
    page.validate()
        .map_err(|_| invalid("invalid observed browser page"))?;
    let result = results.iter().find(|result| {
        result.page == page
            && result.snapshot.as_ref().is_some_and(|snapshot| {
                requested.iter().all(|(_, id)| {
                    snapshot
                        .elements
                        .iter()
                        .any(|element| element.element_id == *id)
                })
            })
    });
    let elements = if let Some(result) = result {
        result.snapshot.as_ref().unwrap().elements.clone()
    } else {
        expected
            .iter()
            .filter_map(|value| {
                serde_json::from_value::<desk_agent_protocol::browser_control::BrowserElementRef>(
                    value.clone(),
                )
                .ok()
            })
            .collect()
    };
    object.insert("page".into(), serde_json::to_value(&page).unwrap());
    for (field, id) in requested {
        let element = elements.iter().find(|element| element.element_id == id)
            .ok_or_else(|| invalid("element_id was not observed with this current page; take a fresh browser snapshot"))?;
        element.validate_for_page(&page).map_err(|_| {
            invalid(
                "element reference belongs to another page/document; take a fresh browser snapshot",
            )
        })?;
        let encoded = serde_json::to_value(element).unwrap();
        if let Some(index) = field
            .strip_prefix("fields[")
            .and_then(|rest| rest.strip_suffix("].element"))
        {
            let index: usize = index.parse().unwrap();
            object["fields"].as_array_mut().unwrap()[index]["element"] = encoded;
        } else {
            object.insert(field, encoded);
        }
    }
    Ok(())
}

fn replace_reference(object: &mut serde_json::Map<String, Value>, field: &str, id_key: &str) {
    if let Some(reference) = object.remove(field) {
        object.insert(
            id_key.into(),
            reference.get(id_key).cloned().unwrap_or(Value::Null),
        );
    }
}

pub(crate) fn project_arguments(tool: &str, value: &mut Value) {
    if !supports(tool) {
        return;
    }
    let Some(object) = value.as_object_mut() else {
        return;
    };
    if tool == crate::tool_names::SPREADSHEET_CREATE_FILE {
        if let Some(cell) = object
            .get_mut("formula_cell")
            .and_then(Value::as_object_mut)
        {
            cell.remove("locale");
        }
        return;
    }
    if tool == crate::tool_names::BROWSER_NAVIGATE
        && let Some(target) = object.get_mut("target").and_then(Value::as_object_mut)
    {
        target.remove("origin");
    }
    if tool == crate::tool_names::BROWSER_WAIT {
        object.remove("state");
    }
    if !is_browser_tool(tool) {
        return;
    }
    replace_reference(object, "page", "page_id");
    for field in element_fields(tool) {
        replace_reference(object, field, &format!("{field}_id"));
    }
    if tool == crate::tool_names::BROWSER_FILL_FORM
        && let Some(fields) = object.get_mut("fields").and_then(Value::as_array_mut)
    {
        for field in fields {
            if let Some(item) = field.as_object_mut() {
                replace_reference(item, "element", "element_id");
            }
        }
    }
}

fn replace_schema_reference(object: &mut Value, field: &str, id_key: &str) {
    let Some(properties) = object.get_mut("properties").and_then(Value::as_object_mut) else {
        return;
    };
    if properties.remove(field).is_none() {
        return;
    }
    properties.insert(
        id_key.into(),
        json!({"type":"string","minLength":1,"maxLength":256,
        "description":"ID from the current browser observation."}),
    );
    if let Some(required) = object.get_mut("required").and_then(Value::as_array_mut) {
        for item in required {
            if item == field {
                *item = json!(id_key);
            }
        }
    }
}

pub(crate) fn project_tool(tool: &mut ToolSpec) {
    if !supports(&tool.name) {
        return;
    }
    let schema = &mut tool.parameters_schema;
    if tool.name == crate::tool_names::SPREADSHEET_CREATE_FILE {
        if let Some(cell) = schema.pointer_mut("/properties/formula_cell") {
            if let Some(properties) = cell.get_mut("properties").and_then(Value::as_object_mut) {
                properties.remove("locale");
            }
            if let Some(required) = cell.get_mut("required").and_then(Value::as_array_mut) {
                required.retain(|item| item != "locale");
            }
        }
        return;
    }
    if tool.name == crate::tool_names::BROWSER_NAVIGATE
        && let Some(target) = schema.pointer_mut("/properties/target")
    {
        target["properties"]
            .as_object_mut()
            .unwrap()
            .remove("origin");
        target["required"]
            .as_array_mut()
            .unwrap()
            .retain(|item| item != "origin");
    }
    if tool.name == crate::tool_names::BROWSER_WAIT {
        schema["properties"]
            .as_object_mut()
            .unwrap()
            .remove("state");
        schema["required"]
            .as_array_mut()
            .unwrap()
            .retain(|item| item != "state");
    }
    if !is_browser_tool(&tool.name) {
        return;
    }
    replace_schema_reference(schema, "page", "page_id");
    for field in element_fields(&tool.name) {
        replace_schema_reference(schema, field, &format!("{field}_id"));
    }
    if tool.name == crate::tool_names::BROWSER_FILL_FORM
        && let Some(field) = schema.pointer_mut("/properties/fields/items")
    {
        replace_schema_reference(field, "element", "element_id");
    }
}

pub(crate) fn page_projection(page: &BrowserPageRef) -> Value {
    json!({"page_id":page.page_id,"origin":page.origin})
}

pub(crate) fn element_projection(element: &BrowserElementRef) -> Value {
    json!({"element_id":element.element_id,"role":element.role,
        "accessible_name":element.accessible_name,"value":element.value})
}

pub(crate) fn project_result_message(message: &mut ChatMessage) {
    if crate::agent_loop::verified_browser_result(message).is_none() {
        return;
    }
    let Ok(mut value) = serde_json::from_str::<Value>(&message.text) else {
        return;
    };
    let result = if value.pointer("/output/kind") == Some(&json!("browser")) {
        &mut value["output"]["value"]
    } else {
        &mut value
    };
    if let Some(object) = result.as_object_mut() {
        object.remove("schema_version");
    }
    if let Some(page) = result.get_mut("page")
        && let Ok(reference) = serde_json::from_value::<BrowserPageRef>(page.clone())
    {
        *page = page_projection(&reference);
    }
    if let Some(snapshot) = result.get_mut("snapshot").and_then(Value::as_object_mut) {
        snapshot.remove("schema_version");
        if let Some(page) = snapshot.get_mut("page")
            && let Ok(reference) = serde_json::from_value::<BrowserPageRef>(page.clone())
        {
            *page = page_projection(&reference);
        }
        if let Some(elements) = snapshot.get_mut("elements").and_then(Value::as_array_mut) {
            for element in elements {
                if let Ok(reference) = serde_json::from_value::<BrowserElementRef>(element.clone())
                {
                    *element = element_projection(&reference);
                }
            }
        }
    }
    message.replace_identifiers(value.to_string());
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn browser_results_hide_versions_without_rewriting_evidence() {
        use crate::{
            model_message_labels::model_bound_user_message, prompt::ResponseFormatSpec,
            seam::ModelRequest,
        };
        use desk_agent_protocol::data_lineage::DestinationIdentity;

        let page = json!({
            "schema_version": desk_agent_protocol::browser_control::BROWSER_CONTROL_SCHEMA_VERSION,
            "adapter": {"engine":"chrome_extension","device_id":"device","os_session_id":"session",
                "browser_major_version":144,"browser_version":"144.0.0.0","adapter_id":"extension",
                "adapter_version":"1.0","profile_incarnation":"profile","connection_revision":1},
            "page_id":"page","page_incarnation":"incarnation",
            "origin":{"kind":"https","host_ascii":"example.com","port":443},
            "document_revision":1,"url_sha256":"a".repeat(64),"observed_at_unix_ms":1
        });
        let business_value = r#"{"schema_version":17}"#;
        let result = json!({
            "schema_version": desk_agent_protocol::browser_control::BROWSER_CONTROL_SCHEMA_VERSION,
            "call_id":"call","outcome":"snapshot_captured","page":page,
            "snapshot":{"schema_version":desk_agent_protocol::browser_control::BROWSER_CONTROL_SCHEMA_VERSION,
                "page":page,"elements":[{"page_id":"page","page_incarnation":"incarnation",
                    "document_revision":1,"element_id":"element","role":"textbox",
                    "accessible_name":"Business JSON","value":business_value,"element_revision":1}],
                "truncated":false,"captured_at_unix_ms":1},
            "form_readback":[],"completed_at_unix_ms":2
        });
        serde_json::from_value::<BrowserActionResult>(result.clone())
            .unwrap()
            .validate()
            .unwrap();
        let owner = model_bound_user_message(
            "owner".into(),
            "Inspect the page".into(),
            DestinationIdentity::Model {
                connection_id: "connection".into(),
                connection_revision: 1,
                model_id: "model".into(),
                profile_revision: 1,
            },
        )
        .unwrap();
        for (wrapped, role) in [
            (false, ChatRole::Tool),
            (true, ChatRole::Tool),
            (true, ChatRole::UntrustedOutput),
        ] {
            let payload = if wrapped {
                json!({"work_id":"work","action_request_id":"action","execution_generation":"generation",
                    "result":"verified","facts":[],"message":"schema_version is business text",
                    "output":{"kind":"browser","value":result}})
            } else {
                result.clone()
            };
            let original_text = payload.to_string();
            let mut message = ChatMessage::tool_result("receipt", "call", &original_text);
            message.role = role;
            message.data_envelope = crate::model_message_labels::named_envelope(
                &crate::model_content::ModelContent::builder()
                    .unverified(&crate::model_content::Unverified::new(&original_text))
                    .build(),
                owner.data_envelope.as_ref(),
                "call",
                "browser_snapshot_page",
                false,
            )
            .unwrap();
            let request = ModelRequest::text_only(vec![message], ResponseFormatSpec::None);
            let original = serde_json::to_string(&request.messages).unwrap();
            let projected = crate::ui_model_ids::project_request(&request);
            let body: Value = serde_json::from_str(&projected.messages[0].text).unwrap();
            let model_result = if wrapped {
                &body["output"]["value"]
            } else {
                &body
            };
            assert!(model_result.get("schema_version").is_none());
            assert!(model_result["snapshot"].get("schema_version").is_none());
            assert_eq!(
                model_result["snapshot"]["elements"][0]["value"],
                business_value
            );
            assert_eq!(model_result["outcome"], "snapshot_captured");
            assert_eq!(model_result["snapshot"]["captured_at_unix_ms"], 1);
            if wrapped {
                assert_eq!(body["message"], "schema_version is business text");
            }
            assert_eq!(serde_json::to_string(&request.messages).unwrap(), original);
            assert_eq!(
                serde_json::to_string(&crate::ui_model_ids::project_request(&projected).messages)
                    .unwrap(),
                serde_json::to_string(&projected.messages).unwrap(),
            );
        }
    }

    pub(crate) fn test_page() -> BrowserPageRef {
        serde_json::from_value(json!({
            "schema_version": desk_agent_protocol::browser_control::BROWSER_CONTROL_SCHEMA_VERSION,
            "adapter": {"engine":"chrome_extension","device_id":"native-browser",
                "os_session_id":"session","browser_major_version":144,
                "browser_version":"144.0.0.0","adapter_id":"extension","adapter_version":"1.0",
                "profile_incarnation":"profile","connection_revision":1},
            "page_id":"shared-tab","page_incarnation":"incarnation",
            "origin":{"kind":"https","host_ascii":"example.com","port":443},
            "document_revision":1,"url_sha256":"a".repeat(64),"observed_at_unix_ms":1
        }))
        .unwrap()
    }

    pub(crate) fn page_receipt(device: &str, page: &BrowserPageRef, call_id: &str) -> ChatMessage {
        use crate::model_message_labels::model_bound_user_message;
        use desk_agent_protocol::data_lineage::DestinationIdentity;
        let owner = model_bound_user_message(
            "owner".into(),
            "Inspect the selected device".into(),
            DestinationIdentity::Model {
                connection_id: "connection".into(),
                connection_revision: 1,
                model_id: "model".into(),
                profile_revision: 1,
            },
        )
        .unwrap();
        let body = json!({
            "schema_version": desk_agent_protocol::browser_control::BROWSER_CONTROL_SCHEMA_VERSION,
            "call_id":call_id,"outcome":"page_opened","page":page,"snapshot":null,
            "form_readback":[],"completed_at_unix_ms":2
        })
        .to_string();
        let mut message = ChatMessage::tool_result(call_id, call_id, &body);
        let mut envelope = crate::model_message_labels::named_envelope(
            &crate::model_content::ModelContent::builder()
                .unverified(&crate::model_content::Unverified::new(&body))
                .build(),
            owner.data_envelope.as_ref(),
            call_id,
            "browser_navigate",
            false,
        )
        .unwrap()
        .unwrap();
        envelope.provenance.source_object_id = Some(format!("{device}:{call_id}"));
        envelope.retention.expires_at_unix_ms = Some(100);
        message.data_envelope = Some(envelope);
        message.tool_ok = Some(true);
        message
    }

    #[test]
    fn selected_browser_pages_require_current_receipts_from_the_physical_device() {
        let page = test_page();
        let receipt = page_receipt;
        let newer = BrowserPageRef {
            document_revision: 2,
            ..page.clone()
        };
        let history = [
            receipt("device:a", &page, "open-a"),
            receipt("device-b", &newer, "open-b"),
        ];
        require_device_page(&history, "device:a", &page, 3).unwrap();
        require_device_page(&history, "device-b", &newer, 3).unwrap();
        assert!(require_device_page(&history, "device-b", &page, 3).is_err());
        assert!(require_device_page(&history, "device:a", &newer, 3).is_err());
        assert!(require_device_page(&history, "device:a", &page, 100).is_err());

        let refreshed = [history[0].clone(), receipt("device:a", &newer, "refresh-a")];
        assert!(require_device_page(&refreshed, "device:a", &page, 3).is_err());
        require_device_page(&refreshed, "device:a", &newer, 3).unwrap();

        let mut other_profile = newer.clone();
        other_profile.adapter.profile_incarnation = "another-profile".into();
        let profiles = [
            history[0].clone(),
            receipt("device-b", &other_profile, "open-other"),
        ];
        let snapshot = call(
            "browser_snapshot_page",
            json!({"page_id":page.page_id,"max_elements":8}),
        );
        let mut input: Value = serde_json::from_str(&snapshot.arguments_json).unwrap();
        assert!(resolve_with_references(&snapshot, &mut input, &profiles, 3, &[]).is_err());
        let mut input: Value = serde_json::from_str(&snapshot.arguments_json).unwrap();
        let selected = serde_json::to_value(&page).unwrap();
        resolve_with_references(
            &snapshot,
            &mut input,
            &profiles,
            3,
            std::slice::from_ref(&selected),
        )
        .unwrap();
        assert_eq!(input["page"], selected);
    }

    #[test]
    fn attachment_references_resolve_and_reject_a_changed_document() {
        let page: BrowserPageRef = serde_json::from_value(json!({
            "schema_version": desk_agent_protocol::browser_control::BROWSER_CONTROL_SCHEMA_VERSION,
            "adapter": {"engine":"chrome_extension","device_id":"device","os_session_id":"session",
                "browser_major_version":144,"browser_version":"144.0.0.0","adapter_id":"extension",
                "adapter_version":"1.0","profile_incarnation":"profile","connection_revision":1},
            "page_id":"native-page","page_incarnation":"original","origin":{"kind":"https","host_ascii":"example.com","port":443},
            "document_revision":1,"url_sha256":"a".repeat(64),"observed_at_unix_ms":1
        })).unwrap();
        let element: BrowserElementRef = serde_json::from_value(json!({
            "page_id":page.page_id,"page_incarnation":page.page_incarnation,"document_revision":1,
            "element_id":"native-element","role":"button","accessible_name":"Submit","value":null,"element_revision":1
        })).unwrap();
        let observed = vec![
            serde_json::to_value(&page).unwrap(),
            serde_json::to_value(&element).unwrap(),
        ];
        let call = call(
            "browser_activate_element",
            json!({"page_id":"native-page","element_id":"native-element"}),
        );
        let mut value: Value = serde_json::from_str(&call.arguments_json).unwrap();
        resolve_with_references(&call, &mut value, &[], 2, &observed).unwrap();
        assert_eq!(value["page"], observed[0]);
        assert_eq!(value["element"], observed[1]);
        let mut changed = observed;
        changed[0]["document_revision"] = json!(2);
        let mut value: Value = serde_json::from_str(&call.arguments_json).unwrap();
        assert!(resolve_with_references(&call, &mut value, &[], 2, &changed).is_err());
    }

    fn call(name: &str, value: Value) -> ToolCall {
        ToolCall {
            id: "model-call".into(),
            name: name.into(),
            arguments_json: value.to_string(),
        }
    }

    #[test]
    fn fixed_inputs_are_derived_before_exact_authorization() {
        let open = call(
            "browser_navigate",
            json!({"target":{"url":"https://mail.google.com/mail/u/0/"}}),
        );
        let resolved = crate::ui_model_ids::resolve_call(&open, &[], 1).unwrap();
        let value: Value = serde_json::from_str(&resolved.arguments_json).unwrap();
        assert_eq!(
            value["target"]["origin"],
            json!({"kind":"https","host_ascii":"mail.google.com","port":443})
        );
        assert!(crate::ui_model_ids::matches_display(
            &open.name,
            &open.arguments_json,
            &resolved.arguments_json
        ));
        let forged = call(
            "browser_navigate",
            json!({"target":{"url":"https://mail.google.com/",
            "origin":{"kind":"https","host_ascii":"app.slack.com","port":443}}}),
        );
        assert!(crate::ui_model_ids::resolve_call(&forged, &[], 1).is_err());
        let formula = call(
            "spreadsheet_create_file",
            json!({"preview_id":"p","file_name":"r.xlsx",
            "formula_cell":{"target_cell":"Merged!D2","formula":"=A2+B2"}}),
        );
        let resolved = crate::ui_model_ids::resolve_call(&formula, &[], 1).unwrap();
        let value: Value = serde_json::from_str(&resolved.arguments_json).unwrap();
        assert_eq!(value["formula_cell"]["locale"], "en-US-a1");
        assert!(crate::ui_model_ids::matches_display(
            &formula.name,
            &formula.arguments_json,
            &resolved.arguments_json
        ));
        let wrong = call(
            "spreadsheet_create_file",
            json!({"formula_cell":{"locale":"fr-FR"}}),
        );
        assert!(crate::ui_model_ids::resolve_call(&wrong, &[], 1).is_err());
        let open = call(
            "browser_navigate",
            json!({"target":{"url":"https://mail.google.com/"}}),
        );
        let resolved = crate::ui_model_ids::resolve_call(&open, &[], 1).unwrap();
        let value: Value = serde_json::from_str(&resolved.arguments_json).unwrap();
        assert_eq!(value["target"]["origin"]["host_ascii"], "mail.google.com");
    }

    #[test]
    fn model_schemas_use_short_ids_and_omit_derived_fields() {
        let registry = crate::ai_agent::ai_agent_provider_registry();
        for name in [
            "browser_navigate",
            "browser_snapshot_page",
            "browser_wait",
            "browser_fill_form",
            "browser_upload_file",
            "browser_activate_element",
        ] {
            let mut spec = registry
                .capability_for_tool(name)
                .unwrap()
                .registered_tool()
                .spec;
            crate::ui_model_ids::project_tool(&mut spec);
            assert!(
                spec.parameters_schema
                    .pointer("/properties/page_id")
                    .is_some(),
                "{name}"
            );
            assert!(
                spec.parameters_schema.pointer("/properties/page").is_none(),
                "{name}"
            );
        }
        let mut wait = registry
            .capability_for_tool("browser_wait")
            .unwrap()
            .registered_tool()
            .spec;
        crate::ui_model_ids::project_tool(&mut wait);
        assert!(
            wait.parameters_schema
                .pointer("/properties/element_id")
                .is_some()
        );
        assert!(
            wait.parameters_schema
                .pointer("/properties/state")
                .is_none()
        );
        let mut open = registry
            .capability_for_tool("browser_navigate")
            .unwrap()
            .registered_tool()
            .spec;
        crate::ui_model_ids::project_tool(&mut open);
        assert!(
            open.parameters_schema
                .pointer("/properties/target/properties/origin")
                .is_none()
        );
        let mut formula = registry
            .capability_for_tool("spreadsheet_create_file")
            .unwrap()
            .registered_tool()
            .spec;
        crate::ui_model_ids::project_tool(&mut formula);
        assert!(
            formula
                .parameters_schema
                .pointer("/properties/locale")
                .is_none()
        );
    }
}
