//! Model schema constraints and one shared reminder to follow them.
use crate::chat::ToolSpec;
use serde_json::{Value, json};

const SCHEMA_REMINDER: &str = "Follow schema limits.";

pub(crate) fn project(tool: &mut ToolSpec) {
    let schema = &mut tool.parameters_schema;
    match tool.name.as_str() {
        crate::tool_names::CONVERSATION_LOAD_HISTORY => {
            schema["allOf"] = json!([
                {"if":{"anyOf":[{"required":["result_message_id"]},{"required":["file_index"]}]},"then":{"not":{"anyOf":[{"required":["limit"]},{"required":["before_message_id"]},{"required":["around_message_id"]},{"required":["include_tool_results"]},{"required":["result_message_id","file_index"]}]}}},
                {"if":{"required":["query"]},"then":{"required":["result_message_id","field"],"not":{"anyOf":[{"required":["start_line"]},{"required":["max_lines"]}]}}},
                {"if":{"required":["file"]},"then":{"required":["file_index"],"properties":{"file_index":{"const":true}}}}
            ]);
        }
        crate::tool_names::DESKTOP_CAPTURE_SCREEN => {
            schema["not"] = json!({"required":["display","window_id"]})
        }
        crate::tool_names::FILE_LIST => {
            schema["allOf"] = json!([
                {"if":{"required":["cursor"]},"then":{"required":["paginate"],"properties":{"paginate":{"const":true}}}},
                {"if":{"required":["paginate"],"properties":{"paginate":{"const":true}}},"then":{"properties":{"max_entries":{"minimum":2},"max_depth":{"const":1}},"not":{"required":["relative_path"]}}}
            ])
        }
        crate::tool_names::FILE_READ_TEXT => {
            schema["anyOf"] = json!([
                {"required":["file"]},
                {"required":["directory","relative_path"]}
            ]);
            schema["allOf"] = json!([
                {"if":{"required":["file"]},"then":{"not":{"anyOf":[{"required":["directory"]},{"required":["relative_path"]}]}}},
                {"if":{"required":["ranges"]},"then":{"not":{"anyOf":[{"required":["query"]},{"required":["start_line"]},{"required":["max_lines"]},{"required":["start_byte"]},{"required":["max_matches"]},{"required":["regex"]},{"required":["context_lines"]},{"required":["case_sensitive"]}]}}}
            ]);
        }
        crate::tool_names::COMMAND_RUN => {
            schema["anyOf"] = json!([
                {"required":["timeout_ms"],"properties":{"run_in_background":{"const":false}}},
                {"required":["run_in_background"],"properties":{"run_in_background":{"const":true}},"not":{"required":["timeout_ms"]}}
            ]);
        }
        crate::tool_names::DESKTOP_INSPECT_UI => {
            schema["anyOf"] = json!([
                {"required":["query"]},
                {"required":["roles"],"properties":{"roles":{"minItems":1}}},
                {"required":["element_id"]},
                {"required":["focused_only"],"properties":{"focused_only":{"const":true}}},
                {"required":["root_id"],"not":{"required":["overview"],"properties":{"overview":{"const":false}}}},
                {"required":["root_id","element_only"],"properties":{"element_only":{"const":true}}},
                {"required":["allow_unfiltered"],"properties":{"allow_unfiltered":{"const":true}}}
            ]);
            schema["allOf"] = json!([
                {"if":{"required":["element_only"],"properties":{"element_only":{"const":true}}},"then":{"not":{"required":["query"]}}},
                {"if":{"required":["focused_only"],"properties":{"focused_only":{"const":true}}},"then":{"properties":{"element_only":{"const":false},"allow_unfiltered":{"const":false},"scope":{"const":"content"},"roles":{"maxItems":0}},"not":{"anyOf":[{"required":["element_id"]},{"required":["wait"]},{"required":["query"]}]}}}
            ]);
            if schema["properties"].get("wait").is_some() {
                schema["allOf"].as_array_mut().unwrap().push(json!({
                    "if":{"required":["wait"],"properties":{"wait":{"required":["condition"],"properties":{"condition":{"const":"appeared"}}}}},
                    "then":{"required":["root_id","query"]}
                }));
            }
        }
        "app_list" | "system_list_processes" => {
            schema["anyOf"] = json!([
                {"required":["query"]},
                {"required":["allow_unfiltered"],"properties":{"allow_unfiltered":{"const":true}}}
            ])
        }
        "conversation_read_attachment" => {
            schema["not"] = json!({"required":["query"],"anyOf":[{"required":["start_line"]},{"required":["end_line"]}]});
            schema["allOf"] = json!([{"if":{"not":{"required":["query"]}},"then":{"properties":{"regex":{"const":true},"case_sensitive":{"const":true},"context_lines":{"const":0}}}}]);
        }
        crate::tool_names::DOCUMENT_CONVERT => {
            schema["properties"]["conversion"]["allOf"] = json!([
                {"if":{"required":["kind"],"properties":{"kind":{"enum":["markdown_to_pdf","text_to_pdf","typst_to_pdf"]}}},"then":{"not":{"anyOf":[{"required":["pages"]},{"required":["page_markers"]}]}}}
            ])
        }
        crate::tool_names::PLAN_UPDATE => {
            schema["allOf"] = json!([{
                "if": {"not": {"required": ["merge"], "properties": {"merge": {"const": true}}}},
                "then": {"properties": {"items": {"items": {"required": ["item_id", "description", "status"]}}}}
            }]);
        }
        "app_launch" => {
            schema["allOf"] = json!([{
                "if":{"required":["target"],"properties":{"target":{"required":["kind"],"properties":{"kind":{"enum":["macos_bundle","windows_app_id"]}}}}},
                "then":{"properties":{"cwd":{"type":"null"},"run_as_admin":{"const":false}}}
            }])
        }
        _ => {}
    }
    add_byte_budgets(schema, &tool.name);
    if !tool.description.contains(SCHEMA_REMINDER) {
        tool.description.push(' ');
        tool.description.push_str(SCHEMA_REMINDER);
    }
}

fn add_byte_budgets(schema: &mut Value, tool: &str) {
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        for (name, field) in properties {
            let limit = match name.as_str() {
                "body_plain_text" | "content_utf8" | "old_text" | "new_text" => Some(65536),
                "subject" => Some(998),
                "address" | "display_name" => Some(512),
                "command" => Some(16384),
                "text"
                    if matches!(tool, "desktop_send_raw_input" | "desktop_send_output_input") =>
                {
                    Some(512)
                }
                "text" | "value"
                    if matches!(
                        tool,
                        "desktop_run_ui_actions"
                            | "desktop_send_background_input"
                            | "spreadsheet_update_live"
                            | "spreadsheet_update_copy"
                    ) =>
                {
                    Some(16384)
                }
                "formula"
                    if matches!(tool, "spreadsheet_update_live" | "spreadsheet_update_copy") =>
                {
                    Some(4096)
                }
                "text"
                    if matches!(
                        tool,
                        "document_replace_live_body"
                            | "document_replace_copy_body"
                            | "presentation_update_live"
                            | "presentation_update_copy"
                    ) =>
                {
                    Some(65536)
                }
                "file_name" | "output_name" => Some(200),
                "native_file_name" => Some(255),
                _ => None,
            };
            if let Some(limit) = limit
                && field.is_object()
            {
                field["x-maxUtf8Bytes"] = json!(limit);
            }
        }
    }
    // Only schema children carry constraints; examples, enums and literal data remain opaque.
    if let Some(object) = schema.as_object_mut() {
        for (key, child) in object {
            match key.as_str() {
                "properties" | "patternProperties" | "$defs" | "definitions"
                | "dependentSchemas" => {
                    if let Some(properties) = child.as_object_mut() {
                        for field in properties.values_mut() {
                            add_byte_budgets(field, tool);
                        }
                    }
                }
                "items"
                | "additionalProperties"
                | "contains"
                | "not"
                | "if"
                | "then"
                | "else"
                | "oneOf"
                | "anyOf"
                | "allOf"
                | "prefixItems" => {
                    if let Some(variants) = child.as_array_mut() {
                        for variant in variants {
                            add_byte_budgets(variant, tool);
                        }
                    } else {
                        add_byte_budgets(child, tool);
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests;
