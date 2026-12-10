use super::super::retrieval_accounting::{self as accounting, Admission};
use super::*;
use crate::ai_agent::{history::serialized_tool_response_bytes, test_support::personal_session};

fn model() -> ScriptModel {
    ScriptModel {
        turns: RefCell::new(Default::default()),
        requests: Rc::new(RefCell::new(Vec::new())),
    }
}

fn tools() -> RecordingTools {
    RecordingTools {
        calls: Rc::new(RefCell::new(Vec::new())),
        reply: String::new(),
    }
}

fn read(id: &str, name: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments_json: "{}".into(),
    }
}

#[tokio::test]
async fn pending_read_is_durable_and_completed_response_replays_without_reopening_or_querying() {
    let store = MemSession::default();
    let model = model();
    let tools = tools();
    let clock_value = RefCell::new("2026-10-20T00:00:00Z");
    let clock = || clock_value.borrow().to_string();
    let deps = deps(&store, &model, &tools, &[], &clock);
    let mut session = personal_session("actor", "root", "device");
    let call = read(
        "call-1",
        crate::conversation_history::LOAD_CONVERSATION_HISTORY_TOOL_NAME,
    );
    session.conversation.push(ChatMessage::agent_tool_calls(
        "producer",
        "",
        vec![ToolCallRef {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments_json: call.arguments_json.clone(),
        }],
    ));
    let Admission::New(reserved) = accounting::reserve(&deps, &mut session, "producer", &call)
        .await
        .unwrap()
    else {
        panic!("new read")
    };
    let persisted = store.inner.borrow().clone().unwrap();
    assert_eq!(
        persisted
            .agent_data
            .as_ref()
            .unwrap()
            .retrieval_budget
            .read_bytes,
        32768
    );
    assert!(
        persisted
            .agent_data
            .as_ref()
            .unwrap()
            .retrieval_budget
            .reservations[0]
            .actual_bytes
            .is_none()
    );
    let admitted_at = persisted
        .agent_data
        .as_ref()
        .unwrap()
        .retrieval_budget
        .reservations[0]
        .reserved_at_unix_ms;
    assert_eq!(
        admitted_at,
        desk_utils::datetime::parse_rfc3339("2026-10-20T00:00:00Z")
            .map(desk_utils::datetime::unix_millis)
            .unwrap() as u64
    );
    let saves = *store.saves.borrow();
    session = persisted;
    *clock_value.borrow_mut() = "2026-10-20T01:00:00Z";
    let Admission::New(retried) = accounting::reserve(&deps, &mut session, "producer", &call)
        .await
        .unwrap()
    else {
        panic!("pending read")
    };
    assert_eq!(reserved.id, retried.id);
    assert_eq!(*store.saves.borrow(), saves);
    assert_eq!(
        session
            .agent_data
            .as_ref()
            .unwrap()
            .retrieval_budget
            .reservations[0]
            .reserved_at_unix_ms,
        admitted_at
    );
    let mut result = ChatMessage::tool_result("result", &call.id, "{\"text\":\"a\\nb\"}");
    result.tool_ok = Some(true);
    let bytes = serialized_tool_response_bytes(&call.id, &result.text, None).unwrap();
    accounting::settle(&mut session, &retried, &result).unwrap();
    session.conversation.push(result.clone());
    store.save(&mut session).await.unwrap();
    let Admission::Replay(replayed) = accounting::reserve(&deps, &mut session, "producer", &call)
        .await
        .unwrap()
    else {
        panic!("committed replay")
    };
    assert_eq!(*replayed, result);
    let budget = &session.agent_data.as_ref().unwrap().retrieval_budget;
    assert_eq!(budget.read_calls, 1);
    assert_eq!(budget.read_bytes, u64::from(bytes));
    let mut changed = call.clone();
    changed.arguments_json = "{\"limit\":1}".into();
    assert!(
        accounting::reserve(&deps, &mut session, "producer", &changed)
            .await
            .is_err()
    );
    assert!(tools.calls.borrow().is_empty());
}

#[tokio::test]
async fn legacy_attachment_and_cross_conversation_reads_share_one_twelve_call_episode() {
    let store = MemSession::default();
    let model = model();
    let tools = tools();
    let clock = || "2026-10-20T00:00:00Z".into();
    let deps = deps(&store, &model, &tools, &[], &clock);
    let mut session = personal_session("actor", "root", "device");
    let names = [
        crate::conversation_history::LOAD_CONVERSATION_HISTORY_TOOL_NAME,
        crate::conversation_attachment::READ_ATTACHMENT_TOOL,
        crate::ai_agent::data_tools::READ_CONVERSATION,
        crate::ai_agent::data_tools::READ_MEMORY_SOURCE,
    ];
    for index in 0..12 {
        let call = read(&format!("call-{index}"), names[index % names.len()]);
        let Admission::New(reserved) = accounting::reserve(&deps, &mut session, "producer", &call)
            .await
            .unwrap()
        else {
            panic!("new read")
        };
        accounting::settle(
            &mut session,
            &reserved,
            &ChatMessage::tool_result("result", &call.id, "{}"),
        )
        .unwrap();
    }
    let data = &session.agent_data.as_ref().unwrap();
    data.validate().unwrap();
    let decoded = serde_json::from_str::<crate::ai_agent::data_control::AgentDataSession>(
        &serde_json::to_string(data).unwrap(),
    )
    .unwrap();
    session.agent_data = Some(Box::new(decoded));
    for name in names {
        assert!(
            accounting::reserve(
                &deps,
                &mut session,
                "next-segment",
                &read("thirteenth", name)
            )
            .await
            .is_err()
        );
    }
    assert_eq!(
        session
            .agent_data
            .as_ref()
            .unwrap()
            .retrieval_budget
            .read_calls,
        12
    );
}

#[tokio::test]
async fn admitted_invalid_history_input_settles_only_the_small_framed_failure() {
    let store = MemSession::default();
    let model = model();
    let tools = tools();
    let clock = || "2026-10-20T00:00:00Z".into();
    let deps = deps(&store, &model, &tools, &[], &clock);
    let mut session = personal_session("actor", "root", "device");
    let mut call = read(
        "invalid-input",
        crate::conversation_history::LOAD_CONVERSATION_HISTORY_TOOL_NAME,
    );
    call.arguments_json = "{\"limit\":0}".into();
    let mut attachment_budget = 32768;
    let result = accounting::dispatch_legacy(
        &deps,
        &mut session,
        &call,
        "producer",
        "result".into(),
        None,
        &mut attachment_budget,
        &crate::model_observability::tool::ToolObservation::default(),
    )
    .await
    .unwrap();
    assert!(!result.ok);
    assert!(!result.replayed);
    assert_eq!(result.message.tool_ok, Some(false));
    let budget = &session.agent_data.as_ref().unwrap().retrieval_budget;
    assert_eq!(budget.read_calls, 1);
    assert_eq!(
        budget.read_bytes,
        u64::from(serialized_tool_response_bytes(&call.id, &result.message.text, None).unwrap())
    );
    assert!(budget.read_bytes < 1024);
    assert_eq!(attachment_budget, 32768);
    assert!(tools.calls.borrow().is_empty());
}

#[tokio::test]
async fn other_surfaces_keep_their_original_local_history_limits() {
    let store = MemSession::default();
    let model = model();
    let tools = tools();
    let clock = || "2026-10-20T00:00:00Z".into();
    let deps = deps(&store, &model, &tools, &[], &clock);
    let mut session = personal_session("actor", "root", "device");
    session.surface = crate::session::AgentSessionSurface::TerminalAiAgent;
    session.agent_data = None;
    let call = read(
        "legacy",
        crate::conversation_attachment::READ_ATTACHMENT_TOOL,
    );
    let Admission::New(reserved) = accounting::reserve(&deps, &mut session, "producer", &call)
        .await
        .unwrap()
    else {
        panic!("untracked read")
    };
    assert!(reserved.id.is_none());
    assert!(accounting::fits(
        &reserved,
        &ChatMessage::tool_result("result", &call.id, "x".repeat(65536))
    ));
    assert_eq!(*store.saves.borrow(), 0);
}

async fn exercise_positive_remaining_read_bytes() {
    for remaining in [0_u64, 1, 511, 512, 513] {
        let store = MemSession::default();
        let model = model();
        let tools = tools();
        let clock = || "2026-10-20T00:00:00Z".into();
        let deps = deps(&store, &model, &tools, &[], &clock);
        let mut session = personal_session("actor", "root", "device");
        session
            .agent_data
            .as_mut()
            .unwrap()
            .retrieval_budget
            .limits
            .read_bytes = remaining;
        let call = read(
            "small-budget",
            crate::ai_agent::data_tools::READ_CONVERSATION,
        );
        let result =
            crate::future::boxed(|| accounting::reserve(&deps, &mut session, "producer", &call))
                .await;
        if remaining == 0 {
            assert!(result.is_err());
            assert_eq!(*store.saves.borrow(), 0);
            continue;
        }
        let Admission::New(reserved) = result.unwrap() else {
            panic!("new read")
        };
        assert_eq!(u64::from(reserved.upper_bytes), remaining);
        // An in-flight call retains its reservation even with no unreserved bytes.
        let Admission::New(replayed) = accounting::reserve(&deps, &mut session, "producer", &call)
            .await
            .unwrap()
        else {
            panic!("in-flight reservation")
        };
        assert_eq!(reserved.id, replayed.id);
        assert_eq!(reserved.upper_bytes, replayed.upper_bytes);
        let budget = &session.agent_data.as_ref().unwrap().retrieval_budget;
        assert_eq!(budget.read_calls, 1);
        assert_eq!(budget.read_bytes, remaining);
        assert!(
            accounting::reserve(
                &deps,
                &mut session,
                "producer",
                &read("another-read", &call.name)
            )
            .await
            .is_err()
        );
        let encoder = crate::ai_agent::retrieval_response::ToolReplyBudget::new(
            &call.id,
            reserved.upper_bytes,
        )
        .unwrap();
        assert!(
            encoder
                .encode(&serde_json::json!({"content": "x".repeat(1024)}))
                .is_err()
        );
        assert!(tools.calls.borrow().is_empty());
    }
}

#[tokio::test]
async fn positive_remaining_read_bytes_are_attempted_without_a_fixed_floor() {
    exercise_positive_remaining_read_bytes().await;
}

#[test]
fn positive_remaining_read_bytes_fit_explicit_small_stacks() {
    for bytes in [1024 * 1024, 2 * 1024 * 1024] {
        std::thread::Builder::new()
            .stack_size(bytes)
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(exercise_positive_remaining_read_bytes());
            })
            .unwrap()
            .join()
            .unwrap();
    }
}

#[tokio::test]
async fn load_conversation_history_refuses_1_byte_reservation_and_accepts_exact_minimum() {
    let store = MemSession::default();
    let model = model();
    let tools = tools();
    let clock = || "2026-10-20T00:00:00Z".into();
    let deps = deps(&store, &model, &tools, &[], &clock);
    let mut session = personal_session("actor", "root", "device");
    session
        .conversation
        .push(ChatMessage::text("u1", ChatRole::User, "hello"));
    let policy = crate::model_context::PinnedContextPolicy::checkpoint_summary(
        crate::replay::SourceContextKey::derive(
            crate::model_profile::WireProtocol::OpenAiChatCompletions,
            "gateway",
            "model",
            "provider",
        ),
        1,
        256_000,
        1,
    )
    .unwrap();
    session
        .model_context_state
        .entries
        .push(crate::model_context::ModelContextEntry {
            policy_key: policy.key(),
            strategy: crate::model_context::ContextManagementStrategy::CheckpointSummary,
            floor_group_head_message_id: None,
            floor_after_group_head_message_id: None,
            checkpoint: Some(crate::model_context::ContextCheckpoint::V1(
                crate::model_context::ContextCheckpointV1 {
                    generation: 1,
                    policy_key: policy.key(),
                    creation_policy: policy.clone(),
                    covered_from_message_id: "u1".into(),
                    covered_through_message_id: "u1".into(),
                    summary_omitted_through_message_id: None,
                    covered_projection_sha256: "0".repeat(64),
                    summary: crate::model_context::ContextSummaryV1::default(),
                    summary_model_context_cost: 0,
                    compressor: crate::model_context::CompressorProvenanceV1::for_call(
                        &policy,
                        1,
                        "c".repeat(64),
                        "2026-10-20T00:00:00Z",
                        "turn-init",
                    ),
                    lineage: None,
                    unconsumed_tool_result_ids: Vec::new(),
                },
            )),
            last_used_session_version: 1,
        });

    let call = read(
        "h-min",
        crate::conversation_history::LOAD_CONVERSATION_HISTORY_TOOL_NAME,
    );
    session.conversation.push(ChatMessage::agent_tool_calls(
        "producer",
        "",
        vec![ToolCallRef {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments_json: call.arguments_json.clone(),
        }],
    ));

    // With remaining == 1 byte, dispatch_legacy refuses before persisting any InFlight reservation.
    let mut budget_one = session.clone();
    budget_one
        .agent_data
        .as_mut()
        .unwrap()
        .retrieval_budget
        .limits
        .read_bytes = 1;
    let obs = crate::model_observability::tool::ToolObservation::default();
    let res_one = accounting::dispatch_legacy(
        &deps,
        &mut budget_one,
        &call,
        "producer",
        "res-1".into(),
        None,
        &mut 64_000,
        &obs,
    )
    .await
    .unwrap();
    assert!(!res_one.ok);
    assert_eq!(*store.saves.borrow(), 0);
    assert_eq!(
        budget_one
            .agent_data
            .as_ref()
            .unwrap()
            .retrieval_budget
            .read_calls,
        0
    );
    assert!(
        budget_one
            .agent_data
            .as_ref()
            .unwrap()
            .retrieval_budget
            .reservations
            .is_empty()
    );

    // Replace u1 with an ineligible System message so an empty HistoryPage settles at exact min_settleable_history_bytes.
    let mut exact_ok = session.clone();
    exact_ok.conversation[0].role = ChatRole::System;
    let min_bytes =
        crate::conversation_history::min_settleable_history_bytes(&call.id, Some(11)).unwrap();
    exact_ok
        .agent_data
        .as_mut()
        .unwrap()
        .retrieval_budget
        .limits
        .read_bytes = u64::from(min_bytes);
    let res_min = accounting::dispatch_legacy(
        &deps,
        &mut exact_ok,
        &call,
        "producer",
        "res-min".into(),
        None,
        &mut 64_000,
        &obs,
    )
    .await
    .unwrap();
    assert!(res_min.ok);
    assert_eq!(
        exact_ok
            .agent_data
            .as_ref()
            .unwrap()
            .retrieval_budget
            .read_calls,
        1
    );
    assert!(
        exact_ok
            .agent_data
            .as_ref()
            .unwrap()
            .retrieval_budget
            .reservations[0]
            .actual_bytes
            .is_some_and(|b| b <= min_bytes)
    );
    exact_ok.conversation.push(*res_min.message.clone());
    let replayed = accounting::dispatch_legacy(
        &deps,
        &mut exact_ok,
        &call,
        "producer",
        "res-min-replay".into(),
        None,
        &mut 64_000,
        &obs,
    )
    .await
    .unwrap();
    assert!(replayed.replayed);

    // Even when the page itself has a message larger than min_bytes, settlement still succeeds via bounded error without failing settle().
    session
        .agent_data
        .as_mut()
        .unwrap()
        .retrieval_budget
        .limits
        .read_bytes = u64::from(min_bytes);
    let res_oversized = accounting::dispatch_legacy(
        &deps,
        &mut session,
        &call,
        "producer",
        "res-oversized".into(),
        None,
        &mut 64_000,
        &obs,
    )
    .await
    .unwrap();
    assert!(!res_oversized.ok);
    assert!(
        session
            .agent_data
            .as_ref()
            .unwrap()
            .retrieval_budget
            .reservations[0]
            .actual_bytes
            .is_some_and(|b| b <= min_bytes)
    );
}

#[tokio::test]
async fn history_page_reports_accurate_remaining_calls_across_surfaces() {
    use crate::conversation_history::{HistoryPage, LOAD_CONVERSATION_HISTORY_TOOL_NAME};
    let obs = crate::model_observability::tool::ToolObservation::default();

    // 1) AiAgent session with unified retrieval_budget (12 default read_calls -> 11 after 1st, 10 after 2nd).
    let store = MemSession::default();
    let model = model();
    let tools = tools();
    let clock = || "2026-10-20T00:00:00Z".to_string();
    let deps = deps(&store, &model, &tools, &[], &clock);
    let mut ai_session = personal_session("actor", "root", "device");
    ai_session.conversation = vec![
        ChatMessage::text("u1", ChatRole::User, "old"),
        ChatMessage::text("u2", ChatRole::User, "current"),
    ];
    let policy = crate::model_context::PinnedContextPolicy::checkpoint_summary(
        SourceContextKey::derive(WireProtocol::OpenAiChatCompletions, "test", "test", "test"),
        1,
        crate::MIN_MODEL_CONTEXT_BYTES,
        0,
    )
    .unwrap();
    ai_session.model_context_state = crate::model_context::ModelContextState {
        schema_version: crate::model_context::MODEL_CONTEXT_STATE_SCHEMA_VERSION,
        entries: vec![crate::model_context::ModelContextEntry {
            policy_key: policy.key(),
            strategy: crate::model_context::ContextManagementStrategy::CheckpointSummary,
            floor_group_head_message_id: None,
            floor_after_group_head_message_id: None,
            last_used_session_version: 1,
            checkpoint: Some(crate::model_context::ContextCheckpoint::V1(
                crate::model_context::ContextCheckpointV1 {
                    generation: 1,
                    policy_key: policy.key(),
                    creation_policy: policy.clone(),
                    covered_from_message_id: "u1".into(),
                    covered_through_message_id: "u1".into(),
                    summary_omitted_through_message_id: None,
                    covered_projection_sha256: "0".repeat(64),
                    summary: crate::model_context::ContextSummaryV1::default(),
                    summary_model_context_cost: 0,
                    compressor: crate::model_context::CompressorProvenanceV1::for_call(
                        &policy,
                        1,
                        "c".repeat(64),
                        "2026-10-20T00:00:00Z",
                        "turn-init",
                    ),
                    lineage: None,
                    unconsumed_tool_result_ids: Vec::new(),
                },
            )),
        }],
    };
    // Snapshot clean session before AiAgent tool-call messages accumulate.
    let mut non_ai = ai_session.clone();
    non_ai.surface = crate::session::AgentSessionSurface::Unknown;
    non_ai.agent_data = None;

    for (idx, expected_rem) in [(1, 11u16), (2, 10u16)] {
        let call = read(&format!("call-{idx}"), LOAD_CONVERSATION_HISTORY_TOOL_NAME);
        ai_session.conversation.push(ChatMessage::agent_tool_calls(
            format!("prod-{idx}"),
            "",
            vec![ToolCallRef {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments_json: call.arguments_json.clone(),
            }],
        ));
        let res = accounting::dispatch_legacy(
            &deps,
            &mut ai_session,
            &call,
            &format!("prod-{idx}"),
            format!("res-{idx}"),
            None,
            &mut 64_000,
            &obs,
        )
        .await
        .unwrap();
        assert!(res.ok);
        let page: HistoryPage = serde_json::from_str(&res.message.text).unwrap();
        assert_eq!(page.remaining_calls, Some(expected_rem));
    }

    // 2) Non-AiAgent session (agent_data = None) uses MAX_HISTORY_LOOKUPS_PER_FOCUS (12 -> 11 after 1st).
    let store2 = MemSession::default();
    let deps2 = super::deps(&store2, &model, &tools, &[], &clock);
    let call_non = read("call-non-1", LOAD_CONVERSATION_HISTORY_TOOL_NAME);
    let res_non = accounting::dispatch_legacy(
        &deps2,
        &mut non_ai,
        &call_non,
        "prod-non",
        "res-non-1".into(),
        None,
        &mut 64_000,
        &obs,
    )
    .await
    .unwrap();
    assert!(res_non.ok);
    let page_non: HistoryPage = serde_json::from_str(&res_non.message.text).unwrap();
    assert_eq!(page_non.remaining_calls, Some(11));
}
