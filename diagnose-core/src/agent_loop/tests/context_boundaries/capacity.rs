//! Local replay using the real planner, evidence labels and model projection.
use super::*;
use crate::model_context::{
    CompressorProvenanceV1, ContextBuildPlan, ModelContextState, apply_validated_checkpoint,
    parse_validated_context_summary_diagnosed, plan_model_context,
};
use crate::ui_model_ids::project_request;
use serde_json::json;
use sha2::{Digest, Sha256};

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
        let lines = content.lines().count();
        let mut args = json!({"directory":"d1","relative_path":format!("{id}.log"),"start_line":1});
        if count == 1 {
            args["max_lines"] = 1.into();
        }
        let digest = format!("{:x}", Sha256::digest(content.as_bytes()));
        let mut history = crate::result_model_ids::tests::evidence(
            "read_text_file",
            &id,
            args,
            json!({"ReadContext":{"FileContentRead":{
                "file":{"token":id,"snapshot_id":id,"object_kind":"file","expires_at":"2099-01-01T00:00:00Z"},
                "display_name":format!("{id}.log"),"relative_path":format!("{id}.log"),"content_utf8":content,
                "byte_len":bytes,"sha256":digest,"total_lines":lines,"start_line":1,"end_line":lines,"truncated":false,"next_start_byte":null,"matches":[]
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
            arguments_json:
                json!({"directory_request_id":"root-grant","relative_path":format!("{id}.log")})
                    .to_string(),
            ..original.clone()
        };
        crate::file_handles::remember_call(session, &original, &resolved);
        result.tool_status = Some(desk_agent_protocol::agent_event::ToolStatus::Completed);
        results.push(result);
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

async fn replay(maximum: usize, overhead: usize, batches: &[(usize, usize)]) -> Traffic {
    let model = RebuildingModel {
        recorder: None,
        requests: RefCell::new(vec![]),
        main_steps: Default::default(),
        preparation_calls: Default::default(),
        maximum,
        reject_summary_candidate: false,
        policy: None,
        action: None,
        during_summary: None,
    };
    let policy = model
        .context_policy(crate::model_capability::ModelRequirements::TEXT_ONLY)
        .await
        .unwrap()
        .with_request_overhead_bytes(overhead)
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
            "s".repeat(overhead - 2048),
        )];
        messages.extend(view.messages);
        let mut request = ModelRequest::text_only(messages, ResponseFormatSpec::None);
        request.ui_references = Some(session.ui_references.clone());
        let prepared = model.prepare_request(&request).unwrap().unwrap();
        traffic.sizes.push(prepared.context_bytes);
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
    let small = replay(65536, 4096, &[(1, 256)]).await;
    assert_eq!(
        (small.sent.len(), small.repeated, small.compressions),
        (1, 0, 0)
    );
    let old = replay(65536, 4096, &[(1, 13200); 12]).await;
    assert!(old.compressions >= 2 && old.repeated > old.first);
    let burst = replay(256000, 70000, &[(1, 32000), (1, 32000), (4, 32000)]).await;
    assert_eq!(burst.compressions, 1);
    assert_eq!(burst.sent.len(), 2);
}

#[tokio::test]
async fn accepted_views_reduce_pressure_and_remain_retrievable() {
    optimized(65536, 4096, &[(1, 13200); 12], false).await;
    optimized(256000, 70000, &[(1, 32000), (1, 32000), (4, 32000)], true).await;
}

async fn optimized(maximum: usize, overhead: usize, batches: &[(usize, usize)], partial: bool) {
    use crate::conversation_history::{
        HistoryLoadContext, conversation_history_tool_registry, exact,
    };
    use crate::model_context::tool_history::{Accepted, Replay};
    let model = RebuildingModel {
        recorder: None,
        requests: RefCell::new(vec![]),
        main_steps: Default::default(),
        preparation_calls: Default::default(),
        maximum,
        reject_summary_candidate: false,
        policy: None,
        action: None,
        during_summary: None,
    };
    let policy = model
        .context_policy(crate::model_capability::ModelRequirements::TEXT_ONLY)
        .await
        .unwrap()
        .with_request_overhead_bytes(overhead)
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
                "s".repeat(overhead - 2048),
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
            dependencies.max_same_tool_per_turn,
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
            policy.history_context_bytes(),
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
        traffic.sizes.push(prepared.context_bytes);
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
