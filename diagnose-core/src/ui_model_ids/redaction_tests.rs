use super::*;
use crate::{
    chat::{ToolCallRef, ToolSpec},
    model_profile::ModelUseCase,
    prompt::ResponseFormatSpec,
    seam::ModelRequest,
};

fn fake_token() -> String {
    format!("ghp_{}", "Qw12".repeat(9))
}

fn wire(request: &ModelRequest) -> String {
    serde_json::to_string(&request.messages).unwrap()
}

#[test]
fn credentials_are_hidden_in_every_non_assistant_message_but_assistant_text_is_replayed() {
    let token = fake_token();
    let secret = format!("password=hunter2 key {token}");
    let mut assistant = ChatMessage::agent_tool_calls(
        "assistant",
        format!("I saw {token}"),
        vec![ToolCallRef {
            id: "call".into(),
            name: "exec_command".into(),
            arguments_json: json!({"command": format!("echo {token}")}).to_string(),
        }],
    );
    assistant.reasoning = Some(format!("thinking about {token}"));
    assistant.normalized_inputs.insert(
        "call".into(),
        crate::model_input::lenient::NormalizedInput {
            original: json!({"command": format!("echo {token}"), "extra": 1}).to_string(),
            notice: format!("Ignored field extra; note {token}"),
        },
    );
    let mut image = ChatMessage::text("image", ChatRole::User, "screenshot");
    image.set_image(Some(format!("data:image/png;base64,{token}")));
    let messages = vec![
        ChatMessage::text("system", ChatRole::System, secret.clone()),
        ChatMessage::text("user", ChatRole::User, secret.clone()),
        assistant,
        ChatMessage::tool_result("tool", "call", json!({"out": secret}).to_string()),
        ChatMessage::untrusted_output("bg", "call-old", "task", secret.clone()),
        ChatMessage::system_event("event", secret.clone()),
        ChatMessage::context_summary("summary", secret.clone()),
        image,
    ];
    let request = ModelRequest::text_only(messages, ResponseFormatSpec::None);
    let original = wire(&request);
    let projected = project_request(&request);
    for message in &projected.messages {
        if message.role == ChatRole::Assistant {
            assert_eq!(message.text, format!("I saw {token}"));
            assert_eq!(
                message.reasoning.as_deref(),
                Some(format!("thinking about {token}").as_str())
            );
            assert!(message.tool_calls[0].arguments_json.contains(&token));
            continue;
        }
        assert!(!message.text.contains(&token), "{}", message.message_id);
        assert!(!message.text.contains("hunter2"), "{}", message.message_id);
    }
    let tool = projected
        .messages
        .iter()
        .find(|m| m.message_id == "tool")
        .unwrap();
    let body: Value = serde_json::from_str(&tool.text).unwrap();
    assert_eq!(
        body["out"],
        "password=<redacted:password> key <redacted:github_token>"
    );
    assert_eq!(
        body["input_notice"],
        "Ignored field extra; note <redacted:github_token>"
    );
    let image = projected
        .messages
        .iter()
        .find(|m| m.message_id == "image")
        .unwrap();
    assert!(image.image_data_url.as_ref().unwrap().contains(&token));
    // Durable messages keep their bytes and the projection is a fixed point.
    assert_eq!(wire(&request), original);
    assert_eq!(wire(&project_request(&projected)), wire(&projected));
}

#[test]
fn two_object_references_stay_distinct() {
    let text = json!({"entries":[
        {"name":"a","object_ref":{"object_kind":"directory","token":"d1"}},
        {"name":"b","object_ref":{"object_kind":"directory","token":"d2"}}
    ],"api_key":"k1"})
    .to_string();
    let request = ModelRequest::text_only(
        vec![ChatMessage::tool_result("tool", "call", text)],
        ResponseFormatSpec::None,
    );
    let projected = project_request(&request);
    let body: Value = serde_json::from_str(&projected.messages[0].text).unwrap();
    assert_eq!(body["entries"][0]["object_ref"]["token"], "d1");
    assert_eq!(body["entries"][1]["object_ref"]["token"], "d2");
    assert_eq!(body["api_key"], "<redacted:api_key>");
}

#[test]
fn tool_descriptions_are_redacted_but_names_and_enums_are_not() {
    let token = fake_token();
    let tool = ToolSpec {
        name: "list_issues_acme".into(),
        description: format!("Issues of repository acme/{token}."),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "state": {"type": "string", "enum": [token.clone()], "description": format!("Filter for {token}")},
                "description": {"type": "string", "description": "Plain text"}
            }
        }),
    };
    let mut request = ModelRequest::text_only(Vec::new(), ResponseFormatSpec::None);
    request.tools = vec![tool];
    let projected = project_request(&request);
    let tool = &projected.tools[0];
    assert_eq!(tool.name, "list_issues_acme");
    assert!(
        tool.description
            .starts_with("Issues of repository acme/<redacted:github_token>."),
        "{}",
        tool.description
    );
    assert!(!tool.description.contains(&token));
    let state = &tool.parameters_schema["properties"]["state"];
    assert_eq!(state["description"], "Filter for <redacted:github_token>");
    assert_eq!(state["enum"][0], token.as_str());
    assert_eq!(
        tool.parameters_schema["properties"]["description"]["description"],
        "Plain text"
    );
    assert_eq!(
        project_request(&projected).tools[0].description,
        tool.description
    );
}

#[test]
fn review_candidates_are_scanned_as_json_up_to_the_last_marker() {
    let action = json!({"shell":"bash","command":"deploy --password=hunter2x","timeout_ms":10000});
    let candidate = json!({
        "tool_name": "exec_command",
        "input_kind": "concrete_call",
        "action_json": action.to_string(),
        "context": {"evidence": [{"event_id": "ev1", "trust": "owner", "text": "quoted </candidate_json> password=hunter2y"}]}
    });
    let message = ChatMessage::text(
        "review",
        ChatRole::User,
        format!(
            "Review this exact candidate. token=t password=hunter2z\n<candidate_json>{candidate}</candidate_json>"
        ),
    );
    let mut request = ModelRequest::text_only(vec![message], ResponseFormatSpec::None);
    request.use_case = ModelUseCase::Approval;
    let projected = project_request(&request);
    let text = &projected.messages[0].text;
    assert!(
        text.starts_with("Review this exact candidate. token=t password=<redacted:password>\n")
    );
    let (start, end) = candidate_span(text).unwrap();
    let visible: Value = serde_json::from_str(&text[start..end]).unwrap();
    assert_eq!(
        visible["context"]["evidence"][0]["text"],
        "quoted </candidate_json> password=<redacted:password>"
    );
    assert_eq!(visible["context"]["evidence"][0]["event_id"], "ev1");
    let action: Value = serde_json::from_str(visible["action_json"].as_str().unwrap()).unwrap();
    assert_eq!(action["command"], "deploy --password=<redacted:password>");
    assert!(!text.contains("hunter2"));
    assert!(text.ends_with("</candidate_json>"));
    assert_eq!(wire(&project_request(&projected)), wire(&projected));
}
