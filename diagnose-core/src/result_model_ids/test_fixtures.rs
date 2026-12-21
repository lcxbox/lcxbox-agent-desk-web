//! Typed receipts shared by the request planner and both host wire tests.
use super::*;
use crate::{chat::ToolCall, seam::ModelRequest, session::PersistedAgentSession};
use desk_agent_protocol::{
    AgentScope,
    computer_use::{ObjectKind, ObjectRef},
    data_lineage::DestinationIdentity,
};

pub(crate) fn evidence(tool: &str, id: &str, arguments: Value, result: Value) -> Vec<ChatMessage> {
    let owner = crate::model_message_labels::model_bound_user_message(
        "owner".into(),
        "Requested operation".into(),
        DestinationIdentity::Model {
            connection_id: "test".into(),
            connection_revision: 1,
            model_id: "test".into(),
            profile_revision: 1,
        },
    )
    .unwrap();
    let text = result.to_string();
    let mut receipt = ChatMessage::tool_result("receipt", id, &text);
    receipt.data_envelope = crate::model_message_labels::named_envelope(
        &crate::model_content::ModelContent::builder()
            .unverified(&crate::model_content::Unverified::new(&text))
            .build(),
        owner.data_envelope.as_ref(),
        id,
        tool,
        false,
    )
    .unwrap();
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let descriptor = registry.capability_for_tool(tool).unwrap();
    receipt
        .data_envelope
        .as_mut()
        .unwrap()
        .provenance
        .source_provider_id = registry
        .provider_for_capability(&descriptor.wire.capability_id)
        .unwrap()
        .wire
        .provider_id
        .clone();
    vec![
        owner,
        ChatMessage::agent_tool_calls(
            "source",
            "",
            vec![ToolCallRef {
                id: id.into(),
                name: tool.into(),
                arguments_json: arguments.to_string(),
            }],
        ),
        receipt,
    ]
}

pub(crate) fn read_receipt(
    session: &mut PersistedAgentSession,
    id: String,
    path: &str,
    whole: &str,
    range: std::ops::RangeInclusive<usize>,
    args: serde_json::Value,
) -> Vec<ChatMessage> {
    let (start, end) = range.into_inner();
    let lines = whole.lines().count();
    let bytes = whole.len();
    let digest = format!("{:x}", Sha256::digest(whole.as_bytes()));
    let content = whole
        .split_inclusive('\n')
        .skip(start - 1)
        .take(end - start + 1)
        .collect::<String>();
    let mut history = evidence(
        "read_text_file",
        &id,
        args,
        json!({"ReadContext":{"FileContentRead":{
            "file":{"token":id,"snapshot_id":id,"object_kind":"file","expires_at":"2099-01-01T00:00:00Z"},
            "display_name":path,"relative_path":path,"content_utf8":content,
            "byte_len":bytes,"sha256":digest,"total_lines":lines,"start_line":start,"end_line":end,"truncated":false,"next_start_byte":null,"matches":[]
        }}}),
    );
    let mut result = history.pop().unwrap();
    result.message_id = format!("receipt-{id}");
    result
        .data_envelope
        .as_mut()
        .unwrap()
        .provenance
        .source_object_id = Some(format!("device:{id}"));
    let original = ToolCall {
        id: id.clone(),
        name: "read_text_file".into(),
        arguments_json: history.last().unwrap().tool_calls[0].arguments_json.clone(),
    };
    let resolved = ToolCall {
        arguments_json: json!({"directory_request_id":"root-grant","relative_path":path})
            .to_string(),
        ..original.clone()
    };
    crate::file_handles::remember_call(session, &original, &resolved);
    result.tool_status = Some(desk_agent_protocol::agent_event::ToolStatus::Completed);

    history.push(result);
    history
}

pub fn overlapping_reads() -> ModelRequest {
    let mut session = PersistedAgentSession::new(
        "test-run",
        "owner",
        "device",
        1,
        AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "now",
    );
    crate::file_scope::approve_for_test(
        &mut session,
        "device",
        "root-grant",
        ObjectRef {
            object_kind: ObjectKind::Directory,
            token: "dir".into(),
            snapshot_id: "directory".into(),
            expires_at: String::new(),
        },
    );
    let text = (1..=180)
        .map(|n| format!("observed line {n}\n"))
        .collect::<String>();
    for (id, first) in [("one", 1), ("two", 61)] {
        let mut history = read_receipt(
            &mut session,
            id.to_owned(),
            "example.txt",
            &text,
            first..=first + 119,
            json!({"directory":"d1","relative_path":"example.txt","start_line":first,"max_lines":120}),
        );
        history[1].message_id = format!("call-{id}");
        if first != 1 {
            history.remove(0);
        }
        session.conversation.extend(history);
        session.observe_references().unwrap();
    }
    let mut request = ModelRequest::text_only(
        session.conversation,
        crate::prompt::ResponseFormatSpec::None,
    );
    request.ui_references = Some(session.ui_references);
    request.result_locators = locators(&request.messages);
    let mut history = crate::model_context::tool_history::ToolHistory::default();
    history
        .active
        .insert("receipt-one".into(), Default::default());
    crate::model_context::tool_history::file_overlap::select(&mut request, &history);
    request
}

pub fn ui_latest() -> ModelRequest {
    use crate::{
        model_context::tool_history::{Replay, UiReceiptReason},
        ui_references::UiReferenceState,
    };
    let mut messages = Vec::new();
    let mut refs = UiReferenceState::default();
    for id in ["prior", "current"] {
        let token = format!("native-opaque-{id}");
        let mut batch = evidence(
            "inspect_desktop_ui",
            id,
            json!({}),
            json!({"ReadContext":{"DesktopUiInspect":{
                "application_token":"native-owner","adapter":{"kind":"macos_accessibility","version":"1"},
                "snapshot_id":id, "truncated":false,"nodes":[{
                    "object_ref":{"object_kind":"ui_element","token":token,"snapshot_id":id,"expires_at":""},
                    "location":{"status":"unavailable"},"element_id":token,"name":format!("Button {id}"),"role":"button",
                    "enabled":"enabled","is_protected":true,"value":"protected-field","supported_actions":[]
                }]
            }}}),
        );
        batch[1].message_id = format!("call-{id}");
        batch[2].message_id = format!("receipt-{id}");
        batch[2].tool_status = Some(desk_agent_protocol::agent_event::ToolStatus::Completed);
        batch[2]
            .data_envelope
            .as_mut()
            .unwrap()
            .provenance
            .source_object_id = Some(format!("device:{id}"));
        if !messages.is_empty() {
            batch.remove(0);
        }
        messages.extend(batch);
        refs.observe(&messages).unwrap();
    }
    refs.register_message_ids(["receipt-prior", "receipt-current"])
        .unwrap();
    let mut request = ModelRequest::text_only(messages, crate::prompt::ResponseFormatSpec::None);
    request.use_case = crate::model_profile::ModelUseCase::Agent;
    request.ui_references = Some(refs);
    request.result_locators = locators(&request.messages);
    request.result_locators[0].replay = Replay::UiReceipt(UiReceiptReason::Superseded);
    request.result_locators[1].replay = Replay::Observation;
    request
}

/// Device-bound definitions before the host applies its model projection.
pub fn request_device_tools(names: &[&str], multiple: bool) -> Vec<crate::chat::ToolSpec> {
    let registry = crate::ai_agent::ai_agent_provider_registry_ref();
    names
        .iter()
        .map(|name| {
            let mut tool = registry
                .capability_for_tool(name)
                .unwrap()
                .registered_tool();
            crate::request_devices::add_target_selector(&mut tool, multiple);
            tool.spec
        })
        .collect()
}
