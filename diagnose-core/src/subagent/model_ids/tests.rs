use super::*;
use crate::{
    chat::{ToolCall, ToolCallRef},
    native_ids::{self, Kind},
    ui_references::UiReferenceState,
};
use serde_json::json;

fn observed(references: &mut UiReferenceState, result: Value) -> ChatMessage {
    let messages = vec![
        ChatMessage::agent_tool_calls(
            "proposal",
            "",
            vec![ToolCallRef {
                id: "call".into(),
                name: crate::tool_names::SUBAGENT_MANAGE.into(),
                arguments_json: "{}".into(),
            }],
        ),
        ChatMessage::tool_result("result", "call", result.to_string()),
    ];
    assert!(references.observe(&messages).unwrap());
    let mut projected = messages[1].clone();
    references.project_message(&mut projected);
    projected
}

#[test]
fn subagent_and_task_ids_are_presented_and_accepted_as_aliases() {
    let subagent = native_ids::stable(Kind::SubAgent, &"creation");
    let task = native_ids::stable(Kind::Task, &"assignment");
    let mut references = UiReferenceState::default();
    let projected = observed(
        &mut references,
        json!({"subagent_id":subagent,"tasks":[{"task_id":task,"state":"todo"}]}),
    );
    let value: Value = serde_json::from_str(&projected.text).unwrap();
    assert_eq!(value["subagent_id"], "ag1");
    assert_eq!(value["tasks"][0]["task_id"], "task1");
    for (tool, aliased, native) in [
        (
            crate::tool_names::SUBAGENT_MANAGE_TASK,
            json!({"subagent_id":"ag1","title":"Check"}),
            json!({"subagent_id":subagent,"title":"Check"}),
        ),
        (
            crate::tool_names::SUBAGENT_MANAGE_TASK,
            json!({"task_id":"task1","expected_revision":1}),
            json!({"task_id":task,"expected_revision":1}),
        ),
        (
            crate::tool_names::SUBAGENT_WAIT,
            json!({"task_ids":["task1"]}),
            json!({"task_ids":[task]}),
        ),
    ] {
        for arguments in [&aliased, &native] {
            let call = ToolCall {
                id: "control".into(),
                name: tool.into(),
                arguments_json: arguments.to_string(),
            };
            let (resolved, expected) = references.expand_call(&call).unwrap();
            assert!(expected.is_empty());
            assert_eq!(
                serde_json::from_str::<Value>(&resolved.arguments_json).unwrap(),
                native
            );
        }
        let mut recorded = native.clone();
        references.alias_selector_ids(&mut recorded);
        assert_eq!(recorded, aliased);
    }
    // An alias this conversation never issued is rejected.
    let call = ToolCall {
        id: "control".into(),
        name: crate::tool_names::SUBAGENT_MANAGE_TASK.into(),
        arguments_json: json!({"task_id":"task9","expected_revision":1}).to_string(),
    };
    assert!(references.expand_call(&call).is_err());
}

#[test]
fn internal_metadata_is_omitted_without_touching_deliverables() {
    let id = native_ids::stable(Kind::Task, &"creation");
    let mut value = json!({
        "wait_id":"internal-wait", "tasks":[{
            "task_id":id,"state":"done","child_session_id":"child","group_id":"group",
            "result":{"summary":"Keep child and group verbatim"}, "note":{"task_id":"business-id"}
        }]
    });
    omit_internal_selectors(&mut value);
    assert!(value.get("wait_id").is_none());
    assert!(value["tasks"][0].get("child_session_id").is_none());
    assert!(value["tasks"][0].get("group_id").is_none());
    assert_eq!(value["tasks"][0]["task_id"], id);
    assert_eq!(value["tasks"][0]["note"]["task_id"], "business-id");
    assert_eq!(
        value["tasks"][0]["result"]["summary"],
        "Keep child and group verbatim"
    );
}

#[test]
fn only_server_labelled_subagent_results_are_receipts() {
    let issuing = crate::model_message_labels::model_bound_user_message(
        "issuing".into(),
        "List the subagents".into(),
        desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        },
    )
    .unwrap()
    .data_envelope
    .unwrap();
    let inputs = std::slice::from_ref(&issuing);
    let mut message = ChatMessage::tool_result("result", "call", "{}");
    assert!(!is_receipt(&message));
    message.set_label(Some(
        crate::subagent::projection::envelope(
            "result",
            "{}",
            crate::tool_names::SUBAGENT_LIST,
            inputs,
        )
        .unwrap(),
    ));
    assert!(is_receipt(&message));
    message.tool_ok = Some(false);
    assert!(!is_receipt(&message));
    let mut other = ChatMessage::tool_result("other", "call", "{}");
    other.set_label(Some(
        crate::subagent::projection::envelope("other", "{}", "read_file", inputs).unwrap(),
    ));
    assert!(!is_receipt(&other));
}
