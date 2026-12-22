use super::*;
use crate::{
    chat::SentModelOutput,
    model_context::{
        ModelContextEntry, PinnedContextPolicy, tool_history::Delivery, ui_latest::tests::batch,
    },
    model_profile::WireProtocol,
    replay::SourceContextKey,
};
use serde_json::json;

fn fixture(n: usize) -> (PersistedAgentSession, ToolCall) {
    let mut session = crate::file_handles::tests::session();
    let policy = PinnedContextPolicy::new(
        SourceContextKey::derive(
            WireProtocol::OpenAiChatCompletions,
            "test",
            "model:1",
            "test",
        ),
        1,
        256000,
    )
    .unwrap();
    let mut entry = ModelContextEntry {
        policy_key: policy.key(),
        tools: Default::default(),
        floor_group_head_message_id: None,
        floor_after_group_head_message_id: None,
        checkpoint: None,
        last_used_session_version: 1,
    };
    for i in 1..=n {
        let id = format!("obs{i}");
        let mut pair = batch(
            &policy,
            &id,
            &format!("win{i}"),
            json!({"query":"Button"}),
            false,
        );
        let call = &mut pair[0].tool_calls[0];
        let mut args: Value = serde_json::from_str(&call.arguments_json).unwrap();
        session.ui_references.register(&args["root"], &id).unwrap();
        args.as_object_mut().unwrap().remove("root");
        args["root_id"] = json!(format!("w{i}"));
        call.arguments_json = args.to_string();
        pair[1].sent_model_output = Some(SentModelOutput::Identical);
        entry.tools.active.insert(
            id,
            Delivery {
                replay: Replay::Observation,
                lines: vec![],
            },
        );
        session.conversation.extend(pair);
    }
    session.model_context_state.entries.push(entry);
    (
        session,
        ToolCall {
            id: "next".into(),
            name: INSPECT_DESKTOP_UI.into(),
            arguments_json: "{}".into(),
        },
    )
}

fn target(window: Option<&str>) -> UiRetirementTarget {
    UiRetirementTarget {
        application: "owner".into(),
        window: window.map(str::to_owned),
    }
}

#[test]
fn candidates_resolve_frozen_short_refs_for_one_device_and_ignore_ended_instances() {
    let (mut session, call) = fixture(2);
    assert!(candidates(&session, "other", &call).is_empty());
    let checks = candidates(&session, "device", &call);
    assert_eq!(checks.len(), 3);
    for w in [None, Some("win1"), Some("win2")] {
        assert!(checks.contains(&target(w)));
    }
    let m = session.conversation.last_mut().unwrap();
    m.sent_model_output = None;
    m.ui_retirements = vec![target(Some("win1"))];
    assert_eq!(candidates(&session, "device", &call), [target(None)]);
    session.conversation.last_mut().unwrap().ui_retirements = vec![target(None)];
    assert!(candidates(&session, "device", &call).is_empty());
}

#[test]
fn bounded_candidates_rotate_without_repeating_the_shared_application() {
    let (mut session, call) = fixture(MAX_UI_RETIREMENT_CANDIDATES + 3);
    let checks = candidates(&session, "device", &call);
    assert_eq!(checks.len(), MAX_UI_RETIREMENT_CANDIDATES);
    assert_eq!(checks.iter().collect::<HashSet<_>>().len(), checks.len());
    session.model_context_state.entries[0]
        .tools
        .active
        .remove("obs1");
    let next = candidates(&session, "device", &call);
    let mut requested = call.clone();
    requested.arguments_json = json!({"root":{"token":"win18"}}).to_string();
    assert!(!next.contains(&target(Some("win18"))));
    assert!(candidates(&session, "device", &requested).contains(&target(Some("win18"))));
    assert_ne!(checks, next);
    assert!(!next.contains(&target(Some("win1"))));
}

#[test]
fn receipt_is_bound_to_the_exact_candidate_and_removed_before_publication() {
    let (session, _) = fixture(1);
    let original = &session.conversation.last().unwrap().text;
    let mut value = crate::ui_model_output::deserialize(original).unwrap();
    let window = target(Some("win1"));
    let OperationOutput::ReadContext(ReadContextOutput::DesktopUiInspect(ui)) = &mut value else {
        panic!()
    };
    ui.retirements = vec![window.clone()];
    for content in [
        serde_json::to_string(&value).unwrap(),
        crate::ui_model_output::serialize(&value).unwrap(),
    ] {
        let mut output = ToolRunOutput {
            content,
            ..Default::default()
        };
        assert!(extract(&mut output, &[target(None), target(Some("win2"))]).is_err());
        assert!(output.ui_retirements.is_empty());
        extract(&mut output, std::slice::from_ref(&window)).unwrap();
        assert_eq!(output.ui_retirements, std::slice::from_ref(&window));
        assert!(!output.content.contains("retirements"));
        assert!(!output.content.contains("win1\""));
        assert_eq!(
            crate::ui_model_output::deserialize(&output.content).unwrap(),
            crate::ui_model_output::deserialize(original).unwrap()
        );
    }
}

#[test]
fn focus_outside_an_empty_result_preserves_window_retirement() {
    let (mut session, call) = fixture(1);
    let msg = session.conversation.last_mut().unwrap();
    let mut raw: serde_json::Value = serde_json::from_str(&msg.text).unwrap();
    let ui = &mut raw["ReadContext"]["DesktopUiInspect"];
    let mut focus = ui["nodes"][0].clone();
    focus["focused"] = true.into();
    focus["is_protected"] = false.into();
    ui["focus_node"] = focus;
    ui["nodes"] = json!([]);
    msg.replace_identifiers(raw.to_string());
    let checks = candidates(&session, "device", &call);
    assert!(checks.contains(&target(Some("win1"))));
    assert!(checks.contains(&target(None)));
}
