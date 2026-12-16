//! Shared host regression fixture for a follow-up with three web reads.
use super::*;
use crate::{
    chat::ToolCall,
    dynamic_run::{
        AGENT_RUN_EVENT_SCHEMA_VERSION, AgentRunEvent, AgentRunEventKind, PermissionRequestGroup,
        PermissionRequestedEvent,
    },
    permission_tools::{REQUEST_CAPABILITY_GRANTS_TOOL_NAME, build_permission_request},
    session::{AwaitingPermission, PreRequested},
    web_research::WEB_FETCH_TOOL_NAME,
};

pub fn pause(session: &mut PersistedAgentSession, now: &str) -> Vec<PermissionRequestedEvent> {
    let registry = crate::ai_agent::ai_agent_provider_registry_ref();
    let mut calls = Vec::new();
    let mut events = Vec::new();
    for (order, host) in ["one.example.com", "two.example.com", "three.example.com"]
        .into_iter()
        .enumerate()
    {
        let id = format!("fetch-{order}");
        let input = serde_json::json!({"url": format!("https://{host}/docs")});
        let mut request = build_permission_request(
            &ToolCall {
                id: id.clone(),
                name: REQUEST_CAPABILITY_GRANTS_TOOL_NAME.into(),
                arguments_json: serde_json::json!({
                    "items": [{
                        "item_id": id,
                        "tool_name": WEB_FETCH_TOOL_NAME,
                        "exact_input": input,
                        "reason": "Compare public documentation"
                    }]
                })
                .to_string(),
            },
            registry,
            format!("review-{order}"),
            session.input_revision,
            now.into(),
        )
        .unwrap();
        request.group = Some(PermissionRequestGroup {
            group_id: "web-group".into(),
            order: order as u16,
            size: 3,
        });
        calls.push(
            ToolCall {
                id,
                name: WEB_FETCH_TOOL_NAME.into(),
                arguments_json: input.to_string(),
            }
            .to_ref(),
        );
        session.add_permission_request(request.clone()).unwrap();
        session.last_event_seq += 1;
        events.push(PermissionRequestedEvent {
            approval_mode_revision: None,
            event: AgentRunEvent {
                schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
                event_id: format!("requested-{order}"),
                run_id: session.conversation_id.clone(),
                event_seq: session.last_event_seq,
                input_revision: session.input_revision,
                kind: AgentRunEventKind::PermissionRequested,
                correlation_id: Some(request.request_id.clone()),
                source_envelope_ids: vec![],
                result_envelope_ids: vec![],
                created_at: now.into(),
            },
            request,
        });
    }
    session.conversation.push(ChatMessage::agent_tool_calls(
        "web-step",
        "Compare public documentation",
        calls,
    ));
    session.pause_for_permission(AwaitingPermission {
        tool_call_id: "fetch-0".into(),
        request_id: "review-0".into(),
        issuing_message_id: "web-step".into(),
        pending_call_ids: vec!["fetch-1".into(), "fetch-2".into()],
        group_id: Some("web-group".into()),
        pre_requested: (1..=2)
            .map(|i| PreRequested {
                call_id: format!("fetch-{i}"),
                request_id: format!("review-{i}"),
            })
            .collect(),
        ..Default::default()
    });
    events
}

pub fn assert_review(
    session: &PersistedAgentSession,
    candidates: &[ApprovalReviewCandidate],
    order: usize,
) {
    let [candidate] = candidates else {
        panic!("expected one candidate per web request")
    };
    candidate.validate().unwrap();
    assert_eq!(candidate.context.current_authority.len(), 3);
    let expected: Vec<_> = (order + 1..3)
        .map(|i| ApprovalSkippedCall {
            call_id: format!("fetch-{i}"),
            paused_for_request_id: format!("review-{order}"),
        })
        .collect();
    assert_eq!(candidate.context.skipped_calls, expected);
    let model = serde_json::to_value(ReviewModelView::from_candidate(candidate).unwrap()).unwrap();
    assert_eq!(model["context"]["skipped_call_count"], expected.len());
    let binding = ReviewContextBinding::from_candidate(candidate);
    let mut restored = candidate.clone();
    restored.context.skipped_calls.clear();
    binding.restore(&mut restored, session).unwrap();
    assert_eq!(
        candidate_sha256(&restored).unwrap(),
        candidate_sha256(candidate).unwrap()
    );
}
