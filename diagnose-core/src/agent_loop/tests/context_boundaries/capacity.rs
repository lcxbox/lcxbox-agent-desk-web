//! Local replay using the real planner, evidence labels and model projection.
use super::*;
use crate::model_context::{
    CompressorProvenanceV1, ContextBuildPlan, ModelContextState, apply_validated_checkpoint,
    parse_validated_context_summary_diagnosed, plan_model_context,
};
use crate::result_model_ids::test_fixtures::read_receipt;
use crate::ui_model_ids::project_request;
use serde_json::json;

#[derive(Debug, Default)]
struct Traffic {
    original: usize,
    first: usize,
    repeated: usize,
    compressions: usize,
    sent: std::collections::HashSet<String>,
    sizes: Vec<usize>,
}

fn batch(
    session: &mut PersistedAgentSession,
    step: usize,
    count: usize,
    bytes: usize,
    source: &SourceContextKey,
) {
    if step == 0 {
        crate::file_model_input::tests::approve_directory(session, "root-grant");
    }
    let mut assistant = None::<ChatMessage>;
    let mut results = Vec::new();
    for item in 0..count {
        let id = format!("capacity-{step}-{item}");
        let marker = format!("unique-{step}-{item}-");
        let mut content = marker.clone() + &"x".repeat(bytes - marker.len() - 1) + "\n";
        if count > 1 {
            for i in (255..bytes).step_by(256) {
                content.replace_range(i..=i, "\n");
            }
        }
        let path = format!("{id}.log");
        let lines = content.lines().count();
        let mut args = json!({"directory":"d1","relative_path":path,"start_line":1});
        if count == 1 {
            args["max_lines"] = 1.into();
        }
        let mut history = read_receipt(session, id, &path, &content, 1..=lines, args);
        results.push(history.pop().unwrap());
        let mut proposal = history.pop().unwrap();
        if let Some(first) = &mut assistant {
            first.tool_calls.append(&mut proposal.tool_calls);
        } else {
            proposal.message_id = format!("batch-{step}");
            proposal.replay_disposition = Some(ReplayDisposition::NotRequired {
                source_context_key: source.clone(),
            });
            assistant = Some(proposal);
        }
        if session.conversation.is_empty() {
            session.conversation.push(history.pop().unwrap());
        }
    }
    session.conversation.push(assistant.unwrap());
    session.conversation.extend(results);
    session.observe_references().unwrap();
    assert!(
        session
            .ui_references
            .file_alias_for_message(&format!("receipt-capacity-{step}-0"), None)
            .is_some()
    );
}

fn capacity_model(maximum: usize) -> RebuildingModel<'static> {
    RebuildingModel {
        recorder: None,
        requests: RefCell::new(vec![]),
        main_steps: Default::default(),
        preparation_calls: Default::default(),
        maximum,
        reject_summary_candidate: false,
        policy: None,
        action: None,
        during_summary: None,
    }
}

async fn replay(maximum: usize, overhead: usize, batches: &[(usize, usize)]) -> Traffic {
    let model = capacity_model(maximum);
    let policy = model
        .context_policy(crate::model_capability::ModelRequirements::TEXT_ONLY)
        .await
        .unwrap()
        .with_request_overhead_tokens(overhead)
        .unwrap();
    let mut session = crate::file_handles::tests::session();
    let mut traffic = Traffic::default();
    let mut state = ModelContextState::default();
    for (step, &(count, bytes)) in batches.iter().enumerate() {
        batch(&mut session, step, count, bytes, &policy.source_context_key);
        let version = step as i64 + 1;
        let view = match plan_model_context(&session.conversation, &state, &policy, version)
            .unwrap()
        {
            ContextBuildPlan::Ready(ready) => {
                state = ready.next_state;
                ready.view
            }
            ContextBuildPlan::NeedsCompression(plan) => {
                traffic.compressions += 1;
                let id = &plan.covered_through_message_id;
                let summary =
                    json!({"goals":[{"text":"Complete file review","source_message_ids":[id]}]});
                let provenance = CompressorProvenanceV1::for_call(
                    &policy,
                    1,
                    format!("{step:064x}"),
                    "2026-12-20T00:00:00Z",
                    "test",
                );
                let validated = parse_validated_context_summary_diagnosed(
                    &summary.to_string(),
                    &plan,
                    provenance,
                )
                .unwrap();
                let (next, view, _) = apply_validated_checkpoint(
                    &plan,
                    validated,
                    &session.conversation,
                    &state,
                    version,
                )
                .unwrap();
                state = next;
                view
            }
            ContextBuildPlan::NeedsFloorReconciliation(_) => {
                panic!("unexpected loss of authorization")
            }
        };
        let mut messages = vec![ChatMessage::public_system(
            "sys",
            "s".repeat(overhead.saturating_sub(512) * 4),
        )];
        messages.extend(view.messages);
        let mut request = ModelRequest::text_only(messages, ResponseFormatSpec::None);
        request.ui_references = Some(session.ui_references.clone());
        let prepared = model.prepare_request(&request).unwrap().unwrap();
        traffic.sizes.push(prepared.estimated_input_tokens);
        prepared.require_fit().unwrap();
        request.preparation = Some(Box::new(prepared));
        ModelRequestPreparation::verify_send(&model.body(&request), &request, maximum).unwrap();
        let visible = project_request(&request);
        for m in visible.messages.iter().filter(|m| m.role == ChatRole::Tool) {
            if traffic.sent.insert(m.message_id.clone()) {
                traffic.first += m.text.len();
                traffic.original += session
                    .conversation
                    .iter()
                    .find(|r| r.message_id == m.message_id)
                    .unwrap()
                    .text
                    .len();
            } else {
                traffic.repeated += m.text.len();
            }
        }
    }
    eprintln!(
        "capacity maximum={maximum} original={} first={} repeated={} summaries={} requests={:?}",
        traffic.original, traffic.first, traffic.repeated, traffic.compressions, traffic.sizes
    );
    traffic
}

#[tokio::test]
async fn file_capacity_replay() {
    let small = replay(20480, 1024, &[(1, 256)]).await;
    assert_eq!(
        (small.sent.len(), small.repeated, small.compressions),
        (1, 0, 0)
    );
    let old = replay(20480, 1024, &[(1, 13200); 12]).await;
    assert!(old.compressions >= 2 && old.repeated > old.first);
    let burst = replay(80000, 17500, &[(1, 32000), (1, 32000), (4, 32000)]).await;
    assert_eq!(burst.compressions, 1);
    assert_eq!(burst.sent.len(), 2);
}

#[tokio::test]
async fn accepted_views_reduce_pressure_and_remain_retrievable() {
    optimized(20480, 1024, &[(1, 13200); 12], false).await;
    optimized(80000, 17500, &[(1, 32000), (1, 32000), (4, 32000)], true).await;
}

async fn optimized(maximum: usize, overhead: usize, batches: &[(usize, usize)], partial: bool) {
    use crate::conversation_history::{
        HistoryLoadContext, conversation_history_tool_registry, exact,
    };
    use crate::model_context::tool_history::{Accepted, Replay};
    let model = capacity_model(maximum);
    let policy = model
        .context_policy(crate::model_capability::ModelRequirements::TEXT_ONLY)
        .await
        .unwrap()
        .with_request_overhead_tokens(overhead)
        .unwrap();
    let mut session = crate::file_handles::tests::session();
    let store = MemSession::default();
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: String::new(),
    };
    let reg = conversation_history_tool_registry();
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let dependencies = deps(&store, &model, &tools, &reg, &clock);
    let mut traffic = Traffic::default();
    for (step, &(count, bytes)) in batches.iter().enumerate() {
        batch(&mut session, step, count, bytes, &policy.source_context_key);
        let before = session.conversation.clone();
        let mut template = ModelRequest::text_only(
            vec![ChatMessage::public_system(
                "sys",
                "s".repeat(overhead.saturating_sub(512) * 4),
            )],
            ResponseFormatSpec::None,
        );
        template.ui_references = Some(session.ui_references.clone());
        template.result_locators = crate::result_model_ids::locators(&session.conversation);
        let state = &session.model_context_state;
        let protection = session.context_protection_set();
        let result = crate::agent_loop::pressure::try_fit(
            &dependencies,
            &session,
            state,
            &policy,
            &template,
            &protection,
            &Default::default(),
            Some(dependencies.max_same_tool_per_turn),
        )
        .unwrap();
        let Some(ContextBuildPlan::Ready(ready)) = result else {
            panic!(
                "unnecessary summary at step {step}, active {:?}, protected {protection:?}",
                state.tools(&policy.key())
            )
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
        if ready.view.tools.needs_history() {
            request.tools.push(
                reg.iter()
                    .find(|t| {
                        t.name() == crate::conversation_history::LOAD_CONVERSATION_HISTORY_TOOL_NAME
                    })
                    .unwrap()
                    .spec
                    .clone(),
            );
        }
        let prepared = model.prepare_request(&request).unwrap().unwrap();
        prepared.require_fit().unwrap();
        traffic.sizes.push(prepared.estimated_input_tokens);
        request.preparation = Some(Box::new(prepared));
        ModelRequestPreparation::verify_send(&model.body(&request), &request, maximum).unwrap();
        let visible = project_request(&request);
        for m in visible.messages.iter().filter(|m| m.role == ChatRole::Tool) {
            if traffic.sent.insert(m.message_id.clone()) {
                traffic.first += m.text.len();
            } else {
                traffic.repeated += m.text.len();
            }
        }
        assert_eq!(before, session.conversation);
        session.model_context_state = ready.next_state;
        let ids = request
            .messages
            .iter()
            .map(|m| m.message_id.clone())
            .collect();
        let acceptance =
            Accepted::capture(&session.model_context_state, &policy.key(), &request, &ids).unwrap();
        acceptance
            .apply(&mut session.model_context_state, &mut session.ui_references)
            .unwrap();
    }
    eprintln!(
        "optimized capacity maximum={maximum} first={} repeated={} requests={:?}",
        traffic.first, traffic.repeated, traffic.sizes
    );
    assert_eq!(
        traffic.sent.len(),
        batches.iter().map(|x| x.0).sum::<usize>()
    );
    let history = session.model_context_state.tools(&policy.key()).unwrap();
    let (id, _) = history
        .active
        .iter()
        .find(|(_, d)| {
            if partial {
                matches!(d.replay, Replay::Prefix(_))
            } else {
                d.replay == Replay::Receipt
            }
        })
        .unwrap();
    let locators = crate::result_model_ids::locators(&session.conversation);
    let rules = crate::redaction::custom::installed();
    let known = crate::redaction::KnownSecrets::default();
    let ctx = HistoryLoadContext {
        ui_references: Some(&session.ui_references),
        result_locators: &locators,
        custom_redaction: Some(&rules),
        known_secrets: Some(&known),
        ..Default::default()
    };
    let mut call = ToolCall {
        id: "recall".into(),
        name: "load_conversation_history".into(),
        arguments_json: json!({"result_message_id":id,"field":"body","max_bytes":128}).to_string(),
    };
    let read = |call: &ToolCall| {
        exact::load(
            call,
            &session.conversation,
            None,
            None,
            &ctx,
            history,
            "session",
        )
    };
    let page = read(&call).unwrap();
    let first: serde_json::Value = serde_json::from_str(&page.content).unwrap();
    assert_eq!(first["has_more"], true);
    assert!(
        first["text_fragment"]
            .as_str()
            .unwrap()
            .starts_with("unique-")
    );
    call.arguments_json =
        json!({"result_message_id":id,"field":"body","cursor":first["cursor"]}).to_string();
    assert!(read(&call).unwrap().content.contains("xxxxxxxxx"));
    assert!(
        exact::load(
            &call,
            &session.conversation,
            None,
            None,
            &ctx,
            history,
            "different session"
        )
        .is_err()
    );
    assert!(
        exact::load(
            &call,
            &session.conversation,
            None,
            None,
            &ctx,
            &Default::default(),
            "session"
        )
        .is_err()
    );
    call.arguments_json=json!({"result_message_id":id,"field":"body","query":"^UNIQUE","case_sensitive":false,"max_bytes":100}).to_string();
    assert!(read(&call).unwrap().content.contains("1:unique-"));
    let checkpoint = history.checkpoint(
        &session.conversation,
        &session.conversation.last().unwrap().message_id,
        &session.ui_references,
    );
    assert!(checkpoint.active.is_empty());
    assert!(!checkpoint.files.is_empty());
    let through = &session.conversation.last().unwrap().message_id;
    let mut state = checkpoint.clone();
    // Six summary boundaries with an intervening store/reload must not
    // erase a previously covered source or mark a prefix as fully read.
    for _ in 1..6 {
        state = serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
        state = state.checkpoint(&session.conversation, through, &session.ui_references);
        assert_eq!(state.files, checkpoint.files);
        assert!(serde_json::to_vec(&state.files).unwrap().len() <= 16_384);
    }
    let source = state
        .files
        .iter()
        .flatten()
        .find(|s| s.message == *id)
        .unwrap();
    assert_eq!(source.shown.len(), 1);
    assert_eq!(source.shown[0].start_line, 1);
    if partial {
        assert!((2..125).contains(&source.shown[0].end_line));
    } else {
        assert_eq!(source.shown[0].end_line, 1);
    }
    let mut refs = session.ui_references.clone();
    refs.register_message_ids(state.aliases()).unwrap();
    let checkpoint_ctx = HistoryLoadContext {
        ui_references: Some(&refs),
        ..ctx
    };
    let recall = |call: &ToolCall| {
        exact::load(
            call,
            &session.conversation,
            None,
            Some(through),
            &checkpoint_ctx,
            &state,
            "session",
        )
        .unwrap()
        .content
    };
    assert!(recall(&call).contains("1:unique-"));
    call.arguments_json = json!({"file_index":true}).to_string();
    let result: serde_json::Value = serde_json::from_str(&recall(&call)).unwrap();
    let index: serde_json::Value =
        serde_json::from_str(result["text_fragment"].as_str().unwrap()).unwrap();
    assert_eq!(index["files"].as_array().unwrap().len(), traffic.sent.len());
    assert!(index["files"].as_array().unwrap().iter().all(|f| {
        f["historical_group"].as_u64().is_some()
            && f["shown_lines"]
                .as_array()
                .is_some_and(|rows| rows.len() == 1)
    }));
    assert!(!result.to_string().contains("unique-"));
}

mod result_overlap;

#[tokio::test]
async fn ui_latest_fits_fifty_observations_without_a_checkpoint_or_early_commit() {
    for maximum in [24576, 10240] {
        ui_fifty_observations(maximum, false).await;
        ui_fifty_observations(maximum, true).await;
    }
}

async fn ui_fifty_observations(maximum: usize, folded: bool) {
    use crate::agent_loop::{
        assemble_context_request,
        pressure::{sync_projection, try_fit},
    };
    use crate::conversation_history::{
        LOAD_CONVERSATION_HISTORY_TOOL_NAME, conversation_history_tool_registry,
    };
    use crate::model_context::{
        tool_history::{Accepted, Replay},
        ui_latest::tests::{batch, folded_batch},
    };

    let overhead = 1024;
    let model = capacity_model(maximum);
    let policy = model
        .context_policy(crate::model_capability::ModelRequirements::TEXT_ONLY)
        .await
        .unwrap()
        .with_request_overhead_tokens(overhead)
        .unwrap();
    let mut session = crate::file_handles::tests::session();
    let store = MemSession::default();
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: String::new(),
    };
    let reg = conversation_history_tool_registry();
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let dependencies = deps(&store, &model, &tools, &reg, &clock);

    for step in 1..=50 {
        let id = format!("receipt-capacity-ui-{step}");
        session.conversation.extend(if folded {
            folded_batch(&policy, &id, 6 + step % 9, 100 + u32::from(step), 8)
        } else {
            batch(&policy, &id, "main", json!({"query":"Save"}), false)
        });
        if step < 50 {
            session.conversation.last_mut().unwrap().sent_model_output =
                Some(crate::chat::SentModelOutput::Identical);
        }
    }
    session.observe_references().unwrap();
    let mut template = ModelRequest::text_only(
        vec![ChatMessage::public_system("sys", "test")],
        ResponseFormatSpec::None,
    );
    template.ui_references = Some(session.ui_references.clone());
    template.result_locators = crate::result_model_ids::locators(&session.conversation);
    let ContextBuildPlan::Ready(initial) = crate::model_context::replay_plan(
        &session.conversation,
        &session.model_context_state,
        &policy,
        1,
        Default::default(),
    )
    .unwrap() else {
        panic!()
    };
    session.model_context_state = initial.next_state;
    let active = &mut session.model_context_state.entries[0].tools.active;
    for step in 1..50 {
        active.insert(format!("receipt-capacity-ui-{step}"), Default::default());
    }
    let state = &session.model_context_state;
    let before = state.clone();
    let assess = |calls| {
        try_fit(
            &dependencies,
            &session,
            state,
            &policy,
            &template,
            &session.context_protection_set(),
            &Default::default(),
            calls,
        )
        .unwrap()
    };
    // The compact full view now fits the original budget even without history.
    if maximum == 24576 {
        assert!(matches!(assess(None), Some(ContextBuildPlan::Ready(_))));
        assert!(matches!(assess(Some(0)), Some(ContextBuildPlan::Ready(_))));
    } else {
        // With a tighter budget, tool restrictions or quota block the full view.
        assert!(assess(None).is_none());
        assert!(assess(Some(0)).is_none());
    }
    let Some(ContextBuildPlan::Ready(ready)) = assess(Some(1)) else {
        panic!("expected active UI replacement before compression")
    };
    let mut request = assemble_context_request(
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
    sync_projection(&mut request, &reg, &ready.view, true);
    assert_eq!(
        request
            .tools
            .iter()
            .filter(|s| s.name == LOAD_CONVERSATION_HISTORY_TOOL_NAME)
            .count(),
        1
    );
    let prepared = model.prepare_request(&request).unwrap().unwrap();
    prepared.require_fit().unwrap();
    let sent = prepared.source_message_ids.iter().cloned().collect();
    request.preparation = Some(Box::new(prepared));
    ModelRequestPreparation::verify_send(&model.body(&request), &request, maximum).unwrap();
    let shown = project_request(&request);
    let results = shown
        .messages
        .iter()
        .filter(|m| m.role == ChatRole::Tool)
        .map(|m| m.text.as_str())
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 50);
    for old in &results[..49] {
        let receipt: serde_json::Value = serde_json::from_str(old).unwrap();
        assert_eq!(receipt["reason"], "superseded");
        assert!(receipt["result_message_id"].is_string());
    }
    assert!(results[49].contains("UI msg"));
    assert!(results[49].contains(" n=8 cut=0"));
    assert_eq!(results[49].matches(" protected").count(), 8);
    if folded {
        assert_eq!(results[49].matches(" collapsed=").count(), 3);
    }
    assert!(!results[49].contains("native-opaque-"));
    assert_eq!(session.model_context_state, before);
    session.model_context_state = ready.next_state;
    let acceptance =
        Accepted::capture(&session.model_context_state, &policy.key(), &request, &sent).unwrap();
    acceptance
        .apply(&mut session.model_context_state, &mut session.ui_references)
        .unwrap();
    let entry = &session.model_context_state.entries[0];
    assert!(entry.checkpoint.is_none());
    assert_eq!(
        entry
            .tools
            .active
            .values()
            .filter(|v| matches!(v.replay, Replay::UiReceipt(_)))
            .count(),
        49
    );
    assert_eq!(
        entry.tools.active["receipt-capacity-ui-50"].replay,
        Replay::Observation
    );
}

#[tokio::test]
async fn changed_queries_compare_tree_and_request_bytes_per_model_call() {
    use crate::agent_loop::{
        assemble_context_request,
        pressure::{sync_projection, try_fit},
    };
    use crate::conversation_history::conversation_history_tool_registry;
    use crate::model_context::ui_latest::tests::batch;

    // Synthetic trace with 25 inspections across 22 model calls on one window.
    // Compare the same delivered prefix with and without a history lookup quota.
    let maximum = 128000;
    let policy = capacity_model(maximum)
        .context_policy(crate::model_capability::ModelRequirements::TEXT_ONLY)
        .await
        .unwrap()
        .with_request_overhead_tokens(4096)
        .unwrap();
    let mut session = crate::file_handles::tests::session();
    let store = MemSession::default();
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: String::new(),
    };
    let reg = conversation_history_tool_registry();
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let mut totals = [[0usize; 2]; 2];
    let mut raw = 0;
    for step in 1..=22 {
        // The preparation loop guard belongs to one model call.
        let model = capacity_model(maximum);
        let dependencies = deps(&store, &model, &tools, &reg, &clock);
        let start = session.conversation.len();
        let count = if matches!(step, 4 | 9 | 22) { 2 } else { 1 };
        for item in 0..count {
            let id = format!("receipt-capacity-query-{step}-{item}");
            let mut messages = batch(&policy, &id, "main", json!({"query":id}), true);
            raw += messages[1].text.len();
            if item > 0 {
                session.conversation[start]
                    .tool_calls
                    .append(&mut messages.remove(0).tool_calls);
            }
            session.conversation.extend(messages);
        }
        session.observe_references().unwrap();
        let mut template = ModelRequest::text_only(
            vec![ChatMessage::public_system("sys", "test")],
            ResponseFormatSpec::None,
        );
        template.ui_references = Some(session.ui_references.clone());
        template.result_locators = crate::result_model_ids::locators(&session.conversation);
        let ContextBuildPlan::Ready(initial) = crate::model_context::replay_plan(
            &session.conversation,
            &session.model_context_state,
            &policy,
            1,
            Default::default(),
        )
        .unwrap() else {
            panic!()
        };
        session.model_context_state = initial.next_state;
        let active = &mut session.model_context_state.entries[0].tools.active;
        for m in session.conversation[..start]
            .iter()
            .filter(|m| m.role == ChatRole::Tool)
        {
            active.insert(m.message_id.clone(), Default::default());
        }
        let measure = |quota| {
            let Some(ContextBuildPlan::Ready(ready)) = try_fit(
                &dependencies,
                &session,
                &session.model_context_state,
                &policy,
                &template,
                &session.context_protection_set(),
                &Default::default(),
                Some(quota),
            )
            .unwrap() else {
                panic!()
            };
            let mut request = assemble_context_request(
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
            sync_projection(&mut request, &reg, &ready.view, true);
            let prepared = model.prepare_request(&request).unwrap().unwrap();
            prepared.require_fit().unwrap();
            let size = prepared.estimated_input_tokens;
            request.preparation = Some(Box::new(prepared));
            ModelRequestPreparation::verify_send(&model.body(&request), &request, maximum).unwrap();
            let projected = project_request(&request);
            let results = projected
                .messages
                .iter()
                .filter(|m| m.role == ChatRole::Tool)
                .collect::<Vec<_>>();
            let visible = results
                .iter()
                .filter(|m| m.text.contains("Button "))
                .count();
            let usage = [results.iter().map(|m| m.text.len()).sum::<usize>(), size];
            assert!(
                results
                    .iter()
                    .rev()
                    .take(count)
                    .all(|m| m.text.contains(&format!("Button {}", m.message_id)))
            );
            if quota == 0 {
                assert_eq!(visible, results.len());
            } else if step == 22 {
                assert_eq!((results.len(), visible), (25, 2));
                assert!(
                    results[..23]
                        .iter()
                        .all(|m| m.text.contains("root_requeried"))
                );
            }
            usage
        };
        let pair = [measure(0), measure(1)];
        eprintln!("UI batch {step}: [tool text, request] bytes full vs root {pair:?}");
        assert!(pair[1][1] <= pair[0][1]);
        for (total, usage) in totals.iter_mut().zip(pair) {
            total[0] += usage[0];
            total[1] += usage[1];
        }
        for m in &mut session.conversation[start + 1..] {
            m.sent_model_output = Some(crate::chat::SentModelOutput::Identical);
        }
    }
    eprintln!("UI raw={raw} cumulative [tool text, request] full vs root {totals:?}");
    assert!(totals[1][0] < totals[0][0] && totals[1][1] < totals[0][1]);
}

#[tokio::test]
async fn overview_receipt_must_pay_for_enabling_recall_on_the_wire() {
    for truncated in [true, false] {
        check_ui_recall_cost(truncated).await;
    }
}

async fn check_ui_recall_cost(truncated: bool) {
    use crate::conversation_history::conversation_history_tool_registry;
    use crate::model_context::{tool_history::Replay, ui_latest::tests::batch};
    let maximum = 256000;
    let overhead = 1024;
    let model = capacity_model(maximum);
    let policy = model
        .context_policy(crate::model_capability::ModelRequirements::TEXT_ONLY)
        .await
        .unwrap()
        .with_request_overhead_tokens(overhead)
        .unwrap();
    let mut session = crate::file_handles::tests::session();
    let store = MemSession::default();
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: String::new(),
    };
    let reg = conversation_history_tool_registry();
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let dependencies = deps(&store, &model, &tools, &reg, &clock);

    for step in 1..=2 {
        let id = format!("receipt-capacity-overview-{step}");
        session
            .conversation
            .extend(batch(&policy, &id, "main", json!({}), truncated));
        session.conversation.last_mut().unwrap().sent_model_output =
            Some(crate::chat::SentModelOutput::Identical);
    }
    session.observe_references().unwrap();
    let mut template = ModelRequest::text_only(
        vec![ChatMessage::public_system("sys", "test")],
        ResponseFormatSpec::None,
    );
    template.ui_references = Some(session.ui_references.clone());
    template.result_locators = crate::result_model_ids::locators(&session.conversation);
    let ContextBuildPlan::Ready(initial) = crate::model_context::replay_plan(
        &session.conversation,
        &session.model_context_state,
        &policy,
        1,
        Default::default(),
    )
    .unwrap() else {
        panic!()
    };
    session.model_context_state = initial.next_state;

    let old = "receipt-capacity-overview-1";
    let entry = &mut session.model_context_state.entries[0];
    entry.tools.active.insert(old.into(), Default::default());
    for already_exposed in [false, true] {
        if already_exposed {
            session.model_context_state.entries[0].tools.active.insert(
                "older".into(),
                crate::model_context::tool_history::Delivery {
                    replay: Replay::Receipt,
                    lines: vec![],
                },
            );
        }
        let Some(ContextBuildPlan::Ready(ready)) = crate::agent_loop::pressure::try_fit(
            &dependencies,
            &session,
            &session.model_context_state,
            &policy,
            &template,
            &Default::default(),
            &Default::default(),
            Some(1),
        )
        .unwrap() else {
            panic!("expected a prepared view")
        };
        let mode = &ready.view.tools.active[old].replay;
        use crate::model_context::tool_history::UiReceiptReason;
        let expected = match (already_exposed, truncated) {
            (true, true) => Replay::UiReceipt(UiReceiptReason::RootRequeried),
            (true, false) => Replay::UiReceipt(UiReceiptReason::Superseded),
            (false, true) => Replay::Full,
            (false, false) => Replay::Observation,
        };
        assert_eq!(mode, &expected);
    }
}
