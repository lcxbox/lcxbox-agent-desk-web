use super::*;
use crate::model_context::{
    ModelContextView, PinnedContextPolicy, replay_plan,
    tool_history::{Accepted, Replay},
};
use desk_agent_protocol::computer_use::TextLineRange;
use serde_json::Value;

fn append(
    session: &mut PersistedAgentSession,
    policy: &PinnedContextPolicy,
    path: &str,
    text: &str,
    first: usize,
    last: usize,
) -> String {
    if session.conversation.is_empty() {
        crate::file_model_input::tests::approve_directory(session, "root-grant");
    }
    let id = format!("capacity-{}", session.conversation.len());
    let mut history = read_receipt(
        session,
        id.clone(),
        path,
        text,
        first..=last,
        json!({"directory":"d1","relative_path":path,"start_line":first,"max_lines":last-first+1,"max_bytes":32768}),
    );
    let result = history.pop().unwrap();
    let mut call = history.pop().unwrap();
    call.message_id = format!("call-{id}");
    call.replay_disposition = Some(ReplayDisposition::NotRequired {
        source_context_key: policy.source_context_key.clone(),
    });
    if session.conversation.is_empty() {
        session.conversation.push(history.pop().unwrap());
    }
    let message = result.message_id.clone();
    session.conversation.extend([call, result]);
    session.observe_references().unwrap();
    message
}

fn assemble(
    session: &PersistedAgentSession,
    policy: &PinnedContextPolicy,
    view: &ModelContextView,
) -> ModelRequest {
    let mut template = ModelRequest::text_only(vec![], ResponseFormatSpec::None);
    template.result_locators = crate::result_model_ids::locators(&session.conversation);
    *crate::agent_loop::assemble_context_request(
        &template,
        view,
        session,
        session
            .model_context_state
            .checkpoint_for_key(&policy.key()),
        &session.ui_references,
        &Default::default(),
        0,
        policy.history_context_tokens(),
    )
    .unwrap()
    .request
}

fn accept(session: &mut PersistedAgentSession, policy: &PinnedContextPolicy) -> ModelRequest {
    let ContextBuildPlan::Ready(plan) = replay_plan(
        &session.conversation,
        &session.model_context_state,
        policy,
        session.version,
        Default::default(),
    )
    .unwrap() else {
        panic!()
    };
    let request = assemble(session, policy, &plan.view);
    session.model_context_state = plan.next_state;
    let sent = request
        .messages
        .iter()
        .map(|m| m.message_id.clone())
        .collect();
    let updates =
        Accepted::capture(&session.model_context_state, &policy.key(), &request, &sent).unwrap();
    updates
        .apply(&mut session.model_context_state, &mut session.ui_references)
        .unwrap();
    assert!(request.tools.is_empty());
    project_request(&request)
}

fn body(request: &ModelRequest, id: &str) -> Value {
    serde_json::from_str(
        &request
            .messages
            .iter()
            .find(|m| m.message_id == id)
            .unwrap()
            .text,
    )
    .unwrap()
}

fn model() -> RebuildingModel<'static> {
    RebuildingModel {
        recorder: None,
        requests: RefCell::new(vec![]),
        main_steps: Default::default(),
        preparation_calls: Default::default(),
        maximum: 65536,
        reject_summary_candidate: false,
        policy: None,
        action: None,
        during_summary: None,
    }
}

#[tokio::test]
async fn visible_full_base_survives_reload_but_not_eviction_or_compaction() {
    let model = model();
    let policy = model
        .context_policy(crate::model_capability::ModelRequirements::TEXT_ONLY)
        .await
        .unwrap();
    let mut session = crate::file_handles::tests::session();
    let text = (1..=200)
        .map(|n| format!("{n} 文件内容 {}\r\n", "x".repeat(65)))
        .collect::<String>();
    let text = text.trim_end();
    let base = append(&mut session, &policy, "a.txt", text, 11, 190);
    let first = body(&accept(&mut session, &policy), &base);
    assert!(first["content_utf8"].is_string());
    session.model_context_state =
        serde_json::from_slice(&serde_json::to_vec(&session.model_context_state).unwrap()).unwrap();
    let second = append(&mut session, &policy, "a.txt", text, 1, 200);
    let raw = session.conversation.clone();
    let projected = accept(&mut session, &policy);
    assert_eq!(session.conversation, raw);
    assert_eq!(first, body(&projected, &base));
    let delta = body(&projected, &second);
    assert_eq!(
        delta["same_as_previous_content_utf8"]["lines"],
        json!([11, 190])
    );
    assert!(delta.get("content_utf8").is_none());
    let segments = &delta["segments"];
    assert_eq!(segments[0]["lines"], json!([1, 10]));
    assert_eq!(segments[1]["lines"], json!([191, 200]));
    assert_eq!(
        format!(
            "{}{}{}",
            segments[0]["text"].as_str().unwrap(),
            first["content_utf8"].as_str().unwrap(),
            segments[1]["text"].as_str().unwrap()
        ),
        text
    );
    let history = session.model_context_state.tools(&policy.key()).unwrap();
    assert!(!history.needs_history());
    assert_eq!(
        history.active[&second].lines,
        vec![
            TextLineRange {
                start_line: 1,
                end_line: 10
            },
            TextLineRange {
                start_line: 191,
                end_line: 200
            }
        ]
    );
    let third = append(&mut session, &policy, "a.txt", text, 15, 160);
    let all = accept(&mut session, &policy);
    assert_eq!(body(&all, &second), delta);
    assert_eq!(
        body(&all, &third)["same_as_previous_content_utf8"]["lines"],
        json!([15, 160])
    );
    assert!(
        session
            .model_context_state
            .tools(&policy.key())
            .unwrap()
            .active[&third]
            .lines
            .is_empty()
    );
    let ContextBuildPlan::Ready(mut plan) = replay_plan(
        &session.conversation,
        &session.model_context_state,
        &policy,
        session.version,
        Default::default(),
    )
    .unwrap() else {
        panic!()
    };
    for mode in [Replay::Receipt, Replay::Prefix(500)] {
        plan.view.tools.active.get_mut(&base).unwrap().replay = mode;
        let restored = project_request(&assemble(&session, &policy, &plan.view));
        assert_eq!(body(&restored, &second)["content_utf8"], text);
        assert!(body(&restored, &third)["content_utf8"].is_string());
    }
    for generation in 1..=2 {
        let limited = policy.clone().with_request_overhead_tokens(40000).unwrap();
        let ContextBuildPlan::NeedsCompression(plan) = plan_model_context(
            &session.conversation,
            &session.model_context_state,
            &limited,
            session.version,
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(plan.generation, generation);
        let summary = json!({"goals":[{"text":"Complete file review","source_message_ids":[plan.covered_through_message_id]}]});
        let provenance = CompressorProvenanceV1::for_call(
            &limited,
            1,
            format!("{generation:064x}"),
            "2026-12-20T00:00:00Z",
            "test",
        );
        let validated =
            parse_validated_context_summary_diagnosed(&summary.to_string(), &plan, provenance)
                .unwrap();
        let (mut state, _, _) = apply_validated_checkpoint(
            &plan,
            validated,
            &session.conversation,
            &session.model_context_state,
            session.version,
        )
        .unwrap();
        state.entries[0].tools = session
            .model_context_state
            .tools(&policy.key())
            .unwrap()
            .checkpoint(
                &session.conversation,
                &plan.covered_through_message_id,
                &session.ui_references,
            );
        assert!(!state.entries[0].tools.files.is_empty());
        session.model_context_state = state;
        let after = append(&mut session, &policy, "a.txt", text, 1, 200);
        assert_eq!(
            body(&accept(&mut session, &policy), &after)["content_utf8"],
            text
        );
        let repeat = append(&mut session, &policy, "a.txt", text, 1, 200);
        assert!(
            body(&accept(&mut session, &policy), &repeat)["same_as_previous_content_utf8"]
                .is_object()
        );
    }
}

#[tokio::test]
async fn no_history_tool_or_quota_required_to_fit() {
    let mut model = model();
    model.maximum = 48_000;
    let policy = model
        .context_policy(crate::model_capability::ModelRequirements::TEXT_ONLY)
        .await
        .unwrap();
    let mut session = crate::file_handles::tests::session();
    let text = "阅".repeat(10_000);
    let base = append(&mut session, &policy, "a.txt", &text, 1, 1);
    accept(&mut session, &policy);
    let second = append(&mut session, &policy, "a.txt", &text, 1, 1);
    let mut template = ModelRequest::text_only(
        vec![ChatMessage::public_system("sys", "s".repeat(19_500 * 4))],
        ResponseFormatSpec::None,
    );
    template.result_locators = crate::result_model_ids::locators(&session.conversation);
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: String::new(),
    };
    let store = MemSession::default();
    let dependencies = deps(&store, &model, &tools, &[], &|| {
        "2026-06-20T00:00:01Z".into()
    });
    let Some(ContextBuildPlan::Ready(ready)) = crate::agent_loop::pressure::try_fit(
        &dependencies,
        &session,
        &session.model_context_state,
        &policy,
        &template,
        &session.context_protection_set(),
        &Default::default(),
        Some(0),
    )
    .unwrap() else {
        panic!()
    };
    let mut request = crate::agent_loop::assemble_context_request(
        &template,
        &ready.view,
        &session,
        None,
        &session.ui_references,
        &Default::default(),
        0,
        policy.history_context_tokens(),
    )
    .unwrap()
    .request;
    let projected = project_request(&request);
    assert_eq!(body(&projected, &base)["content_utf8"], text);
    assert!(body(&projected, &second)["same_as_previous_content_utf8"].is_object());
    assert!(projected.tools.is_empty());
    let reduced = model.prepare_request(&request).unwrap().unwrap();
    reduced.require_fit().unwrap();
    for loc in &mut request.result_locators {
        loc.replay = Replay::Full;
    }
    let full = model.prepare_request(&request).unwrap().unwrap();
    assert!(full.require_fit().is_err());
    eprintln!(
        "file overlap full={} reduced={}",
        full.estimated_input_tokens, reduced.estimated_input_tokens
    );
}

#[tokio::test]
async fn incompatible_sources_and_unprofitable_or_unaccepted_reads_stay_full() {
    let policy = model()
        .context_policy(crate::model_capability::ModelRequirements::TEXT_ONLY)
        .await
        .unwrap();
    let text = "unchanged visible line\n".repeat(200);
    let changed = format!(
        "{}unchanged visible last\n",
        "unchanged visible line\n".repeat(199)
    );
    for (path, contents, first, last, accepted) in [
        ("b.txt", &text, 1, 100, true),
        ("a.txt", &changed, 1, 100, true),
        ("a.txt", &text, 101, 200, true),
        ("a.txt", &text, 100, 100, true),
        ("a.txt", &text, 1, 100, false),
    ] {
        let mut session = crate::file_handles::tests::session();
        append(&mut session, &policy, "a.txt", &text, 1, 100);
        if accepted {
            accept(&mut session, &policy);
        }
        let second = append(&mut session, &policy, path, contents, first, last);
        let shown = accept(&mut session, &policy);
        let result = body(&shown, &second);
        assert_eq!(
            result["content_utf8"],
            "unchanged visible line\n".repeat(last - first + 1)
        );
        assert_eq!(
            session
                .model_context_state
                .tools(&policy.key())
                .unwrap()
                .active[&second]
                .replay,
            Replay::Full
        );
    }
}

#[test]
fn references_require_visible_equal_lines_and_never_disclose_secrets() {
    let mut request = crate::result_model_ids::test_fixtures::overlapping_reads();
    let secret = "observed line 156";
    request.known_secrets = std::sync::Arc::new(crate::redaction::KnownSecrets::new([(
        "abcdefghijklmnop".into(),
        secret.into(),
    )]));
    let visible = project_request(&request);
    let delta = body(&visible, "receipt-two");
    assert!(delta["same_as_previous_content_utf8"].is_object());
    assert!(
        delta["segments"][0]["text"]
            .as_str()
            .unwrap()
            .contains("<secret:abcdefghijklmnop>")
    );
    assert!(!delta.to_string().contains(secret));
    // Redacting a multi-line value changes the coordinate system.
    let mut multiline = request.clone();
    multiline.known_secrets = std::sync::Arc::new(crate::redaction::KnownSecrets::new([(
        "abcdefghijklmnop".into(),
        "observed line 80\nobserved line 81".into(),
    )]));
    let protected = body(&project_request(&multiline), "receipt-two");
    let text = protected["content_utf8"].as_str().unwrap();
    assert!(!text.contains("observed line 80"));
    assert!(text.contains("<secret:abcdefghijklmnop>"));
    assert!(protected.get("same_as_previous_content_utf8").is_none());
    let mut changed = request.clone();
    let m = changed.messages.last_mut().unwrap();
    m.text = m.text.replace("observed line 80", "modified line 80");
    let full = body(&project_request(&changed), "receipt-two");
    assert!(
        full["content_utf8"]
            .as_str()
            .unwrap()
            .contains("modified line 80")
    );
    assert!(!full.to_string().contains(secret));
    request.messages.retain(|m| m.message_id != "receipt-one");
    assert!(body(&project_request(&request), "receipt-two")["content_utf8"].is_string());
}

#[test]
fn truncated_or_unaligned_output_does_not_supply_a_reference() {
    for (key, value) in [
        ("truncated", json!(true)),
        ("next_start_byte", json!(800)),
        ("content_utf8", json!("")),
        ("start_line", json!(0)),
    ] {
        let mut request = crate::result_model_ids::test_fixtures::overlapping_reads();
        let base = &mut request.messages[2];
        let mut raw: Value = serde_json::from_str(&base.text).unwrap();
        raw["ReadContext"]["FileContentRead"][key] = value;
        base.text = raw.to_string();
        let second = body(&project_request(&request), "receipt-two");
        assert!(second["content_utf8"].is_string(), "{key}");
    }
}
