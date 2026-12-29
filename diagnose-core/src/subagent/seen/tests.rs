use super::*;
use crate::{
    chat::{ToolCall, ToolCallRef},
    model_message_labels::model_bound_user_message,
    native_ids::{self, Kind},
    subagent::{
        projection,
        wait::{SubAgentWait, WaitTarget},
    },
    ui_model_ids::project_request,
};
use desk_agent_protocol::data_lineage::DestinationIdentity;
use serde_json::json;

fn page(n: usize) -> ModelRequest {
    let owner = model_bound_user_message(
        "owner".into(),
        "Check disk".into(),
        DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        },
    )
    .unwrap();
    let mut messages = vec![owner.clone()];
    for (id, count) in [("previous", 1), ("current", n)] {
        let caller = ChatMessage::agent_tool_calls(
            id,
            "",
            vec![ToolCallRef {
                id: "same-id".into(),
                name: crate::tool_names::SUBAGENT_LIST.into(),
                arguments_json: r#"{"target":"tasks"}"#.into(),
            }],
        )
        .with_turn_id(id);
        let items = (0..count).map(|index| json!({
            "task_id":native_ids::stable(Kind::Task,&(id,index)),
            "subagent_id":native_ids::stable(Kind::SubAgent,&"child"),
            "title":"Disk","state":if index==1 {"blocked"} else {"done"},"revision":3,
            "details":"Find free space","acceptance_criteria":["Size"],
            "result":{"summary":"100 GB free","evidence_refs":["private-child-result"]},
            "ended_seq":1,"owner_read":false,"created_at":"2026-12-01T12:00:00Z","updated_at":"2026-12-01T12:00:02Z"
        })).collect::<Vec<_>>();
        let content = json!({"items":items,"next_cursor":"cursor"}).to_string();
        let result_id = format!("{id}-result");
        let mut result = ChatMessage::tool_result(&result_id, "same-id", &content);
        result.tool_ok = Some(true);
        result.set_label(Some(
            projection::envelope(
                &result_id,
                &content,
                crate::tool_names::SUBAGENT_LIST,
                std::slice::from_ref(owner.data_envelope.as_ref().unwrap()),
            )
            .unwrap(),
        ));
        messages.extend([caller, result]);
    }
    let mut request = ModelRequest::text_only(messages, crate::prompt::ResponseFormatSpec::None);
    let mut references = crate::ui_references::UiReferenceState::default();
    references.observe(&request.messages).unwrap();
    request.ui_references = Some(references);
    request
}

fn sent(request: &ModelRequest, wire: &ModelRequest) -> Vec<SeenTask> {
    sent_tasks(
        request,
        wire.messages
            .iter()
            .filter_map(|m| Some((m.tool_call_id.as_deref()?, m.text.as_str()))),
    )
}

#[test]
fn only_full_current_attempt_rows_survive_reuse_pagination_and_redaction() {
    let request = page(3);
    let mut wire = project_request(&request);
    let tasks = sent(&request, &wire);
    assert_eq!(tasks.len(), 2);
    assert!(
        tasks
            .iter()
            .all(|s| s.caller_id == "current" && s.result_id == "current-result")
    );
    let last = wire.messages.last_mut().unwrap();
    let mut body: Value = serde_json::from_str(&last.text).unwrap();
    assert_eq!(body["items"][0]["result"]["evidence_count"], 1);
    body["items"][0]["title"] = json!("redacted");
    last.text = body.to_string();
    assert_eq!(sent(&request, &wire), tasks[1..]);
    body["items"].as_array_mut().unwrap().pop();
    wire.messages.last_mut().unwrap().text = body.to_string();
    assert!(sent(&request, &wire).is_empty());
    assert_eq!(sent(&request, &project_request(&request)), tasks);
    let mut clipped = request.clone();
    let last = clipped.messages.last_mut().unwrap();
    last.text = last.text.replace("100 GB free", "100 GB");
    assert!(sent(&clipped, &project_request(&clipped)).is_empty());
    let mut no_registry = request;
    no_registry.ui_references = None;
    assert!(
        !project_request(&no_registry)
            .messages
            .last()
            .unwrap()
            .text
            .contains("private-child-result")
    );
    let large = page(36);
    assert_eq!(sent(&large, &project_request(&large)).len(), MAX_SEEN);
}

#[test]
fn only_uninterrupted_main_turn_accepts_a_matching_reply() {
    let request = page(1);
    let mut reply = ModelTurn::default();
    reply.provider_meta.seen_tasks = sent(&request, &project_request(&request));
    let mut session =
        PersistedAgentSession::subagent_for_test("child", "owner", "device", "parent", &[]);
    session.conversation = request.messages;
    session.delegation_group_id = Some("group".into());
    session.current_turn_id = Some("current".into());
    assert!(accepted_tasks(&session, &reply).is_empty());
    session.agent_role = AgentRole::Main;
    assert_eq!(accepted_tasks(&session, &reply).len(), 1);
    session.current_turn_id = Some("other".into());
    assert!(accepted_tasks(&session, &reply).is_empty());
    session.current_turn_id = Some("current".into());
    session.trigger_origin = crate::session::TriggerOrigin::ScheduledContinuation;
    assert!(accepted_tasks(&session, &reply).is_empty());
    session.trigger_origin = crate::session::TriggerOrigin::User;
    reply.tool_calls.push(ToolCall {
        id: "wait".into(),
        name: crate::tool_names::SUBAGENT_WAIT.into(),
        arguments_json: "{}".into(),
    });
    assert!(accepted_tasks(&session, &reply).is_empty());
    reply.tool_calls.clear();
    session.subagent_wait = Some(SubAgentWait {
        wait_id: "w".into(),
        tool_call_id: "wait".into(),
        result_message_id: "r".into(),
        target: WaitTarget::Updates { task_ids: vec![] },
    });
    assert!(accepted_tasks(&session, &reply).is_empty());
    session.subagent_wait = None;
    session.conversation.pop();
    assert!(accepted_tasks(&session, &reply).is_empty());
}
